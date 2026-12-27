//! Ordering, supersession and safe sharing for queued requests.
use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Workflow {
    pub group: Option<String>,
    pub after: Vec<String>,
    pub after_success: Vec<String>,
    pub replace: Option<String>,
    pub shared: Option<String>,
}
use crate::exec::Exit;
use crate::job::{Job, Status};
use crate::store::{warn_once, Store};
impl Workflow {
    pub fn parse(args: &mut Vec<String>) -> Result<Self, String> {
        let mut w = Self::default();
        while args.first().is_some_and(|s| s.starts_with("--")) {
            let f = args.remove(0);
            let v = args
                .first()
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .ok_or_else(|| format!("{f} needs a value"))?
                .clone();
            args.remove(0);
            match f.as_str() {
                "--after" | "--after-success" => {
                    let ids = if f == "--after" { &mut w.after } else { &mut w.after_success };
                    for t in v.split(',') {
                        if !valid_ticket(t) {
                            return Err(format!("invalid dependency {t:?}"));
                        }
                        if !ids.iter().any(|id| id == t) {
                            ids.push(t.into());
                        }
                    }
                }
                "--group" | "--replace-pending" => {
                    if v.len() > 128 || v.chars().any(char::is_control) {
                        return Err(format!("invalid {f} name"));
                    }
                    let dest = if f == "--group" { &mut w.group } else { &mut w.replace };
                    if dest.replace(v).is_some() {
                        return Err(format!("repeated {f}"));
                    }
                }
                _ => return Err(format!("unknown submit option {f}")),
            }
        }
        Ok(w)
    }
    pub fn parents(&self) -> impl Iterator<Item = &String> {
        self.after.iter().chain(&self.after_success)
    }
}
pub fn valid_ticket(t: &str) -> bool {
    t.strip_prefix('t').and_then(|n| n.parse::<u64>().ok()).is_some_and(|n| n > 0 && t == format!("t{n}"))
}

/// Dependencies may only point to earlier, already committed tickets.
/// This makes cycles impossible even between concurrent submissions.
pub fn enqueue(store: &Store, job: &mut Job, share: bool) -> Result<(), String> {
    let w = &job.workflow;
    for t in w.parents() {
        let parent = store.job(t).ok_or_else(|| format!("unknown dependency {t}"))?;
        if parent.number() >= job.number() {
            return Err(format!("dependency {t} must precede {}", job.ticket));
        }
    }
    let mut replaced = Vec::new();
    if share || w.replace.is_some() {
        for p in store.pending().iter().filter(|p| p.status == Status::Queued && !p.cancel && p.kind == job.kind) {
            if w.replace.is_some() && p.workflow.replace == w.replace && p.agent == job.agent {
                if w.parents().any(|t| t == &p.ticket) {
                    return Err(format!("cannot replace dependency {}", p.ticket));
                }
                replaced.push(p.clone());
            } else if share
                && w.replace.is_none()
                && p.workflow.replace.is_none()
                && p.workflow.shared.is_none()
                && !p.rebuilt
                && !p.solo
                && p.attempts == 0
                && p.blocked.is_none()
                && p.args == job.args
                && p.needs == job.needs
                && p.expect_s == job.expect_s
                && p.workflow.after == w.after
                && p.workflow.after_success == w.after_success
            {
                job.workflow.shared = Some(p.ticket.clone());
                break;
            }
        }
    }
    if replaced.is_empty() {
        return store.write_job(job);
    }
    for old in &mut replaced {
        old.finish(&Exit::Cancelled, job.submitted);
        old.notes.push(format!("superseded by {}", job.ticket));
    }
    // One transaction in redb. File mode publishes the replacement first.
    replaced.insert(0, job.clone());
    store
        .write_jobs(&replaced)
        .map_err(|e| format!("replace pending work with {}: {e}. Check the group or board before retrying", job.ticket))
}

#[derive(Debug, PartialEq)]
pub enum State {
    Ready,
    Wait(String),
    Skip(String),
    Shared(Box<Job>),
}

