//! Compile errors put to the file they are in and the agent claiming it,
//! so a requester reads "failed to compile: crates/x/src/y.rs:12 (claimed
//! by DEV)" instead of debugging another agent's half-written file.

use std::path::Path;

use serde_json::Value;

use crate::claims::{normalize, Claims};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diag {
    pub file: String,
    pub line: u64,
    /// The error's first line (`error[E0425]: cannot find value ...`).
    pub message: String,
    /// The package it was compiling, when cargo said.
    pub package: Option<String>,
}

/// The error of one `compiler-message` line of cargo's JSON, at its
/// primary span; None for warnings and anything else.
pub fn from_json(msg: &Value, root: &Path) -> Option<(Diag, String)> {
    if msg["reason"] != "compiler-message" || msg["message"]["level"] != "error" {
        return None;
    }
    let m = &msg["message"];
    let span = m["spans"].as_array()?.iter().find(|s| s["is_primary"] == true)?;
    let file = normalize(span["file_name"].as_str()?, root);
    let code = m["code"]["code"].as_str().map(|c| format!("[{c}]")).unwrap_or_default();
    let diag = Diag {
        file,
        line: span["line_start"].as_u64().unwrap_or(0),
        message: format!("error{code}: {}", m["message"].as_str().unwrap_or_default()),
        package: None,
    };
    Some((diag, msg["package_id"].as_str().unwrap_or_default().to_string()))
}

/// Errors read from a human log: an `error...` line, then its ` --> file:line:col`.
pub fn from_log(text: &str, root: &Path) -> Vec<Diag> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.starts_with("error") || l.starts_with("error: could not compile") {
            continue;
        }
        let arrow = lines[i + 1..].iter().take(4).find_map(|n| n.trim_start().strip_prefix("--> "));
        let Some(at) = arrow else { continue };
        let mut parts = at.rsplitn(3, ':');
        let (_col, line, file) = (parts.next(), parts.next(), parts.next());
        let (Some(line), Some(file)) = (line.and_then(|n| n.parse().ok()), file) else {
            continue;
        };
        out.push(Diag { file: normalize(file, root), line, message: l.to_string(), package: None });
    }
    out.dedup();
    out
}

/// One line a diagnostic: where, who claims it, what.
pub fn describe(d: &Diag, claims: &Claims) -> String {
    let who = claims.owner(&d.file).map_or("unclaimed".to_string(), |a| format!("claimed by {a}"));
    format!("failed to compile: {}:{} ({who}): {}", d.file, d.line, d.message)
}

/// The agents whose claimed files hold errors, each once.
pub fn culprits(diags: &[Diag], claims: &Claims) -> Vec<String> {
    let mut out: Vec<String> = diags.iter().filter_map(|d| claims.owner(&d.file).map(String::from)).collect();
    out.sort();
    out.dedup();
    out
}
