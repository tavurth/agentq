//! A script's own build, done by the queue before the script runs (the
//! kind's `prebuild`, once for each of its `packages`, with cargo's JSON
//! messages), so a compile error is put to its file and the agent claiming
//! it, as in a cargo job. The script then finds everything built. When
//! every error is in files other agents claim, the job is not failed: it
//! goes back to the queue, blocked, and tries again when one of those files
//! changes, its claim changes or its claimer says `ready`. The claimer is
//! told at once; the wait is bounded (`limits.blocked_tell_s`, `blocked_max_s`).

use std::fs;

use crate::cargo::attribute::{self, Diag};
use crate::cargo::json as cargo_json;
use crate::claims::Claims;
use crate::config::Kind;
use crate::exec::{Exit, RunSpec};
use crate::job::{Blocked, BlockedOn, Job, Status};
use crate::limits;
use crate::names::cmd;
use crate::runner::Runner;
use crate::store::{append, now};

/// What the build before a script decided.
pub enum Prebuilt {
    /// Built: the script runs; notes for its result.
    Built(Vec<String>),
    /// Failed in the requester's own or unclaimed files (or with no error
    /// placed): the job ends with this exit and these notes.
    Failed(Exit, Vec<String>),
    /// Failed only in other agents' files: the job was queued again.
    Blocked,
}

/// The kind's build of each package, in order, as the script would make it.
pub fn run(r: &Runner, job: &Job, kind: &Kind) -> Prebuilt {
    let results = r.store.results(&job.ticket);
    let log = results.join("log");
    let graph = r.graph();
    let mut errors: Vec<Diag> = Vec::new();
    let mut failed: Option<Exit> = None;
    let mut lines = Vec::new();
    for p in &kind.packages {
        let mut args = kind.prebuild.clone();
        args.extend(["--message-format=json".into(), "-p".into(), p.clone()]);
        let json = results.join(format!("prebuild_{p}.json"));
        let spec = RunSpec {
            program: "cargo".into(),
            args,
            cwd: r.root.clone(),
            env: [kind.env(), crate::runner::env::job_env(r, job, kind)].concat(),
            timeout_s: kind.timeout_s(),
            log: log.clone(),
            stdout: Some(json.clone()),
            cancel_when: vec![r.cancel_file(&job.ticket)],
            stop_when: vec![r.stop_file(&job.ticket)],
        };
        append(&log, &format!("\n== {} {}: the script's build first: {}\n", job.ticket, job.agent, spec.line()));
        let exit = r.exec.run(&spec);
        let out = cargo_json::parse(&fs::read_to_string(&json).unwrap_or_default(), &r.root, &graph);
        append(&log, &format!("{}== exit: {exit}\n", out.diagnostics_section()));
        lines.push(format!("cargo {}", spec.args.join(" ")));
        if matches!(exit, Exit::Cancelled | Exit::Stopped(_) | Exit::Timeout(_)) {
            return Prebuilt::Failed(exit, Vec::new());
        }
        if !exit.passed() {
            for d in out.errors {
                if !errors.contains(&d) {
                    errors.push(d);
                }
            }
            failed.get_or_insert(exit);
        }
    }
    let Some(exit) = failed else {
        let note = format!("built before the script ran: {}", lines.join("; "));
        return Prebuilt::Built(vec![note]);
    };
    let claims = Claims::load(&r.store);
    let mut notes = described(&errors, &claims);
    let others: Vec<&Diag> = errors.iter().filter(|d| claims.owner(&d.file).is_some_and(|o| o != job.agent)).collect();
    if errors.is_empty() {
        notes.push("its build failed with no error cargo placed in a file: see the log".into());
    } else if others.len() == errors.len() {
        block(r, job, &others, &claims);
        return Prebuilt::Blocked;
    }
    notes.push("the script did not run".into());
    Prebuilt::Failed(exit, notes)
}

/// Each error put to its file and claimer, then who claims the files.
pub fn described(errors: &[Diag], claims: &Claims) -> Vec<String> {
    let mut lines: Vec<String> = errors.iter().map(|d| attribute::describe(d, claims)).collect();
    lines.dedup();
    let culprits = attribute::culprits(errors, claims);
    if !culprits.is_empty() {
        lines.push(format!("the errors are in files claimed by {}", culprits.join(", ")));
    }
    lines
}

/// The files and their claimers as they are now: when this changes, a
/// blocked job tries again.
pub fn stamp(r: &Runner, files: &[String], claims: &Claims) -> String {
    let mut parts: Vec<String> = files
        .iter()
        .map(|f| {
            let meta = fs::metadata(r.root.join(f));
            let (m, len) = meta.map_or((0.0, 0), |m| (crate::store::mtime(&m), m.len()));
            format!("{f}@{m}:{len}:{}", claims.owner(f).unwrap_or("-"))
        })
        .collect();
    parts.sort();
    parts.dedup();
    parts.join("|")
}

