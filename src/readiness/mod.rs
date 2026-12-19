//! Readiness found without asking, cheapest first. Tier 1: each changed
//! Rust file parsed with `syn` (milliseconds, cached by mtime; the `rust`
//! feature), the brackets of each changed file of the configured
//! extensions matched. Tier 2: a file that parses must also have been quiet
//! for a while. Tier 3 is the claimer's own `unready` (in `claims`), tier 4
//! a real `cargo check` before a build (`check::check`, run by
//! `Runner::held_by_check`). A changed file is one git reports changed or
//! new. Past all four, a script kind's `prebuild` (`runner::prebuild`) is the
//! build itself: an error only in others' files holds the job until they change.

pub mod check;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::claims::Claims;
use crate::notices::{self, Channel};
use crate::store::{mtime, read_json, write_json, Store};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ReadyRules {
    /// A changed file must be untouched this long, in seconds.
    pub quiet_s: u64,
    /// Tier 1 for `.rs`: parsed with syn (needs the `rust` feature).
    pub parse_rust: bool,
    /// Tier 1 for files of these extensions: `()[]{}` matched outside `//`
    /// comments, for languages with no parser at hand.
    pub brackets: Vec<String>,
}

impl Default for ReadyRules {
    fn default() -> Self {
        ReadyRules { quiet_s: 45, parse_rust: cfg!(feature = "rust"), brackets: Vec::new() }
    }
}

/// A changed file that is not ready, and why.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Block {
    pub path: String,
    pub owner: Option<String>,
    pub why: String,
}

impl Block {
    /// A fault in the file itself (it does not parse, its brackets do not
    /// match, `cargo check` fails there), told to its owner; not a file
    /// still waiting to be quiet. The kinds are the `why` texts' openings.
    pub fn is_fault(&self) -> bool {
        ["does not parse", "brackets", "cargo check"].iter().any(|p| self.why.starts_with(p))
    }
}

/// Changed and new files, from the root (`git status`).
pub fn changed_files(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .current_dir(root)
        .output();
    let Ok(out) = out else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut files = Vec::new();
    let mut entries = text.split('\0').filter(|e| !e.is_empty());
    while let Some(e) = entries.next() {
        if e.len() < 4 {
            continue;
        }
        let (code, path) = e.split_at(3);
        if code.starts_with('R') || code.starts_with('C') {
            entries.next();
        }
        if !code.contains('D') {
            files.push(path.to_string());
        }
    }
    files
}

/// Tier 1 of one file's text: None when whole, else what is wrong.
pub fn parse_fault(path: &str, text: &str, rules: &ReadyRules) -> Option<String> {
    let ext = path.rsplit_once('.').map(|(_, e)| e);
    match ext {
        Some("rs") if rules.parse_rust => parse_rust(text),
        Some(e) if rules.brackets.iter().any(|b| b == e) => brackets(text),
        _ => None,
    }
}

#[cfg(feature = "rust")]
fn parse_rust(text: &str) -> Option<String> {
    syn::parse_file(text).err().map(|e| format!("does not parse: {e}"))
}

#[cfg(not(feature = "rust"))]
fn parse_rust(_text: &str) -> Option<String> {
    None
}

/// Unmatched `()[]{}` outside comments, said with its line.
pub fn brackets(text: &str) -> Option<String> {
    let mut stack: Vec<(char, usize)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let code = line.split("//").next().unwrap_or_default();
        for c in code.chars() {
            let want = match c {
                ')' => '(',
                ']' => '[',
                '}' => '{',
                '(' | '[' | '{' => {
                    stack.push((c, n + 1));
                    continue;
                }
                _ => continue,
            };
            match stack.pop() {
                Some((open, _)) if open == want => {}
                Some((open, at)) => {
                    return Some(format!("brackets: `{c}` on line {} closes `{open}` from line {at}", n + 1))
                }
                None => return Some(format!("brackets: `{c}` on line {} closes nothing", n + 1)),
            }
        }
    }
    stack.pop().map(|(open, at)| format!("brackets: `{open}` from line {at} is never closed"))
}

#[derive(Default, Serialize, Deserialize)]
struct ParseCache(BTreeMap<String, (u128, u64, Option<String>)>);

/// Tiers 1 and 2 over the changed files: the ones not ready. Parses are
/// cached by mtime and size, so only a file saved again is parsed again.
pub fn assess(
    store: &Store,
    root: &Path,
    files: &[String],
    claims: &Claims,
    rules: &ReadyRules,
    now: f64,
) -> Vec<Block> {
    let cache_path = store.path("parse_cache.json");
    let mut cache: ParseCache = read_json(&cache_path).unwrap_or_default();
    let mut out = Vec::new();
    for f in files {
        let Ok(meta) = fs::metadata(root.join(f)) else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        let stamp = (mtime(&meta) * 1e9) as u128;
        let fault = match cache.0.get(f) {
            Some((m, s, fault)) if *m == stamp && *s == meta.len() => fault.clone(),
            _ => {
                let text = fs::read_to_string(root.join(f)).unwrap_or_default();
                let fault = parse_fault(f, &text, rules);
                cache.0.insert(f.clone(), (stamp, meta.len(), fault.clone()));
                fault
            }
        };
        let age = now - mtime(&meta);
        let why = match fault {
            Some(fault) => fault,
            None if age < rules.quiet_s as f64 => {
                format!("changed {}s ago, ready when quiet for {} s", age.max(0.0) as u64, rules.quiet_s)
            }
            None => continue,
        };
        out.push(Block { path: f.clone(), owner: claims.owner(f).map(String::from), why });
    }
    cache.0.retain(|k, _| files.contains(k));
    crate::store::warned(write_json(&cache_path, &cache));
    out
}

/// Tells each owner of a newly unready file at once: a line in
/// `notices/<agent>`, read by `notices` and shown by `submit`.
pub fn notify(store: &Store, blocks: &[Block]) {
    let seen_path = store.path("notified.json");
    let seen: Vec<Block> = read_json(&seen_path).unwrap_or_default();
    for b in blocks.iter().filter(|b| b.is_fault()) {
        if seen.iter().any(|s| s.path == b.path && s.why == b.why) {
            continue;
        }
        let who = b.owner.as_deref().unwrap_or("unclaimed");
        notices::tell(store, who, Channel::Readiness, &format!("{}: {}", b.path, b.why));
    }
    crate::store::warned(write_json(&seen_path, &blocks.to_vec()));
}

/// The agent's notices, cleared as read.
pub fn take_notices(store: &Store, agent: &str) -> String {
    notices::take(store, agent, Channel::Readiness)
}
