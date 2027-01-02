//! The runner's upkeep and its life: jobs a dead runner left recovered, old
//! logs pruned, stale claims released, and `serve`, which runs a thread a
//! lane slot until idle or until its own binary is rebuilt.

use std::fs::{OpenOptions, TryLockError};
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::exec::Exit;
use crate::names::cmd;
use crate::owner::Asked;
use crate::runner::Runner;
use crate::store::{describe, now, warn_once, warned, write_atomic, Store};

impl Runner {
    /// Jobs a dead runner left started: queued again, or failed past the
    /// limit. A state lock it cannot take is an error: the runner does not start.
    pub fn recover(&self) -> Result<(), String> {
        let _g = self.store.lock()?;
        for mut j in self.store.unfinished() {
            if j.cancel {
                // A restart may race the cancellation. A queued ticket
                // carrying this flag can never be selected by the planner.
                j.finish(&Exit::Cancelled, now());
            } else if !j.status.active() {
                continue;
            } else if j.attempts + 1 < self.rules.runner.max_attempts {
                j.attempts += 1;
                j.requeue();
                j.notes.push("the runner stopped while this ran; queued again".into());
            } else {
                j.notes.push("the runner stopped while this ran, too many times".into());
                j.finish(&Exit::NotRun("the runner stopped under it".into()), now());
            }
            self.write_job(&j);
        }
        Ok(())
    }

    /// Logs of jobs finished longer ago than the rules keep them; PNGs stay.
    pub fn prune(&self) {
        let age = self.rules.runner.prune_logs_after_days as f64 * 86400.0;
        let t = now();
        for j in self.store.select_jobs(|j| j.status.done() && j.log.is_some() && t - j.finished.unwrap_or(t) >= age) {
            let _ = std::fs::remove_file(self.store.results(&j.ticket).join("log"));
            if let Some(b) = &j.batch {
                let _ = std::fs::remove_dir_all(self.store.root.join("batches").join(b));
            }
            self.update(&j.ticket, |j| {
                j.log = None;
                j.notes.push("log pruned (older than the rules keep)".into());
            });
        }
        // The notices' archive is kept as long as the logs are.
        crate::notices::prune(&self.store, age, t);
    }

    /// Releases claims left behind (`stale`), each said in the runner's log.
    pub fn sweep_claims(&self) {
        match crate::claims::stale::sweep(&self.store, &self.root, &self.rules.claims, now()) {
            Ok(released) => released.iter().for_each(|r| eprintln!("{} run: {}", cmd(), r.line())),
            Err(e) => warn_once(&format!("run: no stale claims are released until it can: {e}")),
        }
    }

    /// Puts agents' waiting requests to the owner's dialog one at a time,
    /// where this process can show it (a presence approver, available
    /// here); says on the board when it cannot.
    fn ask_owner(&self, poll: Duration, wake: &crate::socket::Wake) {
        let Ok(gate) = crate::owner::Gate::new(&self.rules.owner, &self.store) else { return };
        if !gate.approver.presence() {
            return;
        }
        let env = crate::app::Env { root: &self.root, rules: &self.rules, store: &self.store, exts: &self.exts };
        let replay = |r: &crate::owner::requests::Request| crate::app::replay(&env, r);
        while !self.stop.load(Ordering::Relaxed) {
            let seen = wake.seen();
            // A desktop availability check can contact the OS authentication
            // service. Only probe for a live request. take_pending still
            // rechecks it under the queue lock before opening a dialog.
            let requests = crate::owner::requests::Requests::load(&self.store);
            if !requests.pending().any(|r| r.until > now()) {
                wake.wait(seen, poll);
                continue;
            }
            if !gate.approver.available() {
                crate::owner::set_dialog(&self.store, Some(&format!("{} is not available here", gate.approver.name())));
                wake.wait(seen, poll);
                continue;
            }
            match gate.ask_next(&replay) {
                Some(Asked::Unavailable(why)) => {
                    crate::owner::set_dialog(&self.store, Some(&why));
                    eprintln!("{} run: could not ask the owner: {why}", cmd());
                    wake.wait(seen, poll.saturating_mul(10));
                }
                Some(Asked::Decided(out)) => {
                    crate::owner::set_dialog(&self.store, Some("ok"));
                    wake.signal();
                    eprintln!("{} run: {}", cmd(), out.unwrap_or_else(|e| e));
                }
                None => {
                    crate::owner::set_dialog(&self.store, Some("ok"));
                    wake.wait(seen, poll);
                }
            }
        }
    }

