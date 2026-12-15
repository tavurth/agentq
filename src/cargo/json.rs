//! Cargo's `--message-format=json` read back: what was built (test
//! binaries among it), every error at its file, every message as rustc
//! rendered it for the log.

use std::path::Path;

use serde_json::Value;

use crate::cargo::attribute::{self, Diag};
use crate::graph::Graph;

#[derive(Clone, Debug, PartialEq)]
pub struct Artifact {
    pub package: String,
    pub target: String,
    /// `lib`, `bin`, `test`, ...
    pub kind: String,
    /// Built with the test harness.
    pub test: bool,
    pub executable: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Output {
    pub artifacts: Vec<Artifact>,
    pub errors: Vec<Diag>,
    /// Every diagnostic (warnings too), as rustc rendered it.
    pub rendered: Vec<String>,
}

pub fn parse(text: &str, root: &Path, graph: &Graph) -> Output {
    let mut out = Output::default();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let package = |v: &Value| {
            let id = v["package_id"].as_str().unwrap_or_default();
            graph.name_of_id(id).map(String::from).unwrap_or_else(|| id.to_string())
        };
        match v["reason"].as_str() {
            Some("compiler-artifact") => out.artifacts.push(Artifact {
                package: package(&v),
                target: v["target"]["name"].as_str().unwrap_or_default().into(),
                kind: v["target"]["kind"][0].as_str().unwrap_or_default().into(),
                test: v["profile"]["test"] == true,
                executable: v["executable"].as_str().map(String::from),
            }),
            Some("compiler-message") => {
                if let Some(r) = v["message"]["rendered"].as_str() {
                    out.rendered.push(r.to_string());
                }
                if let Some((mut d, _)) = attribute::from_json(&v, root) {
                    d.package = Some(package(&v));
                    out.errors.push(d);
                }
            }
            _ => {}
        }
    }
    out
}

impl Output {
    /// The test binaries of these packages, in the order cargo runs them.
    pub fn test_binaries(&self, packages: &[String]) -> Vec<&Artifact> {
        let rank = |k: &str| match k {
            "lib" | "proc-macro" => 0,
            "bin" => 1,
            "test" => 2,
            _ => 3,
        };
        let mut b: Vec<&Artifact> = self
            .artifacts
            .iter()
            .filter(|a| a.test && a.executable.is_some() && packages.contains(&a.package))
            .collect();
        b.sort_by(|x, y| {
            (x.package.as_str(), rank(&x.kind), x.target.as_str()).cmp(&(
                y.package.as_str(),
                rank(&y.kind),
                y.target.as_str(),
            ))
        });
        b.dedup_by(|x, y| x.executable == y.executable);
        b
    }

    /// Errors in any of these crates.
    pub fn errors_in(&self, crates: &std::collections::BTreeSet<String>) -> Vec<Diag> {
        self.errors.iter().filter(|d| d.package.as_ref().is_some_and(|p| crates.contains(p))).cloned().collect()
    }

    /// Every package here left something built.
    pub fn built_all(&self, packages: &[String]) -> bool {
        packages.iter().all(|p| self.artifacts.iter().any(|a| &a.package == p))
    }

    /// The text appended to a build log after cargo's own lines.
    pub fn diagnostics_section(&self) -> String {
        match self.rendered.is_empty() {
            true => "\n== cargo's diagnostics: none\n".into(),
            false => format!(
                "\n== cargo's diagnostics, as rustc rendered them ({})\n{}",
                self.rendered.len(),
                self.rendered.concat()
            ),
        }
    }
}
