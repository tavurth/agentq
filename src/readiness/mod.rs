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
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::claims::Claims;
use crate::notices::{self, Channel};
use crate::store::{mtime, read_json, warn_once, write_json, Store};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ReadyRules {
    /// A changed file must be untouched this long, in seconds.
    pub quiet_s: u64,
    /// Tier 1 for `.rs`: parsed with syn (needs the `rust` feature).
    pub parse_rust: bool,
    /// Tier 1 for files of these extensions: `()[]{}` matched outside
    /// `//`, `#` and `/* */` comments and quoted strings, for languages
    /// with no parser at hand.
    pub brackets: Vec<String>,
    /// Tier 1 by the project's own parser, per extension: the command run
    /// on a changed file from the root, `{file}` replaced by its path
    /// (appended when absent). A nonzero exit marks the file not ready,
    /// the first line of its output the reason. A parser for an extension
    /// takes precedence over the built-in checks for it. Results are
    /// cached by the file's time and size, so a file is parsed again only
    /// when it is saved again.
    pub parsers: BTreeMap<String, Vec<String>>,
    /// Seconds a parser command may run before it is killed and the file
    /// let through.
    pub parser_timeout_s: u64,
}

impl Default for ReadyRules {
    fn default() -> Self {
        ReadyRules {
            quiet_s: 45,
            parse_rust: cfg!(feature = "rust"),
            brackets: Vec::new(),
            parsers: BTreeMap::new(),
            parser_timeout_s: 30,
        }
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
        ["does not parse", "brackets", "parser:", "cargo check"].iter().any(|p| self.why.starts_with(p))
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

/// Tier 1 of one changed file: the project's own parser command for its
/// extension where one is configured, else the built-in checks (the Rust
/// parser, bracket matching).
fn tier1_fault(root: &Path, file: &str, rules: &ReadyRules) -> Option<String> {
    let ext = file.rsplit_once('.').map(|(_, e)| e);
    if let Some(cmd) = ext.and_then(|e| rules.parsers.get(e)) {
        return parser_fault(root, file, cmd, rules.parser_timeout_s);
    }
    let text = fs::read_to_string(root.join(file)).unwrap_or_default();
    parse_fault(file, &text, rules)
}

/// The project's parser run on one changed file: a nonzero exit is a
/// fault, the first line of its output the reason. A command that cannot
/// start, or that runs past the timeout, is warned of once and the file
/// let through: a missing or hung parser must not hold the whole queue.
fn parser_fault(root: &Path, file: &str, cmd: &[String], timeout_s: u64) -> Option<String> {
    let (program, rest) = cmd.split_first()?;
    let placed = rest.iter().any(|a| a.contains("{file}"));
    let mut command = Command::new(program);
    command
        .args(rest.iter().map(|a| a.replace("{file}", file)))
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !placed {
        command.arg(file);
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn_once(&format!("readiness: the parser {program:?} could not start: {e}; its files are let through"));
            return None;
        }
    };
    // The output read on threads of its own, so a full pipe cannot block
    // the child while this thread polls it.
    let stdout = child.stdout.take().map(read_pipe);
    let stderr = child.stderr.take().map(read_pipe);
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= Duration::from_secs(timeout_s.max(1)) {
                    let _ = child.kill();
                    let _ = child.wait();
                    warn_once(&format!(
                        "readiness: the parser {program:?} ran past {timeout_s} s on {file}; the file is let through"
                    ));
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    let collected = |t: Option<std::thread::JoinHandle<std::io::Result<String>>>| {
        t.and_then(|t| t.join().ok()).and_then(|r| r.ok()).unwrap_or_default()
    };
    let (out, err) = (collected(stdout), collected(stderr));
    status.filter(|s| !s.success()).map(|s| {
        let text = if err.trim().is_empty() { out } else { err };
        let line = text.lines().next().unwrap_or("").trim();
        match line.is_empty() {
            true => format!("parser: exited {s}"),
            false => format!("parser: {line}"),
        }
    })
}

/// A child's pipe read to its end on a thread of its own.
fn read_pipe(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<std::io::Result<String>> {
    std::thread::spawn(move || {
        let mut s = String::new();
        pipe.read_to_string(&mut s).map(|_| s)
    })
}

/// Unmatched `()[]{}` outside `//`, `#` and `/* */` comments and quoted
/// strings, said with its line. A string ends at its newline, so an
/// unterminated one cannot hide the rest of the file.
pub fn brackets(text: &str) -> Option<String> {
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut line = 1usize;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            line += 1;
            quote = None;
            continue;
        }
        if let Some(q) = quote {
            if c == '\\' {
                chars.next();
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '/' if chars.peek() == Some(&'/') => skip_line(&mut chars, &mut line),
            '/' if chars.peek() == Some(&'*') => skip_block(&mut chars, &mut line),
            '#' => skip_line(&mut chars, &mut line),
            '"' | '\'' => quote = Some(c),
            '(' | '[' | '{' => stack.push((c, line)),
            ')' | ']' | '}' => {
                let want = match c {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                match stack.pop() {
                    Some((open, _)) if open == want => {}
                    Some((open, at)) => {
                        return Some(format!("brackets: `{c}` on line {line} closes `{open}` from line {at}"))
                    }
                    None => return Some(format!("brackets: `{c}` on line {line} closes nothing")),
                }
            }
            _ => {}
        }
    }
    stack.pop().map(|(open, at)| format!("brackets: `{open}` from line {at} is never closed"))
}

/// The rest of a line comment, its newline counted.
fn skip_line(chars: &mut std::iter::Peekable<std::str::Chars>, line: &mut usize) {
    for c in chars.by_ref() {
        if c == '\n' {
            *line += 1;
            break;
        }
    }
}

/// The rest of a `/* */` block comment, its newlines counted.
fn skip_block(chars: &mut std::iter::Peekable<std::str::Chars>, line: &mut usize) {
    chars.next(); // the '*'
    let mut prev = '*';
    for c in chars.by_ref() {
        if c == '\n' {
            *line += 1;
        }
        if prev == '*' && c == '/' {
            break;
        }
        prev = c;
    }
}

#[derive(Default, Serialize, Deserialize)]
struct ParseCache {
    /// The rules the faults were found under: a changed config starts the
    /// cache again, so a new parser is not answered with an old fault.
    #[serde(default)]
    rules: u64,
    #[serde(default)]
    files: BTreeMap<String, (u128, u64, Option<String>)>,
}

/// The rules as a number, for the parse cache's invalidation.
fn rules_hash(rules: &ReadyRules) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{rules:?}").hash(&mut h);
    h.finish()
}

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
    let rules_at = rules_hash(rules);
    let mut dirty = cache.rules != rules_at;
    if dirty {
        cache = ParseCache { rules: rules_at, files: BTreeMap::new() };
    }
    let mut out = Vec::new();
    for f in files {
        let Ok(meta) = fs::metadata(root.join(f)) else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        let stamp = (mtime(&meta) * 1e9) as u128;
        let fault = match cache.files.get(f) {
            Some((m, s, fault)) if *m == stamp && *s == meta.len() => fault.clone(),
            _ => {
                let fault = tier1_fault(root, f, rules);
                dirty = true;
                cache.files.insert(f.clone(), (stamp, meta.len(), fault.clone()));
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
    let keep: std::collections::BTreeSet<_> = files.iter().collect();
    let before = cache.files.len();
    cache.files.retain(|k, _| keep.contains(k));
    if dirty || before != cache.files.len() {
        crate::store::warned(write_json(&cache_path, &cache));
    }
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
    if seen != blocks {
        crate::store::warned(write_json(&seen_path, &blocks.to_vec()));
    }
}

/// The agent's notices, cleared as read.
pub fn take_notices(store: &Store, agent: &str) -> String {
    notices::take(store, agent, Channel::Readiness)
}
