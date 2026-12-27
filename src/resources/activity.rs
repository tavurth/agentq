//! Manual yield persists until lifted. Interactive detection uses the same
//! program and flag rules as the board, excluding this runner's descendants.

use crate::config::Rules;
use crate::runner::Runner;
use crate::store::Store;
use std::time::{Duration, Instant};

pub fn manual_yield(store: &Store) -> bool {
    store.path("yield").exists()
}

/// Caller applies the owner gate. Idempotent and independent of holds.
pub fn set_yield(store: &Store, enabled: bool) -> Result<(), String> {
    let path = store.path("yield");
    if enabled {
        crate::store::write_atomic(&path, b"on")
    } else {
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(crate::store::describe("lift yield", &path, &e)),
        }
    }
}

#[derive(Default)]
pub(crate) struct Activity {
    checked: Option<Instant>,
    last_seen: Option<Instant>,
    present: bool,
}

impl Activity {
    fn sample(&mut self, now: Instant, resume_after_s: u64, probe: impl FnOnce() -> bool) -> bool {
        if self.checked.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1)) {
            self.present = probe();
            self.checked = Some(now);
            if self.present {
                self.last_seen = Some(now);
            }
        }
        self.present || self.last_seen.is_some_and(|t| now.duration_since(t) < Duration::from_secs(resume_after_s))
    }
}

pub(super) fn detect(rules: &Rules, runner: Option<i32>) -> bool {
    rules.owner.yield_on_interactive && crate::outside::owner_running(&rules.outside, runner)
}

/// Sample only when a lane has work, and outside the queue lock.
pub(crate) fn interactive(r: &Runner) -> bool {
    r.rules.owner.yield_on_interactive
        && r.activity
            .lock()
            .expect("activity monitor")
            .sample(Instant::now(), r.rules.owner.resume_after_s, || detect(&r.rules, Some(std::process::id() as i32)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_sample_for_all_lanes_then_a_grace_period() {
        let mut monitor = Activity::default();
        let t = Instant::now();
        assert!(monitor.sample(t, 3, || true));
        assert!(monitor.sample(t, 3, || panic!("duplicate probe")));
        assert!(monitor.sample(t + Duration::from_secs(1), 3, || false));
        assert!(!monitor.sample(t + Duration::from_secs(3), 3, || false));
    }
}
