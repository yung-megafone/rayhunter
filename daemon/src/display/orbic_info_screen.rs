//! Shows the info screen on the Orbic RC400L, taking turns with the stock UI.
//!
//! The stock UI (`qt_daemon`) draws to the same framebuffer, so it's paused with SIGSTOP while
//! the info screen is showing. It's also responsible for shutting the device down on overheating
//! or low battery, and other processes send it messages, so it must never be paused for long: it
//! runs normally whenever the screen is off.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use log::{error, info, warn};
use rayhunter::analysis::analyzer::EventType;
use tokio::sync::mpsc::{Receiver, error::TryRecvError};
use tokio::time::sleep;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::config;
use crate::display::DisplayState;
use crate::display::generic_framebuffer::GenericFramebuffer;
use crate::display::info_screen;

const STOCK_UI_PROCESS: &str = "qt_daemon";
const FB_PATH: &str = "/dev/fb0";
/// 1 = backlight on
const BACKLIGHT_PATH: &str = "/sys/devices/78b6000.spi/spi_master/spi1/spi1.0/bl_gpio";
/// Despite the name, 1 = panel awake
const PANEL_AWAKE_PATH: &str = "/sys/devices/78b6000.spi/spi_master/spi1/spi1.0/sleep_mode";
/// The input devices that the stock UI listens to
const KEY_DEVICES: [&str; 2] = ["/dev/input/event1", "/dev/input/event2"];

const TICK: Duration = Duration::from_millis(100);
const REDRAW_INTERVAL: Duration = Duration::from_secs(1);
/// How long the info screen stays on
const SCREEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the stock UI gets the screen after a long press, unless its screen turns off sooner
const STOCK_UI_MIN: Duration = Duration::from_secs(30);
const STOCK_UI_MAX: Duration = Duration::from_secs(120);
/// The stock UI may turn the screen off as soon as it's resumed, since its own timeout has passed.
/// That doesn't mean that the user is done with it.
const STOCK_UI_RESUME_GRACE: Duration = Duration::from_secs(5);
const LONG_PRESS: Duration = Duration::from_secs(1);
/// The power button can send bursts of events for a single press
const DEBOUNCE: Duration = Duration::from_millis(200);
/// Lets the stock UI finish handling a key press or drawing before it's paused
const SETTLE: Duration = Duration::from_millis(150);
/// How long the panel needs after being woken up before it can show a picture
const PANEL_WAKE_DELAY: Duration = Duration::from_millis(120);
/// Ignore the backlight for this long after giving up the screen
const RELEASE_GRACE: Duration = Duration::from_secs(2);
/// Leave the stock UI alone while the device boots
const MIN_UPTIME_SECS: f64 = 45.0;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Press {
    Short,
    Long,
}

/// Who controls the screen
#[derive(Debug, Clone, Copy, PartialEq)]
enum Owner {
    /// The screen is off, or the stock UI is showing something on its own accord.
    Idle { since: Instant, was_lit: bool },
    /// The info screen is showing and the stock UI is paused.
    Info { until: Instant },
    /// The user asked for the stock UI.
    Stock { since: Instant, was_lit: bool },
}

#[derive(Debug, Clone, Copy, Default)]
struct Inputs {
    lit: bool,
    key_held: bool,
    press: Option<Press>,
    new_warning: bool,
}

