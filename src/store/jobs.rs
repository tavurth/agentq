//! The jobs as last read, kept between looks: the runner's lanes look at
//! every job twice a second, and the queue keeps a file for every job it
//! has had (over a thousand), so reading them all each time cost a fifth of
//! a core with nothing queued. A job file is only ever renamed into
//! `jobs/`, which changes the folder's time: while that stands the jobs are
//! as kept, and when it moves only the files whose time or size moved are
//! read again.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use crate::job::Job;
use crate::store::load_state;

#[derive(Debug, Default)]
pub struct Kept(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// The folder's time when last listed.
    folder: Option<SystemTime>,
    /// Each file's time and size when read, and the job read (none: did not parse).
    files: BTreeMap<PathBuf, (SystemTime, u64, Option<Job>)>,
    unfinished: Arc<[Job]>,
}

impl Kept {
    /// Every job in `dir`, read again only where it changed.
    fn refresh(&self, dir: &Path) -> MutexGuard<'_, State> {
        // Poisoned only by a panic in another thread while it read the jobs.
        let mut s = self.0.lock().expect("the kept jobs' lock is not poisoned");
        // Its time before the listing: a write during it moves the time on.
        let folder = fs::metadata(dir).and_then(|m| m.modified()).ok();
        if folder.is_none() || folder != s.folder {
            let mut files = BTreeMap::new();
            let entries = fs::read_dir(dir).into_iter().flatten().flatten();
            for e in entries.filter(|e| e.path().extension().is_some_and(|x| x == "json")) {
                let Ok(m) = e.metadata() else { continue };
                let (at, len, path) = (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), e.path());
                let job = match s.files.remove(&path) {
                    Some((t, l, job)) if t == at && l == len => job,
                    // A file that cannot be read is left out, warned of once.
                    _ => load_state::<Option<Job>>(&path, "the job"),
                };
                files.insert(path, (at, len, job));
            }
            // The common poll only needs outstanding tickets. Refresh that
            // subset at the same time as the authoritative directory view.
            let mut unfinished: Vec<Job> =
                files.values().filter_map(|(_, _, j)| j.as_ref()).filter(|j| !j.status.done()).cloned().collect();
            unfinished.sort_by_key(Job::number);
            *s = State { folder, files, unfinished: unfinished.into() };
        }
        s
    }

    pub fn pending(&self, dir: &Path) -> Arc<[Job]> {
        self.refresh(dir).unfinished.clone()
    }

    pub fn select(&self, dir: &Path, keep: impl Fn(&Job) -> bool) -> Vec<Job> {
        let s = self.refresh(dir);
        let mut jobs: Vec<Job> =
            s.files.values().filter_map(|(_, _, j)| j.as_ref()).filter(|j| keep(j)).cloned().collect();
        jobs.sort_by_key(Job::number);
        jobs
    }
}
