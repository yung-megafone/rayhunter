//! Deletes the oldest recordings when disk space runs low, so that recording can go on.

use std::path::Path;
use std::sync::Arc;

use log::{info, warn};
use rayhunter::analysis::analyzer::AnalysisRow;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::RwLock;

use crate::analysis::AnalysisStatus;
use crate::qmdl_store::{FileKind, ManifestEntry, RecordingStore};
use crate::stats::DiskStats;

/// Delete old recordings if less than `min_free_mb` is available. Does nothing if that's 0.
pub async fn purge_if_low(
    store: &mut RecordingStore,
    analysis_status_lock: &Arc<RwLock<AnalysisStatus>>,
    min_free_mb: u64,
) {
    if min_free_mb == 0 {
        return;
    }
    let available = match DiskStats::new(&store.path.to_string_lossy()) {
        Ok(stats) => stats.available_bytes.unwrap_or(u64::MAX),
        Err(e) => {
            warn!("not purging recordings, failed to check disk space: {e}");
            return;
        }
    };
    let Some(bytes_to_free) = (min_free_mb * 1024 * 1024).checked_sub(available) else {
        return;
    };
    if bytes_to_free == 0 {
        return;
    }

    // Our caller holds the store lock, and others take the store lock while holding this one, so
    // waiting here could deadlock. We'll get another chance at the next disk space check.
    let Ok(analysis_status) = analysis_status_lock.try_read() else {
        return;
    };
    // Reanalyzing a recording clears its results first, so they can't be trusted until it's done.
    let analyzing = analysis_status.unfinished();
    drop(analysis_status);

    let purged = purge_oldest(store, bytes_to_free, &analyzing).await;
    if purged.is_empty() {
        warn!("disk space is below {min_free_mb}MB, but there are no recordings to purge");
    } else {
        info!(
            "disk space is below {min_free_mb}MB, purged {} old recording(s): {}",
            purged.len(),
            purged.join(", ")
        );
    }
}

/// Delete the oldest recordings until their files add up to `bytes_to_free`. This goes by file
/// size rather than checking the free space again, since filesystems may take a while to report
/// it, which would make us delete too much.
async fn purge_oldest(
    store: &mut RecordingStore,
    bytes_to_free: u64,
    analyzing: &[String],
) -> Vec<String> {
    let mut purged = Vec::new();
    let mut freed = 0;
    // Entries are in the order they were recorded in.
    for entry in store.manifest.entries.clone() {
        if freed >= bytes_to_free {
            break;
        }
        if store.is_current_entry(&entry.name)
            || analyzing.contains(&entry.name)
            || !is_known_clean(&entry, &store.path).await
        {
            continue;
        }
        let size = disk_usage(&entry, &store.path).await;
        match store.delete_entry(&entry.name).await {
            Ok(()) => {
                freed += size;
                purged.push(entry.name);
            }
            Err(e) => warn!("failed to purge recording {}: {e}", entry.name),
        }
    }
    purged
}

async fn disk_usage(entry: &ManifestEntry, store_path: &Path) -> u64 {
    let mut size = 0;
    for file_kind in FileKind::ALL {
        if let Ok(metadata) = tokio::fs::metadata(entry.get_filepath(*file_kind, store_path)).await
        {
            size += metadata.len();
        }
    }
    size
}