    fn idle(&self) -> bool {
        self.store.pending().is_empty()
    }

    /// Runs until idle for the rules' time, or until its own binary is
    /// rebuilt and nothing is running (then a new runner takes over). The
    /// runner's lock or the state lock failing at the start is an error.
    pub fn serve(&self) -> Result<Served, String> {
        let path = self.store.path("runner.lock");
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(&path);
        let lock = lock.map_err(|e| describe("open the runner's lock", &path, &e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(Served::Busy),
            Err(TryLockError::Error(e)) => return Err(describe("take the runner's lock", &path, &e)),
        }
        let server = crate::socket::Server::bind(self)?;
        let exe_at = own_exe_mtime();
        let mut replaced = false;
        warned(write_atomic(&self.store.path("runner.pid"), std::process::id().to_string().as_bytes()));
        let _registration = crate::discovery::live::publish(self);
        self.recover()?;
        self.prune();
        self.sweep_claims();
        let poll = Duration::from_millis(self.rules.runner.poll_ms);
        std::thread::scope(|s| {
            s.spawn(|| server.listen(self));
            let wake = &server.wake;
            for (lane, l) in &self.rules.lanes {
                for _ in 0..l.slots {
                    let lane = lane.as_str();
                    s.spawn(move || {
                        while !self.stop.load(Ordering::Relaxed) {
                            let seen = wake.seen();
                            if self.tick(lane) {
                                wake.signal();
                            } else if !self.stop.load(Ordering::Acquire) {
                                // Redb has only one writer, so there is no
                                // outside submit to poll for on an empty queue.
                                let wait = if self.store.is_redb() && self.idle() {
                                    poll.max(Duration::from_secs(30))
                                } else {
                                    poll
                                };
                                wake.wait(seen, wait);
                            }
                        }
                    });
                }
            }
            s.spawn(|| self.ask_owner(poll, wake));
            let mut idle_since = now();
            let mut pruned = now();
            let mut swept = now();
            while !self.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                if !self.idle() {
                    idle_since = now();
                }
                self.watch_limits(now());
                self.watch_blocked(now());
                if now() - pruned > 3600.0 {
                    self.prune();
                    pruned = now();
                }
                if now() - swept >= self.rules.claims.sweep_s as f64 {
                    self.sweep_claims();
                    swept = now();
                }
                let expired = !self.rules.control.shared()
                    && !server.busy()
                    && now() - idle_since > self.rules.runner.idle_exit_s as f64;
                let rebuilt = own_exe_mtime() != exe_at;
                // Take the same lock as submit and lane admission, then
                // recheck. An idle exit must not strand a new submission.
                if (expired || rebuilt)
                    && let Ok(_guard) = self.store.lock()
                {
                    let jobs = self.store.pending();
                    if rebuilt && !jobs.iter().any(|j| j.status.active()) {
                        replaced = true;
                        self.stop.store(true, Ordering::Release);
                    } else if expired && !server.busy() && jobs.is_empty() {
                        self.stop.store(true, Ordering::Release);
                    }
                }
            }
            server.stop();
        });
        crate::owner::set_dialog(&self.store, None);
        let _ = std::fs::remove_file(self.store.path("runner.pid"));
        Ok(if replaced { Served::Replaced } else { Served::Idle })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Served {
    /// Another runner holds the lock.
    Busy,
    Idle,
    /// Its binary was rebuilt: a new runner should take over.
    Replaced,
}

fn own_exe_mtime() -> Option<std::time::SystemTime> {
    std::env::current_exe().ok().and_then(|e| std::fs::metadata(e).ok()).and_then(|m| m.modified().ok())
}

/// The runner's pid, when one holds the lock. Another account's lock that
/// this one cannot write is opened to read, which locks as well.
pub fn running(store: &Store) -> Option<i32> {
    let path = store.path("runner.lock");
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(&path);
    let lock = lock.or_else(|_| std::fs::File::open(&path)).ok()?;
    if lock.try_lock().is_ok() {
        return None;
    }
    std::fs::read_to_string(store.path("runner.pid")).ok().and_then(|s| s.trim().parse().ok()).or(Some(0))
}
