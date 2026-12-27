//! A binary waiting on a held build may become runnable on another lane
//! if its sources are restored. One differing direct input is sufficient
//! to keep waiting. Only the normal planner can authorize a run.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::fingerprint::{dep_info_files, Built, Snapshot};
use crate::job::Job;
use crate::needs::Needs;
use crate::runner::{Runner, POISONED};

#[derive(PartialEq, Clone)]
pub(super) struct Stamp(u64, u64, i64, i64, u64);

pub(super) fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    Some(Stamp(m.dev(), m.ino(), m.ctime(), m.ctime_nsec(), m.len()))
}

pub(super) struct Mismatch {
    source: PathBuf,
    source_at: Stamp,
    deps_at: Stamp,
    records_at: Stamp,
}

impl Mismatch {
    pub(super) fn find(r: &Runner, path: &str, built: &Built, now: &Snapshot, records_at: Stamp) -> Option<Self> {
        let deps = r.root.join(format!("{path}.d"));
        let deps_at = stamp(&deps)?;
        // Only direct workspace inputs remain dependencies independently
        // of a later refresh of the workspace graph.
        for file in dep_info_files(&fs::read_to_string(deps).ok()?) {
            let source = PathBuf::from(file);
            let Ok(local) = source.strip_prefix(&r.root) else { continue };
            if local.starts_with(crate::config::target_dir()) {
                continue;
            }
            let key = local.to_str()?;
            let Some(was) = built.files.get(key) else { continue };
            if now.get(key).is_none_or(|v| v == was) {
                continue;
            }
            // An edit can race the snapshot. Confirm the difference after
            // sampling metadata, so a restoration cannot pin a stale wait.
            let source_at = stamp(&source)?;
            if blake3::hash(&fs::read(&source).ok()?).to_hex().as_str() != was {
                return Some(Self { source, source_at, deps_at, records_at });
            }
        }
        None
    }
}

impl Runner {
    pub(super) fn still_needs_build(&self, job: &Job) -> bool {
        let Some(k) = self.rules.kinds.get(&job.kind) else { return false };
        let Some(bin) = &k.binary else { return false };
        if job.rebuilt || !k.on_binary() || Self::needs(job, k) != Needs::Built {
            return false;
        }
        let path = bin.path();
        let cache = self.mismatches.lock().expect(POISONED);
        let Some(m) = cache.get(&path) else { return false };
        stamp(&m.source).as_ref() == Some(&m.source_at)
            && stamp(&self.root.join(format!("{path}.d"))).as_ref() == Some(&m.deps_at)
            && stamp(&self.store.path("binaries.json")).as_ref() == Some(&m.records_at)
    }

    pub(super) fn needs(job: &Job, k: &crate::config::Kind) -> Needs {
        Needs::parse(k.binary_needs.as_deref().or(job.needs.as_deref()).unwrap_or(&k.default_needs))
            .unwrap_or(Needs::Built)
    }
}
