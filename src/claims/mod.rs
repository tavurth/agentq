//! Who works where, whether their files are whole, and when they expect
//! to ask for their next job.

pub mod stale;

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::store::{load_state, read_state, save_json, Store};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Claim {
    pub agent: String,
    /// From the repository root, no leading `./`, no trailing `/`.
    pub path: String,
    /// False while the agent says its files here are not whole (`unready`).
    pub ready: bool,
    pub since: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Plan {
    pub what: String,
    /// Unix seconds when the next request is expected.
    pub at: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Claims {
    pub claims: Vec<Claim>,
    pub plans: BTreeMap<String, Plan>,
    /// When each agent last said `ready`: a job waiting on its files tries again.
    #[serde(default)]
    pub said_ready: BTreeMap<String, f64>,
}

/// A path as the claims keep it.
pub fn normalize(path: &str, root: &Path) -> String {
    let root = root.to_string_lossy();
    // By whole components: a sibling folder that shares the root's name as a
    // prefix (`/repo-utils` beside `/repo`) is not inside it.
    let p = path.strip_prefix(root.as_ref()).filter(|rest| rest.is_empty() || rest.starts_with('/')).unwrap_or(path);
    let p = p.trim_start_matches('/').trim_start_matches("./").trim_end_matches('/');
    p.to_string()
}

/// One path is the other or lies inside it.
pub fn overlaps(a: &str, b: &str) -> bool {
    inside(a, b) || inside(b, a)
}

/// `p` is `dir` or lies under it (by whole components).
pub fn inside(p: &str, dir: &str) -> bool {
    dir.is_empty() || p == dir || (p.starts_with(dir) && p.as_bytes().get(dir.len()) == Some(&b'/'))
}

impl Claims {
    /// The claims to show; a file that cannot be read is warned of and shown empty.
    pub fn load(store: &Store) -> Claims {
        load_state(&store.path("claims.json"), "the claims")
    }

    /// The claims to change, under the state lock: a file that cannot be
    /// read is an error, never written over.
    pub fn load_to_change(store: &Store) -> Result<Claims, String> {
        read_state(&store.path("claims.json"), "the claims")
    }

    /// Written whole, under the state lock the caller holds.
    pub fn save(&self, store: &Store) -> Result<(), String> {
        save_json(&store.path("claims.json"), self, "save the claims to")
    }

    /// Adds paths to the agent's claim. Ready unless the agent says
    /// otherwise (`unready`): the files' readiness is found from them.
    pub fn claim(&mut self, agent: &str, paths: &[String], now: f64) {
        for p in paths {
            match self.claims.iter_mut().find(|c| c.agent == agent && c.path == *p) {
                // Claimed again: still working there, so not stale (`stale`).
                Some(c) => c.since = now,
                None => self.claims.push(Claim { agent: agent.into(), path: p.clone(), ready: true, since: now }),
            }
        }
    }

    /// Drops the agent's claims on these paths, or all of them and its plan.
    pub fn release(&mut self, agent: &str, paths: &[String]) {
        self.claims.retain(|c| c.agent != agent || (!paths.is_empty() && !paths.contains(&c.path)));
        if paths.is_empty() {
            self.plans.remove(agent);
        }
    }

    /// Marks the agent's claims (all, or those under `paths`) ready or not.
    /// The count changed.
    pub fn set_ready(&mut self, agent: &str, paths: &[String], ready: bool) -> usize {
        let mut n = 0;
        for c in self.claims.iter_mut().filter(|c| c.agent == agent) {
            if paths.is_empty() || paths.iter().any(|p| inside(&c.path, p)) {
                c.ready = ready;
                n += 1;
            }
        }
        n
    }

    /// The agent claiming `file` (the deepest claim holding it).
    pub fn owner(&self, file: &str) -> Option<&str> {
        self.claims.iter().filter(|c| inside(file, &c.path)).max_by_key(|c| c.path.len()).map(|c| c.agent.as_str())
    }

    /// Pairs of claims by different agents on overlapping paths.
    pub fn conflicts(&self) -> Vec<(&Claim, &Claim)> {
        let mut out = Vec::new();
        for (i, a) in self.claims.iter().enumerate() {
            for b in &self.claims[i + 1..] {
                if a.agent != b.agent && overlaps(&a.path, &b.path) {
                    out.push((a, b));
                }
            }
        }
        out
    }

    /// The claims their agents say are not whole.
    pub fn unready(&self) -> impl Iterator<Item = &Claim> {
        self.claims.iter().filter(|c| !c.ready)
    }
}

/// Whether a path is an input of a Rust build (a source, a manifest, the
/// lock, or a folder that may hold them); files under `runtime_dirs` are
/// read at run time and are not.
pub fn rust_input(path: &str, runtime_dirs: &[String]) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name.rsplit_once('.').map(|(_, e)| e);
    let data_dir = path.split('/').any(|c| runtime_dirs.iter().any(|d| d == c));
    match ext {
        Some("rs") => true,
        Some(_) => name == "Cargo.toml" || name == "Cargo.lock",
        None => !data_dir,
    }
}
