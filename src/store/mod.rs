//! Queue storage. File mode keeps one JSON file per job. Database mode
//! gives the runner exclusive access to transactional ticket records.
//! Both modes use one state lock for compound read-modify-write commands.

mod database;
pub use database::BuildVersion;
mod events;
mod fault;
mod jobs;

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::job::Job;
pub use fault::{describe, or_warn, warn_once, warned};

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
    /// The jobs as last read, shared by its clones.
    kept: std::sync::Arc<jobs::Kept>,
    database: Option<std::sync::Arc<database::Queue>>,
}

/// The state lock, held while it lives.
pub struct Guard(#[allow(dead_code)] File);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Hold {
    pub reason: String,
    pub by: String,
    pub since: f64,
}

/// One timed run, a line of `durations.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Timing {
    pub kind: String,
    /// What it ran on: the packages, or the binary.
    pub key: String,
    pub secs: f64,
    pub passed: bool,
    pub at: f64,
}

/// Unix seconds now; 0 if the clock is before 1970.
pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// A JSON file as its type; none when absent, unreadable or not that type
/// (a cache, a file only looked at). State that is changed is read with
/// [`read_state`], which says why it could not be read.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// A state file (`what`: "the claims") read to be changed: its default when
/// absent; unreadable or not the JSON agentq writes, an error naming the
/// file, so a change never writes over state it could not read.
pub fn read_state<T: DeserializeOwned + Default>(path: &Path, what: &str) -> Result<T, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(describe(&format!("read {what} from"), path, &e)),
    };
    serde_json::from_str(&text).map_err(|e| {
        format!(
            "could not read {what} from {}: it is not the JSON agentq writes ({e}).\
             \n  agentq writes it whole and renames it into place, so something else changed it: \
             restore it, or move it aside to start {what} afresh.",
            path.display()
        )
    })
}

/// A state file read to be shown: as [`read_state`], a failure warned once
/// and the default shown.
pub fn load_state<T: DeserializeOwned + Default>(path: &Path, what: &str) -> T {
    read_state(path, what).unwrap_or_else(|e| {
        warn_once(&e);
        T::default()
    })
}

/// Written whole beside, then renamed over: a reader sees the old or the new.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    save_json(path, value, "write")
}

/// As [`write_json`], a failure said as `could not {doing} {path}` with
/// its cause and fix ([`describe`]): `doing` is "save the claims to".
pub fn save_json<T: Serialize>(path: &Path, value: &T, doing: &str) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| format!("could not {doing} {}: {e}", path.display()))?;
    write_bytes(path, text.as_bytes(), doing)
}

/// As [`write_json`], for bytes already made.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_bytes(path, bytes, "write")
}

fn write_bytes(path: &Path, bytes: &[u8], doing: &str) -> Result<(), String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{}-{n}", std::process::id()));
    let written = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, path));
    written.map_err(|e| {
        // A half-written copy (a full disk) is not left behind.
        let _ = fs::remove_file(&tmp);
        describe(doing, path, &e)
    })
}

/// A file's text, removed as it is read: notices are told once. A file
/// that cannot be removed is warned of, as it will be told again.
pub fn take_file(path: &Path) -> String {
    let Ok(text) = fs::read_to_string(path) else { return String::new() };
    or_warn(fs::remove_file(path), "clear the notices already told in", path);
    text
}

/// A file's modification time in Unix seconds; 0 when the system cannot say.
pub fn mtime(meta: &fs::Metadata) -> f64 {
    meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

/// Appended to the file, made if absent; a failure is warned once, with
/// the path, and does not stop the command.
pub fn append(path: &Path, text: &str) {
    let r = OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| f.write_all(text.as_bytes()));
    or_warn(r, "append to", path);
}

impl Store {
    /// The store in `root`, its folders made.
    pub fn open(root: &Path) -> Result<Store, String> {
        Self::make_dirs(root)?;
        let store = Store::at(root);
        store.check_mode()?;
        Ok(store)
    }

    fn make_dirs(root: &Path) -> Result<(), String> {
        for d in ["jobs", "results", "batches"] {
            let dir = root.join(d);
            fs::create_dir_all(&dir).map_err(|e| describe("make the state folder", &dir, &e))?;
        }
        Ok(())
    }

    /// The store in `root` as it is, its folders not made.
    pub fn at(root: &Path) -> Store {
        Store { root: root.to_path_buf(), kept: Default::default(), database: None }
    }

    pub fn is_redb(&self) -> bool {
        self.database.is_some()
    }

