//! The owner's requests as the board and `requests` show them, and whether
//! the runner can put them to the owner's dialog.

use std::fmt::Write as _;

use super::requests::{Request, Requests, State};
use crate::estimate::human;
use crate::names::cmd;
use crate::store::Store;

/// Whether the runner can show the owner's dialog, as it last found:
/// `ok`, or why not. Absent: no runner, or an approver that needs no dialog.
const DIALOG: &str = "owner_dialog.txt";

pub fn set_dialog(store: &Store, state: Option<&str>) {
    let path = store.path(DIALOG);
    match state {
        Some(s) => {
            if std::fs::read_to_string(&path).ok().as_deref() != Some(s) {
                crate::store::warned(crate::store::write_atomic(&path, s.as_bytes()));
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The line under waiting requests saying who will ask the owner.
fn dialog_line(store: &Store) -> Option<String> {
    let state = std::fs::read_to_string(store.path(DIALOG)).ok()?;
    crate::runner::serve::running(store)?;
    Some(match state.as_str() {
        "ok" => "  the runner puts each to the owner's dialog in turn".into(),
        why => format!(
            "  the runner cannot show the owner's dialog ({why}): approve at the terminal, or run the runner in the owner's session (README, \"The runner in the owner's session\")"
        ),
    })
}

/// The board's lines: requests waiting for the owner.
pub fn board_section(s: &mut String, store: &Store, t: f64) {
    let mut all = Requests::load(store);
    all.tidy(t);
    let open: Vec<&Request> = all.requests.iter().filter(|r| r.open()).collect();
    if open.is_empty() {
        return;
    }
    s.push_str("\nrequests for the owner:\n");
    for r in open {
        let words = r.words.as_deref().map_or(String::new(), |w| format!("; its words: \"{w}\""));
        let how = match r.state {
            State::Prompting => "being asked now".to_string(),
            _ => format!("`{c} approve {id}` / `{c} refuse {id}`", c = cmd(), id = r.id),
        };
        let _ = writeln!(s, "  {} {}: {}{words} ({how}, expires in {})", r.id, r.agent, r.facts, human(r.until - t));
    }
    if all.pending().next().is_some()
        && let Some(line) = dialog_line(store)
    {
        let _ = writeln!(s, "{line}");
    }
}

/// `requests`: every request of the last day.
pub fn list(store: &Store, t: f64) -> String {
    let mut all = Requests::load(store);
    all.tidy(t);
    let mut s = String::new();
    for r in &all.requests {
        let words = r.words.as_deref().map_or(String::new(), |w| format!(" \"{w}\""));
        let out = r.outcome.as_deref().map_or(String::new(), |o| format!(": {o}"));
        let _ = writeln!(s, "{} {:<8} {:?} {}{words}, {} ago{out}", r.id, r.agent, r.state, r.facts, human(t - r.at));
    }
    if s.is_empty() {
        s.push_str("no requests\n");
    }
    s
}
