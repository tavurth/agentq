//! What a binary was built from: every workspace file in cargo's dep-info
//! for it (its crates' sources and anything they `include_str!`), its
//! crates' manifests and the lock, each hashed. Data read at
//! run time are not compile inputs, so they are not in it: a run after an
//! edit of such data runs on the binary already built.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::graph::Graph;
use crate::needs::Needs;
use crate::store::{read_json, read_state, save_json, write_json, Store};

/// Workspace-relative path (absolute for external crates) to its content hash.
pub type Snapshot = BTreeMap<String, String>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Built {
    pub fingerprint: String,
    pub files: Snapshot,
    pub crates: BTreeMap<String, String>,
    pub built_at: f64,
    pub ticket: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Run,
    Build(String),
    Fail(String),
}

/// The files of a dep-info line `target: a.rs b\ c.rs ...`.
pub fn dep_info_files(text: &str) -> Vec<String> {
    let line = text.lines().next().unwrap_or_default();
    let Some((_, deps)) = line.split_once(": ") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = deps.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => cur.extend(chars.next()),
            ' ' if !cur.is_empty() => out.push(std::mem::take(&mut cur)),
            ' ' => {}
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The files a binary is built from, from the root: the workspace files
/// its dep-info names, its crates' manifests, the root manifest and lock.
pub fn inputs(root: &Path, binary: &crate::config::Binary, graph: &Graph) -> Vec<String> {
    let dep = root.join(format!("{}.d", binary.path()));
    let mut files = Vec::new();
    let text = fs::read_to_string(dep).unwrap_or_default();
    for file in dep_info_files(&text) {
        let path = Path::new(&file);
        if let Ok(local) = path.strip_prefix(root) {
            if !local.starts_with(crate::config::target_dir()) {
                files.push(local.to_string_lossy().into_owned());
            }
        } else if let Some(dir) = graph.external.iter().find(|dir| path.starts_with(dir)) {
            // Only follow declared path crates used by this binary. Registry
            // sources are pinned by the lockfile, sibling sources can change.
            files.push(dir.join("Cargo.toml").to_string_lossy().into_owned());
            files.push(file);
        }
    }
    for c in graph.closure(std::slice::from_ref(&binary.package), false) {
        files.push(format!("{}/Cargo.toml", graph.packages[&c].dir));
    }
    files.extend(["Cargo.toml".to_string(), "Cargo.lock".to_string()]);
    files.sort();
    files.dedup();
    files
}

#[derive(Default, Serialize, Deserialize)]
struct HashCache(BTreeMap<String, (u128, u64, String)>);

/// Hashes of `files` now; unchanged files by their mtime and size from the
/// cache, so a check is cheap. A missing file hashes as `missing`.
pub fn snapshot(store: &Store, root: &Path, files: &[String]) -> Snapshot {
    if files.is_empty() {
        return Snapshot::new();
    }
    let mut dirty = false;
    let cache_path = store.path("hash_cache.json");
    let mut cache: HashCache = read_json(&cache_path).unwrap_or_default();
    let mut out = Snapshot::new();
    for f in files {
        let path = root.join(f);
        let Ok(meta) = fs::metadata(&path) else {
            out.insert(f.clone(), "missing".into());
            continue;
        };
        let mtime =
            meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        let hash = match cache.0.get(f) {
            Some((m, s, h)) if *m == mtime && *s == meta.len() => h.clone(),
            _ => {
                let h = fs::read(&path).map(|b| blake3::hash(&b).to_hex().to_string()).unwrap_or("missing".into());
                dirty = true;
                cache.0.insert(f.clone(), (mtime, meta.len(), h.clone()));
                h
            }
        };
        out.insert(f.clone(), hash);
    }
    if dirty {
        crate::store::warned(write_json(&cache_path, &cache));
    }
    out
}

pub fn fingerprint(files: &Snapshot) -> String {
    let mut h = blake3::Hasher::new();
    for (p, x) in files {
        h.update(p.as_bytes());
        h.update(b" ");
        h.update(x.as_bytes());
        h.update(b"\n");
    }
    h.finalize().to_hex()[..16].to_string()
}

/// A hash a crate (its files in the snapshot); the root's own under `(workspace)`.
pub fn crate_hashes(files: &Snapshot, graph: &Graph) -> BTreeMap<String, String> {
    let mut groups: BTreeMap<String, Snapshot> = BTreeMap::new();
    for (p, h) in files {
        let c = graph.crate_of(p).unwrap_or("(workspace)").to_string();
        groups.entry(c).or_default().insert(p.clone(), h.clone());
    }
    groups.into_iter().map(|(c, s)| (c, fingerprint(&s))).collect()
}

pub fn records(store: &Store) -> BTreeMap<String, Built> {
    read_json(&store.path("binaries.json")).unwrap_or_default()
}

/// Keeps the queue's build of the binary (only the build lane writes it).
/// A file that cannot be read is an error, never written over.
pub fn save_record(store: &Store, binary: &str, built: Built) -> Result<(), String> {
    let path = store.path("binaries.json");
    let mut all: BTreeMap<String, Built> = read_state(&path, "the binaries' builds")?;
    all.insert(binary.into(), built);
    save_json(&path, &all, "save the binaries' builds to")
}

/// What the request needs done before it runs. `record` is the queue's
/// last build of the binary, `valid` whether the binary on disk is still
/// that build (nobody rebuilt it since), `current` the binary's inputs as
/// they are now.
pub fn decide(
    needs: &Needs,
    exists: bool,
    record: Option<&Built>,
    valid: bool,
    current: &Snapshot,
    graph: &Graph,
) -> Decision {
    let rec = record.filter(|_| valid && exists);
    let now_fp = fingerprint(current);
    match needs {
        Needs::Any if exists => Decision::Run,
        Needs::Any => Decision::Build("the binary is not built".into()),
        Needs::Built => match rec {
            Some(r) if r.fingerprint == now_fp => Decision::Run,
            Some(r) => Decision::Build(format!("sources moved since its build ({} -> {now_fp})", r.fingerprint)),
            None => Decision::Build("no build of it recorded by the queue".into()),
        },
        Needs::Crates(list) => {
            let Some(r) = rec else { return Decision::Build("no build of it recorded by the queue".into()) };
            let now = crate_hashes(current, graph);
            for c in list {
                let Some(was) = r.crates.get(c) else {
                    return Decision::Fail(format!("crate {c} is not built into this binary"));
                };
                if now.get(c) != Some(was) {
                    return Decision::Build(format!("crate {c} moved since its build"));
                }
            }
            Decision::Run
        }
        Needs::Fingerprint(h) => match rec {
            Some(r) if &r.fingerprint == h => Decision::Run,
            _ if &now_fp == h => Decision::Build(format!("the sources are at {h} but the binary is not")),
            _ => Decision::Fail(format!(
                "no binary built from {h}: the sources are at {now_fp} now, and the queue never compiles old code"
            )),
        },
    }
}

/// The record of a finished build: what its inputs were before it began
/// (`pre`) against after; a file changed in between makes it uncertain,
/// which the next `built` request rebuilds.
pub fn after_build(pre: &Snapshot, post: &Snapshot, graph: &Graph, ticket: &str, now: f64) -> (Built, Option<String>) {
    let moved: Vec<&String> =
        post.iter().filter(|(p, h)| pre.get(*p).is_some_and(|w| w != *h)).map(|(p, _)| p).collect();
    let mut fp = fingerprint(post);
    let note = (!moved.is_empty()).then(|| {
        fp = format!("uncertain-{fp}");
        format!(
            "files changed while it built ({}): the binary's sources are not known, the next `built` request rebuilds",
            moved.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        )
    });
    let built = Built {
        fingerprint: fp,
        files: post.clone(),
        crates: crate_hashes(post, graph),
        built_at: now,
        ticket: ticket.into(),
    };
    (built, note)
}
