//! Agents' notices: lines the queue leaves for an agent in `notices/`, kept
//! like email: reading marks them seen, nothing is deleted, and the whole
//! archive stays for `notices --all`. Each kind of news has its own file,
//! so a command tells only the kinds it should.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::store::{append, or_warn, warn_once, Store};

/// A kind of news, a file of its own: `notices/{agent}{suffix}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    /// The agent's changed files found not ready (`readiness::notify`).
    Readiness,
    /// Its stale claims the runner released (`claims::stale`).
    Released,
    /// Its requests the owner decided (`owner`).
    Owner,
    /// Its jobs overdue, stopped or waiting on others' files, and files of
    /// its breaking others' jobs (`limits`, `runner::prebuild`).
    Limits,
}

impl Channel {
    /// Every channel, in the order `notices` tells them.
    pub const ALL: [Channel; 4] = [Channel::Readiness, Channel::Released, Channel::Owner, Channel::Limits];

    fn suffix(self) -> &'static str {
        match self {
            Channel::Readiness => "",
            Channel::Released => ".released",
            Channel::Owner => ".owner",
            Channel::Limits => ".limits",
        }
    }
}

fn path(store: &Store, agent: &str, channel: Channel) -> PathBuf {
    store.path(&format!("notices/{agent}{}", channel.suffix()))
}

/// Whether the name may be a file name here. A bad one is refused at the
/// command line too; this is the library's own backstop, so a name can
/// never point outside the state folder.
fn named(agent: &str) -> bool {
    match crate::owner::prompt::agent_name(agent) {
        Ok(_) => true,
        Err(e) => {
            warn_once(&format!("notices: {e}"));
            false
        }
    }
}

/// How much of each notice file has been seen: the file's name to its line
/// count, in `notices/seen.json`. A file shortened or remade (pruned)
/// starts again from the top.
#[derive(Default, Serialize, Deserialize)]
struct Seen(BTreeMap<String, usize>);

fn seen_path(store: &Store) -> PathBuf {
    store.path("notices/seen.json")
}

fn load_seen(store: &Store) -> Seen {
    crate::store::read_json(&seen_path(store)).unwrap_or_default()
}

fn save_seen(store: &Store, seen: &Seen) {
    crate::store::warned(crate::store::write_json(&seen_path(store), seen));
}

/// Leaves `line` for the agent; the folder is made if absent, and a failure
/// is warned once with the path.
pub fn tell(store: &Store, agent: &str, channel: Channel, line: &str) {
    if !named(agent) {
        return;
    }
    let folder = store.path("notices");
    or_warn(std::fs::create_dir_all(&folder), "make the notices folder", &folder);
    append(&path(store, agent, channel), &format!("{line}\n"));
}

/// The channel's notices not yet seen, as written; marked seen, not
/// deleted: the file stays whole for [`archive`].
pub fn take(store: &Store, agent: &str, channel: Channel) -> String {
    if !named(agent) {
        return String::new();
    }
    let text = std::fs::read_to_string(path(store, agent, channel)).unwrap_or_default();
    if text.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut seen = load_seen(store);
    let key = format!("{agent}{}", channel.suffix());
    let start = match seen.0.get(&key) {
        Some(&n) if n <= lines.len() => n,
        _ => 0,
    };
    let out = &lines[start..];
    seen.0.insert(key, lines.len());
    save_seen(store, &seen);
    match out.is_empty() {
        true => String::new(),
        false => format!("{}\n", out.join("\n")),
    }
}

/// The channel's whole file, seen or not; nothing marked.
pub fn archive(store: &Store, agent: &str, channel: Channel) -> String {
    if !named(agent) {
        return String::new();
    }
    std::fs::read_to_string(path(store, agent, channel)).unwrap_or_default()
}

/// The channel's notices not yet seen, as `notice: ` lines to append to a
/// command's output; marked seen, not deleted.
pub fn take_lines(store: &Store, agent: &str, channel: Channel) -> String {
    lines(&take(store, agent, channel))
}

/// Each line of a notices file as a line to append to a command's output.
pub fn lines(text: &str) -> String {
    text.lines().map(|l| format!("\nnotice: {l}")).collect()
}

/// `notices`: every channel's unseen news, the files not ready first as
/// written, the rest as `notice: ` lines; marked seen. Empty when none.
pub fn all_for(store: &Store, agent: &str) -> String {
    let rest: String = Channel::ALL[1..].iter().map(|c| take_lines(store, agent, *c)).collect();
    let text = take(store, agent, Channel::Readiness).trim_end().to_string() + &rest;
    text.trim_start().to_string()
}

/// `notices --all`: every channel's whole archive, seen or not; nothing
/// marked.
pub fn archive_for(store: &Store, agent: &str) -> String {
    let rest: String = Channel::ALL[1..].iter().map(|c| lines(&archive(store, agent, *c))).collect();
    let text = archive(store, agent, Channel::Readiness).trim_end().to_string() + &rest;
    text.trim_start().to_string()
}

/// Notice files untouched for `age_s` dropped, each with its seen-mark:
/// the archive is kept as long as the logs are.
pub fn prune(store: &Store, age_s: f64, now: f64) {
    let Ok(entries) = std::fs::read_dir(store.path("notices")) else { return };
    let mut seen = load_seen(store);
    let mut changed = false;
    for e in entries.flatten() {
        let p = e.path();
        if p.file_name().is_some_and(|n| n == "seen.json") {
            continue;
        }
        let old = std::fs::metadata(&p).map(|m| now - crate::store::mtime(&m) >= age_s).unwrap_or(false);
        if old {
            let _ = std::fs::remove_file(&p);
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                seen.0.remove(name);
            }
            changed = true;
        }
    }
    if changed {
        save_seen(store, &seen);
    }
}