/// Whether a recording's analysis is readable and has no warnings. If in doubt, keep it.
async fn is_known_clean(entry: &ManifestEntry, store_path: &Path) -> bool {
    let Ok(file) = File::open(entry.get_filepath(FileKind::Analysis, store_path)).await else {
        return false;
    };
    let mut lines = BufReader::new(file).lines();
    // The first line is the report's metadata.
    match lines.next_line().await {
        Ok(Some(line)) if serde_json::from_str::<serde_json::Value>(&line).is_ok() => {}
        _ => return false,
    }
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => match serde_json::from_str::<AnalysisRow>(&line) {
                Ok(row) if !row.contains_warnings() => {}
                _ => return false,
            },
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GpsMode;
    use rayhunter::analysis::analyzer::{Event, EventType};
    use tempfile::TempDir;

    const METADATA: &str = "{\"analyzers\":[]}\n";
    const QMDL_SIZE: usize = 1000;

    fn row(event_type: EventType) -> String {
        let row = AnalysisRow {
            events: vec![
                None,
                Some(Event {
                    event_type,
                    message: "test".to_string(),
                }),
            ],
            ..Default::default()
        };
        serde_json::to_string(&row).unwrap() + "\n"
    }

    /// Creates a store with one recording for each of the given analysis files. The last one is
    /// the current recording.
    async fn make_store(analyses: &[Option<String>]) -> (TempDir, RecordingStore, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = RecordingStore::create(dir.path()).await.unwrap();
        let mut names = Vec::new();
        for (i, analysis) in analyses.iter().enumerate() {
            store.new_entry(GpsMode::Disabled).await.unwrap();
            let index = store.current_entry.unwrap();
            // Names are timestamps in seconds, so they'd be the same.
            let old = store.manifest.entries[index].clone();
            store.manifest.entries[index].name = format!("rec{i}");
            let entry = store.manifest.entries[index].clone();
            for kind in [FileKind::Qmdl, FileKind::Analysis] {
                std::fs::remove_file(old.get_filepath(kind, dir.path())).unwrap();
            }
            let path = |kind| entry.get_filepath(kind, dir.path());
            std::fs::write(path(FileKind::Qmdl), vec![0; QMDL_SIZE]).unwrap();
            if let Some(analysis) = analysis {
                std::fs::write(path(FileKind::Analysis), analysis).unwrap();
            }
            names.push(entry.name);
        }
        (dir, store, names)
    }

    fn remaining(store: &RecordingStore) -> Vec<&str> {
        let entries = &store.manifest.entries;
        entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[tokio::test]
    async fn purges_oldest_first_and_only_as_much_as_needed() {
        let clean = Some(METADATA.to_string());
        let (dir, mut store, _) = make_store(&vec![clean; 4]).await;
        let purged = purge_oldest(&mut store, QMDL_SIZE as u64 + 100, &[]).await;
        assert_eq!(purged, ["rec0", "rec1"]);
        assert_eq!(remaining(&store), ["rec2", "rec3"]);
        assert!(!dir.path().join("rec0.qmdl.gz").exists());
        assert!(!dir.path().join("rec0.ndjson").exists());
        assert!(dir.path().join("rec2.qmdl.gz").exists());
        assert!(store.is_current_entry("rec3"));
    }

    #[tokio::test]
    async fn never_purges_warnings_or_unknown_or_current() {
        let analyses = [
            Some(METADATA.to_string() + &row(EventType::Low)),
            Some(METADATA.to_string() + &row(EventType::Informational) + &row(EventType::High)),
            Some(METADATA.to_string() + &row(EventType::Informational)),
            None,                                      // no analysis
            Some(String::new()),                       // empty analysis
            Some(METADATA.to_string() + "{\"packet_"), // cut off by a power loss
            Some(METADATA.to_string()),                // being analyzed
            Some(METADATA.to_string()),                // current
        ];
        let (_dir, mut store, names) = make_store(&analyses).await;
        let purged = purge_oldest(&mut store, u64::MAX, &names[6..7]).await;
        assert_eq!(purged, ["rec2"]);
        assert_eq!(store.manifest.entries.len(), 7);
        assert!(store.is_current_entry("rec7"));
    }

    #[tokio::test]
    async fn only_purges_when_enabled_and_low() {
        let clean = Some(METADATA.to_string());
        let (_dir, mut store, _) = make_store(&vec![clean; 3]).await;
        let status = Arc::new(RwLock::new(AnalysisStatus::new(&store)));
        purge_if_low(&mut store, &status, 0).await;
        assert_eq!(store.manifest.entries.len(), 3);

        const HUGE_MB: u64 = 1 << 40;
        // Someone else is using the analysis status, so don't wait for it.
        let guard = status.write().await;
        purge_if_low(&mut store, &status, HUGE_MB).await;
        assert_eq!(store.manifest.entries.len(), 3);
        drop(guard);

        purge_if_low(&mut store, &status, HUGE_MB).await;
        assert_eq!(remaining(&store), ["rec2"]);
    }
}
