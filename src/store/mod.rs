//! The queue's files in its state folder: a JSON file a job, the hold,
//! the claims, the binaries' fingerprints and the timings. Every write is a
//! rename of a whole file; every change of state is made under one lock.

mod jobs;
mod lock_error;

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::job::Job;
use lock_error::lock_error;

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
    /// The jobs as last read, shared by its clones.
    kept: std::sync::Arc<jobs::Kept>,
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

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Written whole beside, then renamed over: a reader sees the old or the new.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    write_atomic(path, text.as_bytes())
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{}-{n}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// A file's text, removed as it is read: notices are told once.
pub fn take_file(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let _ = fs::remove_file(path);
    text
}

/// A file's modification time in Unix seconds; 0 when the system cannot say.
pub fn mtime(meta: &fs::Metadata) -> f64 {
    meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

/// Appended to the file, made if absent; a failure is ignored, as for a log line.
pub fn append(path: &Path, text: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(text.as_bytes());
    }
}

impl Store {
    pub fn open(root: &Path) -> Result<Store, String> {
        for d in ["jobs", "results", "batches"] {
            fs::create_dir_all(root.join(d)).map_err(|e| format!("{}: {e}", root.join(d).display()))?;
        }
        Ok(Store::at(root))
    }

    /// The store in `root` as it is, its folders not made.
    pub fn at(root: &Path) -> Store {
        Store { root: root.to_path_buf(), kept: Default::default() }
    }

    /// The state lock (blocking): every read-change-write of state takes it.
    /// A lock that cannot be opened or taken ends the command with a message
    /// naming the file, who runs agentq, who owns the file, and the fix.
    pub fn lock(&self) -> Guard {
        let path = self.root.join("state.lock");
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap_or_else(|e| panic!("{}", lock_error(&path, "open", &e)));
        f.lock().unwrap_or_else(|e| panic!("{}", lock_error(&path, "take", &e)));
        Guard(f)
    }

    pub fn next_ticket(&self, g: &Guard) -> String {
        self.next_number(g, "next_ticket", "t")
    }

    /// Batches are counted apart from tickets: `b1`, `b2`, ...
    pub fn next_batch(&self, g: &Guard) -> String {
        self.next_number(g, "next_batch", "b")
    }

    fn next_number(&self, _g: &Guard, file: &str, prefix: &str) -> String {
        let path = self.root.join(file);
        let n: u64 = fs::read_to_string(&path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(1);
        write_atomic(&path, (n + 1).to_string().as_bytes()).unwrap_or_else(|e| panic!("{file} writes: {e}"));
        format!("{prefix}{n}")
    }

    fn job_path(&self, ticket: &str) -> PathBuf {
        self.root.join("jobs").join(format!("{ticket}.json"))
    }

    pub fn job(&self, ticket: &str) -> Option<Job> {
        read_json(&self.job_path(ticket))
    }

    pub fn write_job(&self, job: &Job) {
        write_json(&self.job_path(&job.ticket), job).expect("a job file writes");
    }

    /// Every job, in ticket order.
    pub fn jobs(&self) -> Vec<Job> {
        self.kept.jobs(&self.root.join("jobs"))
    }

    /// Changes one job under the lock; the job as changed.
    pub fn update(&self, ticket: &str, f: impl FnOnce(&mut Job)) -> Option<Job> {
        let _g = self.lock();
        let mut job = self.job(ticket)?;
        f(&mut job);
        self.write_job(&job);
        Some(job)
    }

    pub fn results(&self, ticket: &str) -> PathBuf {
        let d = self.root.join("results").join(ticket);
        let _ = fs::create_dir_all(&d);
        d
    }

    pub fn batch_dir(&self, batch: &str) -> PathBuf {
        let d = self.root.join("batches").join(batch);
        let _ = fs::create_dir_all(&d);
        d
    }

    pub fn hold(&self, max_s: u64, now: f64) -> Option<Hold> {
        let h: Hold = read_json(&self.root.join("hold.json"))?;
        let expired = max_s > 0 && now - h.since > max_s as f64;
        (!expired).then_some(h)
    }

    pub fn set_hold(&self, hold: Option<&Hold>) {
        let path = self.root.join("hold.json");
        match hold {
            Some(h) => write_json(&path, h).expect("hold.json writes"),
            None => {
                let _ = fs::remove_file(path);
            }
        }
    }

    pub fn timings(&self) -> Vec<Timing> {
        fs::read_to_string(self.root.join("durations.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    pub fn add_timing(&self, t: &Timing) {
        let line = serde_json::to_string(t).expect("a timing serializes");
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("durations.jsonl"))
            .expect("durations.jsonl opens");
        let _ = writeln!(f, "{line}");
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}