    fn check_mode(&self) -> Result<(), String> {
        if !self.is_redb() && self.path(database::FILE).try_exists().map_err(|e| e.to_string())? {
            return Err(format!(
                "{} is a migrated queue. Use the runner with control.database = \"redb\".",
                self.root.display()
            ));
        }
        Ok(())
    }

    /// The state lock (blocking): every read-change-write of state takes it.
    /// A lock that cannot be opened or taken is an error naming the file,
    /// who runs agentq, who owns the file, and the fix ([`describe`]).
    pub fn lock(&self) -> Result<Guard, String> {
        let path = self.root.join("state.lock");
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| describe("open the queue's state lock", &path, &e))?;
        f.lock().map_err(|e| describe("take the queue's state lock", &path, &e))?;
        self.check_mode()?;
        Ok(Guard(f))
    }

    /// The next ticket, `t1`, `t2`, ...: counted under the lock it is given.
    pub fn next_ticket(&self, g: &Guard) -> Result<String, String> {
        self.next_number(g, "next_ticket", "t", "jobs")
    }

    /// Batches are counted apart from tickets: `b1`, `b2`, ...
    pub fn next_batch(&self, g: &Guard) -> Result<String, String> {
        self.next_number(g, "next_batch", "b", "batches")
    }

    /// The next number of the counter in `file`, counted on. A counter that
    /// cannot be read is an error, never counted again from 1 over the
    /// older files in `counted` (the folder its numbers name).
    fn next_number(&self, _g: &Guard, file: &str, prefix: &str, counted: &str) -> Result<String, String> {
        if let Some(db) = &self.database {
            let n = db.next(file).map_err(|e| format!("redb {file}: {e}"))?;
            return Ok(format!("{prefix}{n}"));
        }
        let path = self.root.join(file);
        let n: u64 = match fs::read_to_string(&path) {
            Ok(text) => text.trim().parse().map_err(|_| {
                format!(
                    "could not read the counter in {}: {:?} is not a number.\n  Write the next free number in it \
                     (one past the highest in {}).",
                    path.display(),
                    text.trim(),
                    self.root.join(counted).display()
                )
            })?,
            Err(e) if e.kind() == ErrorKind::NotFound => 1,
            Err(e) => return Err(describe("read the counter in", &path, &e)),
        };
        write_bytes(&path, (n + 1).to_string().as_bytes(), "count on in")?;
        Ok(format!("{prefix}{n}"))
    }

    fn job_path(&self, ticket: &str) -> PathBuf {
        self.root.join("jobs").join(format!("{ticket}.json"))
    }

    /// The ticket's job as its file says; none when absent or unreadable.
    pub fn job(&self, ticket: &str) -> Option<Job> {
        if let Some(db) = &self.database {
            return database::read(db.job(ticket));
        }
        read_json(&self.job_path(ticket))
    }

    /// The job's file written whole; a failure names the file and the fix.
    pub fn write_job(&self, job: &Job) -> Result<(), String> {
        self.write_jobs(std::slice::from_ref(job))
    }

    /// Publish one operation under the caller's state lock. Redb commits
    /// every change together. In file mode order the new ticket first so
    /// failure to create it leaves the tickets it replaces untouched.
    pub fn write_jobs(&self, jobs: &[Job]) -> Result<(), String> {
        if jobs.is_empty() {
            return Ok(());
        }
        if let Some(db) = &self.database {
            return db.save(jobs).map_err(|e| format!("save {} to redb: {e}", jobs[0].ticket));
        }
        self.check_mode()?;
        jobs.iter().try_for_each(|job| self.write_file_job(job))
    }

    fn write_file_job(&self, job: &Job) -> Result<(), String> {
        let old = self.job(&job.ticket);
        save_json(&self.job_path(&job.ticket), job, &format!("save job {} to", job.ticket))?;
        // A failed append cannot undo a published ticket. Tell the operator
        // without prompting the client to submit the same request twice.
        if let Some(event) = events::transition(old.as_ref(), job, false) {
            append(&self.path("events.jsonl"), &format!("{event}\n"));
        }
        Ok(())
    }

    /// Every job, in ticket order.
    pub fn jobs(&self) -> Vec<Job> {
        self.select_jobs(|_| true)
    }

    pub(crate) fn select_jobs(&self, keep: impl Fn(&Job) -> bool) -> Vec<Job> {
        if let Some(db) = &self.database {
            return database::read(db.select(keep));
        }
        self.kept.select(&self.root.join("jobs"), keep)
    }

    /// The limit estimator uses only successful runs with identical arguments.
    pub(crate) fn past_runs(&self, jobs: &[Job]) -> Vec<Job> {
        if let Some(db) = &self.database {
            return database::read(db.past_runs(jobs));
        }
        let requests: std::collections::BTreeSet<_> =
            jobs.iter().filter(|j| j.status.active() && j.expect_s.is_none()).map(|j| (&j.kind, &j.args)).collect();
        self.select_jobs(|j| j.status == crate::job::Status::Passed && requests.contains(&(&j.kind, &j.args)))
    }

    /// Queued and active tickets in ticket order, excluding completed history.
    pub fn unfinished(&self) -> Vec<Job> {
        self.pending().to_vec()
    }

    /// Shared across lane polls until a job file changes.
    pub(crate) fn pending(&self) -> std::sync::Arc<[Job]> {
        if let Some(db) = &self.database {
            return database::read(db.pending());
        }
        self.kept.pending(&self.root.join("jobs"))
    }

    /// Changes one job under the lock; the job as changed, none for no such
    /// job. The lock or the write failing is an error.
    pub fn update(&self, ticket: &str, f: impl FnOnce(&mut Job)) -> Result<Option<Job>, String> {
        let _g = self.lock()?;
        let Some(mut job) = self.job(ticket) else { return Ok(None) };
        f(&mut job);
        self.write_job(&job)?;
        Ok(Some(job))
    }

    /// The ticket's results folder, made if absent (a failure warned once).
    pub fn results(&self, ticket: &str) -> PathBuf {
        let d = self.root.join("results").join(ticket);
        or_warn(fs::create_dir_all(&d), "make the results folder", &d);
        d
    }

    /// The batch's folder (its shared log), made if absent (a failure warned once).
    pub fn batch_dir(&self, batch: &str) -> PathBuf {
        let d = self.root.join("batches").join(batch);
        or_warn(fs::create_dir_all(&d), "make the batch folder", &d);
        d
    }

    /// The hold, while it is on and younger than `max_s` (0: any age).
    pub fn hold(&self, max_s: u64, now: f64) -> Option<Hold> {
        let h: Hold = if let Some(db) = &self.database {
            match db.hold() {
                Ok(value) => value?,
                Err(e) => {
                    let reason = format!("cannot read redb hold: {e}");
                    warn_once(&reason);
                    return Some(Hold { reason, by: "runner".into(), since: now });
                }
            }
        } else {
            read_json(&self.root.join("hold.json"))?
        };
        let expired = max_s > 0 && now - h.since > max_s as f64;
        (!expired).then_some(h)
    }

    /// Puts the hold on, or lifts it; a hold that cannot be lifted is an error.
    pub fn set_hold(&self, hold: Option<&Hold>) -> Result<(), String> {
        if let Some(db) = &self.database {
            return db.set_hold(hold).map_err(|e| format!("set redb hold: {e}"));
        }
        self.check_mode()?;
        let path = self.root.join("hold.json");
        match hold {
            Some(h) => save_json(&path, h, "save the hold to"),
            None => match fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => Err(describe("lift the hold: remove", &path, &e)),
                _ => Ok(()),
            },
        }
    }

    /// Every timed run kept, oldest first; lines that do not read are skipped.
    pub fn timings(&self) -> Vec<Timing> {
        if let Some(db) = &self.database {
            return database::read(db.timings());
        }
        fs::read_to_string(self.root.join("durations.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// One more timed run for the estimates, a line of `durations.jsonl`.
    pub fn add_timing(&self, t: &Timing) -> Result<(), String> {
        if let Some(db) = &self.database {
            return db.add_timing(t).map_err(|e| format!("append redb timing: {e}"));
        }
        self.check_mode()?;
        let path = self.root.join("durations.jsonl");
        // A struct of strings and numbers always serializes.
        let line = serde_json::to_string(t).expect("a timing serializes");
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| writeln!(f, "{line}"))
            .map_err(|e| describe("keep a run's time in", &path, &e))
    }

    /// A file of the state folder by name (`claims.json`).
    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Store {
    pub fn jobs_by_agent(&self, agent: &str) -> Vec<Job> {
        if let Some(db) = &self.database {
            return database::read(db.agent(agent));
        }
        self.select_jobs(|job| job.agent == agent)
    }

    pub fn jobs_by_group(&self, group: &str) -> Vec<Job> {
        if let Some(db) = &self.database {
            return database::read(db.group(group));
        }
        self.select_jobs(|job| job.workflow.group.as_deref() == Some(group))
    }

    /// Persistent transitions strictly after the opaque numeric cursor.
    pub fn events(&self, since: u64) -> Result<Vec<(u64, serde_json::Value)>, String> {
        match &self.database {
            Some(db) => db.events(since).map_err(|e| format!("read redb events: {e}")),
            None => events::read(&self.path("events.jsonl"), since),
        }
    }
}
