//! A diagnostic only. Never use the caller-provided grouping key for access
//! decisions. Keep the last few checks in memory, scoped to this worker.
use super::*;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

const WINDOW: Duration = Duration::from_secs(30);
const COOLDOWN: Duration = Duration::from_secs(300);
const MAX_KEYS: usize = 2048;
const CHECKS: usize = 4;

#[derive(Default)]
struct Recent {
    starts: VecDeque<Instant>,
    reminded: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Reminders(Mutex<HashMap<(u32, u64), Recent>>);

/// Group separate CLI invocations, never the protocol retries of one wait.
/// Do not transmit raw terminal or conversation identifiers.
pub(super) fn key(command: &str, args: &[String]) -> Option<u64> {
    if !matches!(command, "board" | "wait" | "result" | "why") || args.iter().any(|s| s == "--json") {
        return None;
    }
    let session = crate::names::env("SESSION")
        .or_else(|| std::env::var("CODEX_THREAD_ID").ok())
        .or_else(|| std::env::var("TERM_SESSION_ID").ok())
        .unwrap_or_else(|| {
            // SAFETY: zero requests the current process's session.
            unsafe { libc::getsid(0) }.to_string()
        });
    let ticket = if command == "board" {
        "board"
    } else {
        args.iter()
            .find(|s| s.strip_prefix('t').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))?
    };
    let id = format!("{}\0{session}\0{ticket}", crate::names::env("AGENT").unwrap_or_default());
    Some(u64::from_le_bytes(blake3::hash(id.as_bytes()).as_bytes()[..8].try_into().unwrap()))
}

impl Reminders {
    pub(super) fn due(&self, uid: u32, key: u64, now: Instant) -> bool {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if all.len() >= MAX_KEYS && !all.contains_key(&(uid, key)) {
            all.retain(|_, recent| recent.starts.back().is_some_and(|t| now.duration_since(*t) < COOLDOWN));
            if all.len() >= MAX_KEYS {
                return false;
            }
        }
        let recent = all.entry((uid, key)).or_default();
        recent.starts.retain(|t| now.duration_since(*t) < WINDOW);
        if recent.starts.len() == CHECKS {
            recent.starts.pop_front();
        }
        recent.starts.push_back(now);
        if recent.starts.len() < CHECKS || recent.reminded.is_some_and(|t| now.duration_since(t) < COOLDOWN) {
            return false;
        }
        recent.reminded = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_are_scoped_and_cooled_down() {
        let tracker = Reminders::default();
        let now = Instant::now();
        for i in 0..3 {
            assert!(!tracker.due(1, 7, now + Duration::from_secs(i)));
        }
        assert!(!tracker.due(2, 7, now));
        assert!(!tracker.due(1, 8, now));
        assert!(tracker.due(1, 7, now + WINDOW / 2));
        assert!(!tracker.due(1, 7, now + WINDOW / 2));
        for n in 1..=4 {
            assert_eq!(tracker.due(1, 7, now + COOLDOWN * 2), n == 4);
        }
        assert!(key("board", &["--json".into()]).is_none());
        assert!(key("watch", &[]).is_none());
        assert_ne!(key("wait", &["t1".into()]), key("wait", &["t2".into()]));
    }
}
