//! Tracks whether the modem is currently receiving a cell, regardless of whether it's allowed to
//! register there. That's what matters for recording: an inactive SIM can still listen.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use rayhunter::diag::{Message, MessagesContainer};
use rayhunter::sim::Rat;

/// While camped on an LTE cell, the modem logs serving cell measurements about once per second.
const LTE_TIMEOUT: Duration = Duration::from_secs(15);
/// For 2G and 3G we only see signalling messages, which are less regular.
const SIGNALLING_TIMEOUT: Duration = Duration::from_secs(120);

/// The last time we heard from a cell. A static since the producer and the display, which only
/// some devices have, are otherwise unrelated.
static LAST_HEARD: Mutex<Option<(Instant, Rat)>> = Mutex::new(None);

/// Which technology a log message shows that we're receiving, if any.
pub fn rat_from_log_type(log_type: u16) -> Option<Rat> {
    match log_type {
        // Serving cell measurements, RRC
        0xb17f | 0xb0c0 => Some(Rat::Lte),
        0x412f => Some(Rat::Umts),
        0x512f | 0x5226 => Some(Rat::Gsm),
        _ => None,
    }
}

pub fn record(container: &MessagesContainer) {
    let heard = container
        .messages()
        .into_iter()
        .filter_map(|msg| match msg {
            Ok(Message::Log { log_type, .. }) => rat_from_log_type(log_type),
            _ => None,
        })
        .next_back();
    if let Some(rat) = heard {
        *LAST_HEARD.lock().unwrap() = Some((Instant::now(), rat));
    }
}

/// The technology of the cell we're receiving, or None if we haven't heard one recently.
pub fn listening_to() -> Option<Rat> {
    let last_heard = *LAST_HEARD.lock().unwrap();
    last_heard.and_then(|(time, rat)| still_listening(time.elapsed(), rat))
}

fn still_listening(elapsed: Duration, rat: Rat) -> Option<Rat> {
    let timeout = match rat {
        Rat::Lte => LTE_TIMEOUT,
        _ => SIGNALLING_TIMEOUT,
    };
    (elapsed <= timeout).then_some(rat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_log_types() {
        assert_eq!(rat_from_log_type(0xb17f), Some(Rat::Lte));
        assert_eq!(rat_from_log_type(0x412f), Some(Rat::Umts));
        assert_eq!(rat_from_log_type(0x512f), Some(Rat::Gsm));
        // Neighbor measurements and IP traffic don't show that we're camped on a cell.
        assert_eq!(rat_from_log_type(0xb180), None);
        assert_eq!(rat_from_log_type(0x11eb), None);
    }

    #[test]
    fn stops_listening_after_timeout() {
        let secs = Duration::from_secs;
        assert_eq!(still_listening(secs(3), Rat::Lte), Some(Rat::Lte));
        assert_eq!(still_listening(secs(16), Rat::Lte), None);
        assert_eq!(still_listening(secs(60), Rat::Gsm), Some(Rat::Gsm));
        assert_eq!(still_listening(secs(121), Rat::Umts), None);
    }
}
