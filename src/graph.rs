//! The workspace's crates and their path dependencies, from `cargo
//! metadata`: what a request compiles, for readiness and fingerprints.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Package {
    /// Its folder from the repository root.
    pub dir: String,
    pub version: String,
    /// Workspace crates it depends on, as (name, dev-only).
    pub deps: Vec<(String, bool)>,
    /// Its lib runs doctests.
    pub doctest: bool,
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Graph {
    pub packages: BTreeMap<String, Package>,
    /// Direct path dependencies outside the workspace, absent from --no-deps packages.
    pub external: BTreeSet<PathBuf>,
}

impl Graph {
    pub fn load(root: &Path) -> Result<Graph, String> {
        let out = Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--no-deps", "--offline"])
            .current_dir(root)
            .output()
            .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
        if !out.status.success() {
            return Err(format!("cargo metadata failed:\n{}", String::from_utf8_lossy(&out.stderr)));
        }
        let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))?;
        Ok(Graph::from_metadata(&v, root))
    }

    pub fn from_metadata(v: &Value, root: &Path) -> Graph {
        let mut external = BTreeSet::new();
        let names: BTreeSet<String> = v["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["name"].as_str().map(String::from))
            .collect();
        let mut packages = BTreeMap::new();
        for p in v["packages"].as_array().into_iter().flatten() {
            let Some(name) = p["name"].as_str() else {
                continue;
            };
            let manifest = p["manifest_path"].as_str().unwrap_or_default();
            let dir = manifest.trim_end_matches("/Cargo.toml");
            let dir = crate::claims::normalize(dir, root);
            let deps = p["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| {
                    let path = Path::new(d["path"].as_str()?);
                    if path.is_absolute() && !path.starts_with(root) {
                        external.insert(path.to_owned());
                        return None;
                    }
                    let n = d["name"].as_str()?;
                    names.contains(n).then(|| (n.to_string(), d["kind"].as_str() == Some("dev")))
                })
                .collect();
            let doctest =
                p["targets"].as_array().into_iter().flatten().any(|t| {
                    t["kind"].as_array().is_some_and(|k| k.iter().any(|x| x == "lib")) && t["doctest"] == true
                });
            let pkg = Package {
                dir,
                version: p["version"].as_str().unwrap_or_default().into(),
                deps,
                doctest,
                id: p["id"].as_str().unwrap_or_default().into(),
            };
            packages.insert(name.to_string(), pkg);
        }
        Graph { packages, external }
    }

    /// The workspace crates built for `roots`: their normal and build
    /// dependencies all the way down, and the roots' own dev dependencies
    /// when `tests` (a dependency's dev dependencies are never built).
    pub fn closure(&self, roots: &[String], tests: bool) -> BTreeSet<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut todo: Vec<(String, bool)> = roots.iter().map(|r| (r.clone(), tests)).collect();
        while let Some((name, with_dev)) = todo.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(p) = self.packages.get(&name) else {
                continue;
            };
            for (d, dev) in &p.deps {
                if !*dev || with_dev {
                    todo.push((d.clone(), false));
                }
            }
        }
        seen.retain(|n| self.packages.contains_key(n));
        seen
    }

    /// The crate whose folder holds `path` (the deepest).
    pub fn crate_of(&self, path: &str) -> Option<&str> {
        self.packages
            .iter()
            .filter(|(_, p)| crate::claims::inside(path, &p.dir))
            .max_by_key(|(_, p)| p.dir.len())
            .map(|(n, _)| n.as_str())
    }

    /// The package named by cargo's package id.
    pub fn name_of_id(&self, id: &str) -> Option<&str> {
        self.packages.iter().find(|(_, p)| p.id == id).map(|(n, _)| n.as_str())
    }
}