/// Back to the queue, blocked on these errors; their claimers told when
/// the files are new to the block.
fn block(r: &Runner, job: &Job, errors: &[&Diag], claims: &Claims) {
    let t = now();
    let on: Vec<BlockedOn> = errors
        .iter()
        .map(|d| BlockedOn {
            file: d.file.clone(),
            line: d.line,
            owner: claims.owner(&d.file).unwrap_or_default().to_string(),
            message: d.message.clone(),
        })
        .collect();
    let files: Vec<String> = on.iter().map(|o| o.file.clone()).collect();
    let before = job.blocked.as_ref();
    let fresh: Vec<&BlockedOn> =
        on.iter().filter(|o| before.is_none_or(|b| !b.on.iter().any(|x| x.file == o.file))).collect();
    for o in &fresh {
        let line = format!(
            "{}:{} (yours) breaks {} {}'s {}: {}; it waits for a change there or `{} ready --agent {}`",
            o.file,
            o.line,
            job.ticket,
            job.agent,
            job.line(),
            o.message,
            cmd(),
            o.owner
        );
        limits::tell(&r.store, &o.owner, &line);
    }
    let blocked = Blocked {
        since: before.map_or(t, |b| b.since),
        at: t,
        stamp: stamp(r, &files, claims),
        told: before.is_some_and(|b| b.told),
        on,
    };
    let waiting = blocked.waiting_line();
    let since = blocked.since;
    let note = format!("its build failed only in other agents' files: queued again, {waiting}");
    r.update(&job.ticket, |j| {
        j.requeue();
        if j.notes.last() != Some(&note) {
            j.notes.push(note.clone());
        }
        j.waiting = Some(waiting.clone());
        j.waiting_since = Some(since);
        j.blocked = Some(blocked.clone());
    });
}

/// Why a blocked job may try again now: a file or its claim changed, or a
/// claimer said `ready` since it was blocked.
pub fn freed(r: &Runner, b: &Blocked, claims: &Claims) -> Option<String> {
    let files: Vec<String> = b.on.iter().map(|o| o.file.clone()).collect();
    // A file still being saved is left to settle (`readiness.quiet_s`)
    // before the build is tried again on it.
    let quiet_s = r.rules.readiness.quiet_s as f64;
    let quiet = |f: &String| !fs::metadata(r.root.join(f)).is_ok_and(|m| now() - crate::store::mtime(&m) < quiet_s);
    if stamp(r, &files, claims) != b.stamp && files.iter().all(quiet) {
        return Some(format!("{} changed (the file or its claim): tried again", files.join(", ")));
    }
    let said = b.on.iter().find(|o| claims.said_ready.get(&o.owner).is_some_and(|at| *at > b.at))?;
    Some(format!("{} said ready: tried again", said.owner))
}

impl Runner {
    /// Blocked jobs waited too long: the owner and the claimers told once
    /// past `blocked_tell_s`, the job failed past `blocked_max_s`.
    pub fn watch_blocked(&self, now: f64) {
        for j in self.store.unfinished().iter().filter(|j| j.status == Status::Queued) {
            let Some(b) = &j.blocked else { continue };
            let lim = self.rules.limits_for(&j.kind);
            let waited = now - b.since;
            if lim.blocked_max_s > 0 && waited >= lim.blocked_max_s as f64 {
                self.give_up(j, b, waited);
            } else if lim.blocked_tell_s > 0 && waited >= lim.blocked_tell_s as f64 && !b.told {
                let line = format!(
                    "{} {} {} has waited {} on {}: their files still break its build",
                    j.ticket,
                    j.agent,
                    j.line(),
                    crate::estimate::human(waited),
                    b.whom()
                );
                let mut owners: Vec<&str> = b.on.iter().map(|o| o.owner.as_str()).collect();
                owners.sort();
                owners.dedup();
                for who in owners.into_iter().chain([lim.tell.as_str()]) {
                    limits::tell(&self.store, who, &line);
                }
                self.update(&j.ticket, |j| {
                    if let Some(b) = j.blocked.as_mut() {
                        b.told = true;
                    }
                    j.notes.push(line.clone());
                });
                eprintln!("{} run: {line}", cmd());
            }
        }
    }

    /// The wait's end: failed, its errors put to their files.
    fn give_up(&self, j: &Job, b: &Blocked, waited: f64) {
        let why = format!("waited {} on {} and they still break its build", crate::estimate::human(waited), b.whom());
        let mut notes: Vec<String> =
            b.on.iter()
                .map(|o| format!("failed to compile: {}:{} (claimed by {}): {}", o.file, o.line, o.owner, o.message))
                .collect();
        notes.push(why.clone());
        let line = format!("{} {} {}: {why}; failed", j.ticket, j.agent, j.line());
        limits::tell(&self.store, &j.agent, &line);
        limits::tell(&self.store, &self.rules.limits_for(&j.kind).tell, &line);
        let t = now();
        self.update(&j.ticket, |j| {
            if j.status == Status::Queued {
                j.notes.extend(notes);
                j.finish(&Exit::NotRun(why.clone()), t);
                j.log = Some(self.store.results(&j.ticket).join("log").to_string_lossy().into());
            }
        });
    }
}