impl Owner {
    fn step(self, now: Instant, inputs: Inputs) -> Owner {
        let info = Owner::Info {
            until: now + SCREEN_TIMEOUT,
        };
        let idle = Owner::Idle {
            since: now,
            was_lit: inputs.lit,
        };
        match self {
            // Never take over while a key is held: the stock UI would miss the release and see a
            // long press, which opens its power off menu.
            Owner::Idle { since, .. } if inputs.key_held => Owner::Idle {
                since,
                was_lit: inputs.lit,
            },
            Owner::Stock { since, .. } if inputs.key_held => Owner::Stock {
                since,
                was_lit: inputs.lit,
            },

            Owner::Idle { since, was_lit } => {
                let turned_on =
                    inputs.lit && !was_lit && now.duration_since(since) >= RELEASE_GRACE;
                if inputs.new_warning || inputs.press == Some(Press::Short) || turned_on {
                    info
                } else {
                    Owner::Idle {
                        since,
                        was_lit: inputs.lit,
                    }
                }
            }
            Owner::Info { until } => match inputs.press {
                Some(Press::Long) => Owner::Stock {
                    since: now,
                    was_lit: inputs.lit,
                },
                _ if inputs.new_warning => info,
                Some(Press::Short) => idle,
                None if now >= until => idle,
                None => self,
            },
            Owner::Stock { since, was_lit } => {
                let elapsed = now.duration_since(since);
                let turned_off = was_lit && !inputs.lit && elapsed >= STOCK_UI_RESUME_GRACE;
                if inputs.new_warning {
                    info
                } else if turned_off
                    || elapsed >= STOCK_UI_MAX
                    || (elapsed >= STOCK_UI_MIN && !inputs.lit)
                {
                    idle
                } else {
                    Owner::Stock {
                        since,
                        was_lit: inputs.lit,
                    }
                }
            }
        }
    }
}

/// Linux's `struct input_event`, as the kernel lays it out for this word size.
#[repr(C)]
struct InputEvent {
    sec: libc::c_ulong,
    usec: libc::c_ulong,
    kind: u16,
    code: u16,
    value: i32,
}

const INPUT_EVENT_SIZE: usize = size_of::<InputEvent>();
const EV_KEY: u16 = 1;
const EVIOCGRAB: u32 = 0x4004_4590;

/// Turns key events into presses. Times are the kernel's event timestamps.
#[derive(Default)]
struct PressTracker {
    held_since: Option<Duration>,
    last_release: Option<Duration>,
}

impl PressTracker {
    fn handle(&mut self, time: Duration, value: i32) -> Option<Press> {
        match value {
            1 => {
                self.held_since.get_or_insert(time);
                None
            }
            0 => {
                let held_since = self.held_since.take()?;
                let bounced = self
                    .last_release
                    .is_some_and(|last| held_since.saturating_sub(last) < DEBOUNCE);
                self.last_release = Some(time);
                if time.saturating_sub(held_since) >= LONG_PRESS {
                    Some(Press::Long)
                } else if bounced {
                    None
                } else {
                    Some(Press::Short)
                }
            }
            _ => None, // autorepeat
        }
    }
}

struct Keys {
    devices: Vec<(File, PressTracker)>,
}

impl Keys {
    fn open() -> Self {
        let devices = KEY_DEVICES
            .iter()
            .filter_map(|path| {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(path)
                    .inspect_err(|e| error!("failed to open {path}: {e}"))
                    .ok()
            })
            .map(|file| (file, PressTracker::default()))
            .collect();
        Self { devices }
    }

    /// Returns the latest press since the last call.
    fn poll(&mut self) -> Option<Press> {
        let mut press = None;
        for (file, tracker) in &mut self.devices {
            let mut buf = [0u8; INPUT_EVENT_SIZE * 16];
            loop {
                let n = match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break, // WouldBlock: no more events
                };
                for chunk in buf[..n].as_chunks::<INPUT_EVENT_SIZE>().0 {
                    // SAFETY: the chunk has the size of an InputEvent, for which any bytes are
                    // valid, and read_unaligned has no alignment requirement.
                    let event: InputEvent =
                        unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                    if event.kind == EV_KEY {
                        #[allow(clippy::unnecessary_cast)] // c_ulong is 32 bits on the device
                        let time = Duration::from_secs(event.sec as u64)
                            + Duration::from_micros(event.usec as u64);
                        press = tracker.handle(time, event.value).or(press);
                    }
                }
            }
        }
        press
    }

    fn held(&self) -> bool {
        self.devices.iter().any(|(_, t)| t.held_since.is_some())
    }

    /// Handles to the same open devices, for [`Takeover`] to grab.
    fn handles(&self) -> Vec<File> {
        self.devices
            .iter()
            .filter_map(|(file, _)| file.try_clone().ok())
            .collect()
    }
}

