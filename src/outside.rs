//! Heavy processes running outside the queue (the config's
//! `outside.programs` not started by the runner), for the board: the way
//! direct runs are seen while agents learn to submit.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

use crate::config::OutsideRules;

/// `(pid, command)` of heavy processes not under `runner` (a pid), from `ps` lines `pid ppid command`.
pub fn find(rules: &OutsideRules, ps: &str, runner: Option<i32>) -> Vec<(i32, String)> {
    commands(rules, ps, runner).into_iter().map(|(pid, c)| (pid, short(&c))).collect()
}

fn commands(rules: &OutsideRules, ps: &str, runner: Option<i32>) -> Vec<(i32, String)> {
    let mut parent: BTreeMap<i32, i32> = BTreeMap::new();
    let mut cmd: BTreeMap<i32, String> = BTreeMap::new();
    for line in ps.lines() {
        let mut it = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (it.next().and_then(|p| p.parse().ok()), it.next().and_then(|p| p.parse().ok()))
        else {
            continue;
        };
        parent.insert(pid, ppid);
        cmd.insert(pid, it.collect::<Vec<_>>().join(" "));
    }
    let under_runner = |mut p: i32| {
        let mut seen = BTreeSet::new();
        while let Some(&pp) = parent.get(&p) {
            if Some(pp) == runner || Some(p) == runner {
                return true;
            }
            if !seen.insert(p) || pp <= 1 {
                return false;
            }
            p = pp;
        }
        false
    };
    let heavy = |c: &str| {
        let exe = c.split_whitespace().next().unwrap_or_default();
        let name = exe.rsplit('/').next().unwrap_or(exe);
        rules.programs.iter().any(|p| p == name) && !rules.ignore.iter().any(|i| c.contains(i.as_str()))
    };
    let mut out: Vec<(i32, String)> =
        cmd.iter().filter(|(p, c)| heavy(c) && !under_runner(**p)).map(|(p, c)| (*p, c.clone())).collect();
    // A program's own children (cargo's rustc) are its; list the outermost only.
    let listed: BTreeSet<i32> = out.iter().map(|(p, _)| *p).collect();
    out.retain(|(p, _)| parent.get(p).is_none_or(|pp| !listed.contains(pp)));
    out
}

pub fn now_running(rules: &OutsideRules, runner: Option<i32>) -> Vec<(i32, String)> {
    processes(rules, runner).into_iter().map(|(pid, c)| (pid, short(&c))).collect()
}

/// Apply flags before shortening the board's display of long commands.
pub(crate) fn owner_running(rules: &OutsideRules, runner: Option<i32>) -> bool {
    processes(rules, runner)
        .iter()
        .any(|(_, command)| command.split_whitespace().any(|arg| rules.owner_flags.iter().any(|flag| arg == flag)))
}

fn processes(rules: &OutsideRules, runner: Option<i32>) -> Vec<(i32, String)> {
    if rules.programs.is_empty() {
        return Vec::new();
    }
    let Ok(out) = Command::new("ps").args(["-axo", "pid=,ppid=,command="]).output() else {
        return Vec::new();
    };
    commands(rules, &String::from_utf8_lossy(&out.stdout), runner)
}

/// A command for one board line: at most 200 characters (the board is a
/// summary; nothing of a job's own log is ever cut).
fn short(c: &str) -> String {
    match c.char_indices().nth(200) {
        Some((i, _)) => format!("{} ...", &c[..i]),
        None => c.to_string(),
    }
}
