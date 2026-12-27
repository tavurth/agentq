//! A binary waiting on a held build may become runnable on another lane
//! if its sources are restored. One differing direct input is sufficient
//! to keep waiting. Only the normal planner can authorize a run.

use crate::store::BuildVersion as Stamp;
use std::fs;
use std::path::PathBuf;

use crate::fingerprint::{dep_info_files, Built, Snapshot};
use crate::job::Job;
use crate::needs::Needs;
use crate::runner::{Runner, POISONED};

pub(super) struct Mismatch {
    source: PathBuf,
    source_at: Stamp,
    deps_at: Stamp,
    records_at: Stamp,
}

impl Mismatch {
    pub(super) fn find(r: &Runner, path: &str, built: &Built, now: &Snapshot, records_at: Stamp) -> Option<Self> {
        let deps = r.root.join(format!("{path}.d"));
        let deps_at = Stamp::file(&deps)?;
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
            let source_at = Stamp::file(&source)?;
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
        Stamp::file(&m.source).as_ref() == Some(&m.source_at)
            && Stamp::file(&self.root.join(format!("{path}.d"))).as_ref() == Some(&m.deps_at)
            && self.store.builds_version().as_ref() == Some(&m.records_at)
    }

    pub(super) fn needs(job: &Job, k: &crate::config::Kind) -> Needs {
        Needs::parse(k.binary_needs.as_deref().or(job.needs.as_deref()).unwrap_or(&k.default_needs))
            .unwrap_or(Needs::Built)
    }
}