/// While grabbed, key events only reach us. Otherwise the paused stock UI would act on all of them
/// once it's resumed. The kernel drops the grab if we die.
fn grab_keys(devices: &[File], grab: bool) {
    for file in devices {
        // SAFETY: EVIOCGRAB takes an int by value and the fd is open.
        let res = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB as _, grab as libc::c_int) };
        if res != 0 {
            warn!(
                "failed to change key grab to {grab}: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

fn signal_stock_ui(signal: libc::c_int) {
    let Ok(entries) = fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let comm = fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        if comm.trim() == STOCK_UI_PROCESS {
            // SAFETY: plain syscall without memory access.
            if unsafe { libc::kill(pid, signal) } != 0 {
                warn!(
                    "failed to signal {STOCK_UI_PROCESS}: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
}

/// A separate process that resumes the stock UI if we get killed while it's paused.
struct Watchdog(Child);

impl Watchdog {
    fn spawn() -> std::io::Result<Self> {
        let script = format!(
            "while [ -d /proc/{} ]; do sleep 2; done; kill -CONT $(pidof {STOCK_UI_PROCESS})",
            std::process::id()
        );
        Command::new("/bin/sh")
            .args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map(Self)
    }

    fn is_running(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn is_on(path: &str) -> bool {
    fs::read_to_string(path).is_ok_and(|value| value.trim() == "1")
}

fn set(path: &str, on: bool) {
    if let Err(e) = fs::write(path, if on { "1" } else { "0" }) {
        warn!("failed to write {path}: {e}");
    }
}

fn has_booted() -> bool {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|uptime| uptime.split_whitespace().next()?.parse::<f64>().ok())
        .is_some_and(|uptime| uptime >= MIN_UPTIME_SECS)
}

/// Holds the screen while the info screen is showing. Dropping it gives everything back.
struct Takeover {
    keys: Vec<File>,
    stock_frame: Option<Vec<u8>>,
}

impl Takeover {
    fn begin(keys: Vec<File>) -> Self {
        grab_keys(&keys, true);
        signal_stock_ui(libc::SIGSTOP);
        Self {
            keys,
            stock_frame: fs::read(FB_PATH).ok(),
        }
    }
}

impl Drop for Takeover {
    fn drop(&mut self) {
        // The stock UI only redraws what changed, so put its picture back first.
        if let Some(frame) = &self.stock_frame
            && let Err(e) = fs::write(FB_PATH, frame)
        {
            warn!("failed to restore the stock UI's picture: {e}");
        }
        grab_keys(&self.keys, false);
        signal_stock_ui(libc::SIGCONT);
    }
}

fn severity(state: DisplayState) -> EventType {
    match state {
        DisplayState::WarningDetected { event_type } => event_type,
        _ => EventType::Informational,
    }
}

pub fn update_ui(
    task_tracker: &TaskTracker,
    config: &config::Config,
    mut fb: impl GenericFramebuffer,
    shutdown_token: CancellationToken,
    mut ui_update_rx: Receiver<DisplayState>,
) {
    let colorblind_mode = config.colorblind_mode;
    let (visible_tx, status_rx) =
        info_screen::run_status_poller(task_tracker, config, shutdown_token.clone());
    visible_tx.send_replace(false);

    task_tracker.spawn(async move {
        let mut watchdog: Option<Watchdog> = None;
        let mut takeover: Option<Takeover> = None;
        let mut keys = Keys::open();
        let mut state = DisplayState::Recording;
        let mut new_warning = false;
        let mut last_draw = Instant::now();
        let mut owner = Owner::Idle {
            since: Instant::now(),
            was_lit: false,
        };

        // This has to keep receiving updates even if the info screen can't be shown, since the
        // senders expect the channel to stay open.
        loop {
            if shutdown_token.is_cancelled() {
                info!("received UI shutdown");
                break;
            }
            new_warning |= receive_state(&mut ui_update_rx, &mut state);
            let press = keys.poll();
            if has_booted() {
                let inputs = Inputs {
                    lit: is_on(BACKLIGHT_PATH),
                    key_held: keys.held(),
                    press,
                    new_warning,
                };
                owner = owner.step(Instant::now(), inputs);
            }

            if let Owner::Info { .. } = owner {
                new_warning = false;
                if takeover.is_none() {
                    if !watchdog.as_mut().is_some_and(Watchdog::is_running) {
                        watchdog = Watchdog::spawn()
                            .inspect_err(|e| error!("failed to start the stock UI watchdog: {e}"))
                            .ok();
                    }
                    if watchdog.is_none() {
                        // Too risky to pause the stock UI.
                        owner = Owner::Stock {
                            since: Instant::now(),
                            was_lit: false,
                        };
                        continue;
                    }
                    visible_tx.send_replace(true);
                    sleep(SETTLE).await;
                    takeover = Some(Takeover::begin(keys.handles()));
                    set(PANEL_AWAKE_PATH, true);
                    sleep(PANEL_WAKE_DELAY).await;
                    last_draw = Instant::now() - REDRAW_INTERVAL;
                }
                if last_draw.elapsed() >= REDRAW_INTERVAL {
                    let status = *status_rx.borrow();
                    let frame =
                        info_screen::render(fb.dimensions(), state, colorblind_mode, &status);
                    fb.write_buffer(frame).await;
                    last_draw = Instant::now();
                    // After drawing, so that the old picture isn't lit up.
                    set(BACKLIGHT_PATH, true);
                }
            } else if takeover.is_some() {
                if let Owner::Idle { .. } = owner {
                    set(BACKLIGHT_PATH, false);
                    set(PANEL_AWAKE_PATH, false);
                }
                takeover = None;
                visible_tx.send_replace(false);
            }
            sleep(TICK).await;
        }
    });
}

/// Apply pending state updates. Returns whether the severity went up.
fn receive_state(rx: &mut Receiver<DisplayState>, state: &mut DisplayState) -> bool {
    let mut escalated = false;
    loop {
        match rx.try_recv() {
            Ok(new_state) => {
                escalated |= severity(new_state) > severity(*state);
                *state = new_state;
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return escalated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    fn idle(since: Instant) -> Owner {
        Owner::Idle {
            since,
            was_lit: false,
        }
    }

    fn is_info(owner: Owner) -> bool {
        matches!(owner, Owner::Info { .. })
    }

    #[test]
    fn short_press_toggles_info_screen() {
        let t = Instant::now();
        let press = Inputs {
            press: Some(Press::Short),
            ..Default::default()
        };
        let owner = idle(t).step(t, press);
        assert!(is_info(owner));
        assert!(matches!(owner.step(t + SEC, press), Owner::Idle { .. }));
    }

    #[test]
    fn info_screen_times_out() {
        let t = Instant::now();
        let lit = Inputs {
            lit: true,
            ..Default::default()
        };
        let owner = Owner::Info {
            until: t + SCREEN_TIMEOUT,
        };
        assert_eq!(owner.step(t + SCREEN_TIMEOUT - SEC, lit), owner);
        let owner = owner.step(t + SCREEN_TIMEOUT, lit);
        assert!(matches!(owner, Owner::Idle { .. }));
        // The stock UI turning the backlight back on right away doesn't count as waking up.
        let owner = owner.step(t + SCREEN_TIMEOUT + SEC / 2, Inputs::default());
        let owner = owner.step(t + SCREEN_TIMEOUT + SEC, lit);
        assert!(!is_info(owner));
        assert!(!is_info(owner.step(t + SCREEN_TIMEOUT + SEC * 10, lit)));
    }

    #[test]
    fn takes_over_when_stock_ui_wakes_the_screen() {
        let t = Instant::now();
        let lit = Inputs {
            lit: true,
            ..Default::default()
        };
        assert!(is_info(idle(t).step(t + RELEASE_GRACE, lit)));
    }

    #[test]
    fn never_takes_over_while_key_is_held() {
        let t = Instant::now();
        let held = Inputs {
            lit: true,
            key_held: true,
            new_warning: true,
            press: None,
        };
        let stock = Owner::Stock {
            since: t,
            was_lit: false,
        };
        for owner in [idle(t), stock] {
            let owner = owner.step(t + SEC * 5, held);
            assert!(!is_info(owner));
            // The warning is shown as soon as the key is released.
            let released = Inputs {
                key_held: false,
                ..held
            };
            assert!(is_info(owner.step(t + SEC * 6, released)));
        }
    }

    #[test]
    fn long_press_gives_stock_ui_the_screen() {
        let t = Instant::now();
        let lit = Inputs {
            lit: true,
            ..Default::default()
        };
        let long = Inputs {
            press: Some(Press::Long),
            ..lit
        };
        let stock = Owner::Info { until: t + SEC }.step(t, long);
        assert!(matches!(stock, Owner::Stock { .. }));
        // Going dark right after resuming doesn't end its turn...
        let dark = stock.step(t + SEC, Inputs::default());
        assert!(matches!(dark, Owner::Stock { .. }));
        let dark = dark.step(t + STOCK_UI_MIN - SEC, Inputs::default());
        assert!(matches!(dark, Owner::Stock { .. }));
        // ...but going dark later does.
        let used = stock.step(t + STOCK_UI_RESUME_GRACE + SEC, Inputs::default());
        assert!(matches!(used, Owner::Idle { .. }));
        assert_eq!(stock.step(t + STOCK_UI_MIN, lit), stock);
        let dark = stock.step(t + STOCK_UI_MIN, Inputs::default());
        assert!(matches!(dark, Owner::Idle { .. }));
        assert!(matches!(
            stock.step(t + STOCK_UI_MAX, lit),
            Owner::Idle { .. }
        ));
    }

    #[test]
    fn tracks_presses() {
        let ms = Duration::from_millis;
        let mut tracker = PressTracker::default();
        assert_eq!(tracker.handle(ms(1000), 1), None);
        assert_eq!(tracker.handle(ms(1100), 0), Some(Press::Short));
        // Bounce
        assert_eq!(tracker.handle(ms(1110), 1), None);
        assert_eq!(tracker.handle(ms(1120), 0), None);
        // Long press, with autorepeat
        assert_eq!(tracker.handle(ms(3000), 1), None);
        assert_eq!(tracker.handle(ms(3500), 2), None);
        assert_eq!(tracker.handle(ms(4000), 0), Some(Press::Long));
        // Release without a press
        assert_eq!(tracker.handle(ms(5000), 0), None);
    }

    #[test]
    fn only_escalations_count_as_new_warnings() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut state = DisplayState::Recording;
        let warning = |event_type| DisplayState::WarningDetected { event_type };
        tx.try_send(warning(EventType::High)).unwrap();
        assert!(receive_state(&mut rx, &mut state));
        tx.try_send(warning(EventType::Low)).unwrap();
        tx.try_send(DisplayState::Recording).unwrap();
        assert!(!receive_state(&mut rx, &mut state));
        assert!(state == DisplayState::Recording);
    }

    #[test]
    fn watchdog_stops_with_us() {
        let mut watchdog = Watchdog::spawn().unwrap();
        assert!(watchdog.is_running());
        let pid = watchdog.0.id();
        drop(watchdog);
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
}