/// Resolve the edges without changing the queue.
pub fn evaluate(job: &Job, mut lookup: impl FnMut(&str) -> Option<Job>) -> State {
    let mut waiting = Vec::new();
    for t in job.workflow.parents() {
        match lookup(t) {
            Some(p) if !p.status.done() => waiting.push(t.as_str()),
            Some(p) if p.status != Status::Passed && job.workflow.after_success.contains(t) => {
                return State::Skip(format!("required {t} {}", p.status.word()))
            }
            None => return State::Wait(format!("dependency {t} unavailable")),
            _ => {}
        }
    }
    if !waiting.is_empty() {
        return State::Wait(format!("waiting for {}", waiting.join(", ")));
    }
    if let Some(t) = &job.workflow.shared {
        match lookup(t) {
            Some(p) if !p.status.done() => return State::Wait(format!("sharing {t}")),
            Some(p) if p.status != Status::Cancelled => return State::Shared(Box::new(p)),
            None => return State::Wait(format!("shared ticket {t} unavailable")),
            _ => {}
        }
    }
    State::Ready
}

fn reconcile(store: &Store, j: &mut Job, now: f64) -> Result<bool, String> {
    match evaluate(j, |t| store.job(t)) {
        State::Ready => {
            if let Some(t) = j.workflow.shared.take() {
                j.notes.push(format!("{t} cancelled, scheduling independently"));
                store.write_job(j)?;
            }
            return Ok(true);
        }
        State::Wait(why) => {
            if j.waiting.as_ref() == Some(&why) {
                return Ok(false);
            }
            j.waiting = Some(why);
            j.waiting_since = Some(now);
        }
        State::Skip(why) => {
            j.finish(&Exit::Cancelled, now);
            j.notes.push(why);
        }
        State::Shared(p) => {
            j.status = p.status;
            j.code = p.code;
            j.exit = p.exit;
            j.finished = Some(now);
            j.waiting = None;
            j.waiting_since = None;
            j.fingerprint = p.fingerprint;
            j.pngs = p.pngs;
            j.notes.push(format!("shared result from {}", p.ticket));
            let src = store.results(&p.ticket).join("log");
            if src.is_file() {
                let dst = store.results(&j.ticket).join("log");
                if dst.exists() || std::fs::hard_link(&src, &dst).is_ok() || std::fs::copy(&src, &dst).is_ok() {
                    j.log = Some(dst.display().to_string());
                } else {
                    j.notes.push(format!("read the original log with log {}", p.ticket));
                }
            }
        }
    }
    store.write_job(j)?;
    Ok(false)
}

/// Called under the same lock as start selection.
pub fn settle(store: &Store, jobs: &mut Vec<Job>, now: f64) -> Option<()> {
    let mut ok = Some(());
    jobs.retain_mut(|j| match reconcile(store, j, now) {
        Ok(ready) => ready,
        Err(e) => {
            warn_once(&e);
            ok = None;
            false
        }
    });
    ok
}

pub fn cancel_many(store: &Store, group: Option<&str>, ticket: Option<&str>, cascade: bool) -> Result<String, String> {
    use std::collections::BTreeSet;
    let _guard = store.lock()?;
    let pending = store.pending();
    let mut selected = BTreeSet::new();
    if let Some(t) = ticket {
        if !valid_ticket(t) || store.job(t).is_none() {
            return Err(format!("no ticket {t}"));
        }
        selected.insert(t.to_string());
    }
    // Ticket order puts every parent before its children.
    for j in pending.iter() {
        if (group.is_some() && j.workflow.group.as_deref() == group)
            || (cascade && j.workflow.parents().any(|t| selected.contains(t)))
        {
            selected.insert(j.ticket.clone());
        }
    }
    let mut affected: Vec<_> = pending.iter().filter(|j| selected.contains(&j.ticket)).cloned().collect();
    let now = crate::store::now();
    for j in &mut affected {
        if j.status.active() {
            j.cancel = true;
        } else {
            j.finish(&Exit::Cancelled, now);
        }
    }
    let mut errors = Vec::new();
    if let Err(e) = store.write_jobs(&affected) {
        errors.push(e);
    }
    for j in affected.iter().filter(|j| j.status.active()) {
        if let Err(e) = std::fs::write(store.results(&j.ticket).join("cancel"), "") {
            errors.push(format!("{}: {e}", j.ticket));
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let names = affected.iter().map(|j| j.ticket.as_str()).collect::<Vec<_>>().join(", ");
    Ok(format!("cancel requested for {} tickets: {}", affected.len(), names))
}

/// Only skip the expensive readiness checks while the previously recorded
/// wait still applies. The planner repeats the decision under its lock.
pub(crate) fn unchanged_wait(job: &Job, store: &Store) -> bool {
    let Some(why) = job.waiting.as_ref() else { return false };
    if job.workflow.shared.is_none() && job.workflow.parents().next().is_none() {
        return false;
    }
    matches!(evaluate(job,|t|store.job(t)), State::Wait(w) if &w==why)
}
