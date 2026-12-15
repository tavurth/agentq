//! The runner's upkeep and its life: jobs a dead runner left recovered, old
//! logs pruned, stale claims released, and `serve`, which runs a thread a
//! lane slot until idle or until its own binary is rebuilt.

use std::fs::OpenOptions;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::exec::Exit;
use crate::job::Status;
use crate::names::cmd;
use crate::owner::Asked;
use crate::runner::Runner;
use crate::store::{now, write_atomic, Store};

impl Runner {
    /// Jobs a dead runner left started: queued again, or failed past the limit.
    pub fn recover(&self) {
        let _g = self.store.lock();
        for mut j in self.store.jobs().into_iter().filter(|j| j.status.active()) {
            if j.attempts + 1 < self.rules.runner.max_attempts {
                j.attempts += 1;
                j.status = Status::Queued;
                j.notes.push("the runner stopped while this ran; queued again".into());
            } else {
                j.notes.push("the runner stopped while this ran, too many times".into());
                j.finish(&Exit::NotRun("the runner stopped under it".into()), now());
            }
            self.store.write_job(&j);
        }
    }

    /// Logs of jobs finished longer ago than the rules keep them; PNGs stay.
    pub fn prune(&self) {
        let age = self.rules.runner.prune_logs_after_days as f64 * 86400.0;
        let t = now();
        for j in self.store.jobs().into_iter().filter(|j| j.status.done() && j.log.is_some()) {
            if t - j.finished.unwrap_or(t) < age {
                continue;
            }
            let _ = std::fs::remove_file(self.store.results(&j.ticket).join("log"));
            if let Some(b) = &j.batch {
                let _ = std::fs::remove_dir_all(self.store.root.join("batches").join(b));
            }
            self.store.update(&j.ticket, |j| {
                j.log = None;
                j.notes.push("log pruned (older than the rules keep)".into());
            });
        }
    }

    /// Releases claims left behind (`stale`), each said in the runner's log.
    pub fn sweep_claims(&self) {
        for r in crate::claims::stale::sweep(&self.store, &self.root, &self.rules.claims, now()) {
            eprintln!("{} run: {}", cmd(), r.line());
        }
    }

    /// Puts agents' waiting requests to the owner's dialog one at a time,
    /// where this process can show it (a presence approver, available
    /// here); says on the board when it cannot.
    fn ask_owner(&self, poll: Duration) {
        let Ok(gate) = crate::owner::Gate::new(&self.rules.owner, &self.store) else { return };
        if !gate.approver.presence() {
            return;
        }
        let env = crate::app::Env { root: &self.root, rules: &self.rules, store: &self.store, exts: &self.exts };
        let replay = |r: &crate::owner::requests::Request| {
            let (first, rest) = r.replay.split_first().ok_or("the request holds no command")?;
            crate::app::dispatch(&env, first, rest.to_vec(), Some(r.clone())).map(|(t, _)| t)
        };
        while !self.stop.load(Ordering::Relaxed) {
            if !gate.approver.available() {
                crate::owner::set_dialog(&self.store, Some(&format!("{} is not available here", gate.approver.name())));
                std::thread::sleep(poll);
                continue;
            }
            match gate.ask_next(&replay) {
                Some(Asked::Unavailable(why)) => {
                    crate::owner::set_dialog(&self.store, Some(&why));
                    eprintln!("{} run: could not ask the owner: {why}", cmd());
                    std::thread::sleep(poll * 10);
                }
                Some(Asked::Decided(out)) => {
                    crate::owner::set_dialog(&self.store, Some("ok"));
                    eprintln!("{} run: {}", cmd(), out.unwrap_or_else(|e| e));
                }
                None => {
                    crate::owner::set_dialog(&self.store, Some("ok"));
                    std::thread::sleep(poll);
                }
            }
        }
    }

    fn idle(&self) -> bool {
        self.store.jobs().iter().all(|j| j.status.done())
    }

    /// Runs until idle for the rules' time, or until its own binary is
    /// rebuilt and nothing is running (then a new runner takes over).
    pub fn serve(&self) -> Served {
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(self.store.path("runner.lock"));
        let Ok(lock) = lock else { return Served::Busy };
        if lock.try_lock().is_err() {
            return Served::Busy;
        }
        let exe_at = own_exe_mtime();
        let mut replaced = false;
        let _ = write_atomic(&self.store.path("runner.pid"), std::process::id().to_string().as_bytes());
        self.recover();
        self.prune();
        self.sweep_claims();
        let poll = Duration::from_millis(self.rules.runner.poll_ms);
        std::thread::scope(|s| {
            for (lane, l) in &self.rules.lanes {
                for _ in 0..l.slots {
                    let lane = lane.as_str();
                    s.spawn(move || {
                        while !self.stop.load(Ordering::Relaxed) {
                            if !self.tick(lane) {
                                std::thread::sleep(poll);
                            }
                        }
                    });
                }
            }
            s.spawn(|| self.ask_owner(poll));
            let mut idle_since = now();
            let mut pruned = now();
            let mut swept = now();
            while !self.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                if !self.idle() {
                    idle_since = now();
                }
                if now() - pruned > 3600.0 {
                    self.prune();
                    pruned = now();
                }
                if now() - swept >= self.rules.claims.sweep_s as f64 {
                    self.sweep_claims();
                    swept = now();
                }
                if now() - idle_since > self.rules.runner.idle_exit_s as f64 {
                    self.stop.store(true, Ordering::Relaxed);
                }
                let active = self.store.jobs().iter().any(|j| j.status.active());
                if own_exe_mtime() != exe_at && !active {
                    replaced = true;
                    self.stop.store(true, Ordering::Relaxed);
                }
            }
        });
        crate::owner::set_dialog(&self.store, None);
        let _ = std::fs::remove_file(self.store.path("runner.pid"));
        if replaced {
            Served::Replaced
        } else {
            Served::Idle
        }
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

/// The runner's pid, when one holds the lock.
pub fn running(store: &Store) -> Option<i32> {
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(store.path("runner.lock")).ok()?;
    if lock.try_lock().is_ok() {
        return None;
    }
    std::fs::read_to_string(store.path("runner.pid")).ok().and_then(|s| s.trim().parse().ok()).or(Some(0))
}
