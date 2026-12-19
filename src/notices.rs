//! Agents' notices: lines the queue leaves for an agent in `notices/`, told
//! once (by `notices`, and by `submit`, `claim` and `wait` where they
//! concern them) and cleared as read. Each kind of news has its own file,
//! so a command tells only the kinds it should.

use std::path::PathBuf;

use crate::store::{append, or_warn, take_file, Store};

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

/// Leaves `line` for the agent; the folder is made if absent, and a failure
/// is warned once with the path.
pub fn tell(store: &Store, agent: &str, channel: Channel, line: &str) {
    let folder = store.path("notices");
    or_warn(std::fs::create_dir_all(&folder), "make the notices folder", &folder);
    append(&path(store, agent, channel), &format!("{line}\n"));
}

/// The channel's notices not yet told, as written; cleared as read.
pub fn take(store: &Store, agent: &str, channel: Channel) -> String {
    take_file(&path(store, agent, channel))
}

/// The channel's notices not yet told, as `notice: ` lines to append to a
/// command's output; cleared as read.
pub fn take_lines(store: &Store, agent: &str, channel: Channel) -> String {
    lines(&take(store, agent, channel))
}

/// Each line of a notices file as a line to append to a command's output.
pub fn lines(text: &str) -> String {
    text.lines().map(|l| format!("\nnotice: {l}")).collect()
}

/// `notices`: every channel's news, the files not ready first as written,
/// the rest as `notice: ` lines; none when there is none.
pub fn all_for(store: &Store, agent: &str) -> String {
    let rest: String = Channel::ALL[1..].iter().map(|c| take_lines(store, agent, *c)).collect();
    let text = take(store, agent, Channel::Readiness).trim_end().to_string() + &rest;
    text.trim_start().to_string()
}
