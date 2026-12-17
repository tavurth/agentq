//! A ticket's own run: its binary (already built and fresh enough), its
//! script, or its kind's handler; `untimed_args` added unless timed; its
//! new files (PNGs by default) linked into its results.

use std::fs;
use std::path::{Path, PathBuf};

use crate::cargo::attribute;
use crate::claims::Claims;
use crate::config::{Kind, Mode};
use crate::exec::RunSpec;
use crate::fingerprint;
use crate::job::Job;
use crate::runner::prebuild::Prebuilt;
use crate::runner::{binary_state, Runner};
use crate::store::append;

/// The arguments a run gets: the queue's timed flag taken out, the
/// kind's `untimed_args` added unless timed or the request already carries
/// their first.
pub fn run_args(kind: &Kind, args: &[String]) -> (Vec<String>, bool) {
    let timed = kind.timed_flag.as_ref().is_some_and(|t| args.contains(t));
    let mut out: Vec<String> = args.iter().filter(|a| Some(*a) != kind.timed_flag.as_ref()).cloned().collect();
    let has = kind.untimed_args.first().is_some_and(|f| out.contains(f));
    if !timed && !has {
        out.extend(kind.untimed_args.iter().cloned());
    }
    (out, timed)
}

/// A script's command line: `{args}` replaced by the request's arguments
/// (appended when absent), `{root}`, `{ticket}`, `{results}` and `{binary}` filled in;
/// a program with a `/` is from the root.
pub fn script_line(kind: &Kind, args: &[String], root: &Path, ticket: &str, results: &Path) -> (String, Vec<String>) {
    let binary = kind.binary.as_ref().map(|b| b.path()).unwrap_or_default();
    let fill = |w: &str| {
        w.replace("{root}", &root.to_string_lossy())
            .replace("{ticket}", ticket)
            .replace("{results}", &results.to_string_lossy())
            .replace("{binary}", &binary)
    };
    let mut words: Vec<String> = Vec::new();
    let mut placed = false;
    for w in &kind.command {
        if w == "{args}" {
            words.extend(args.iter().cloned());
            placed = true;
            continue;
        }
        words.push(fill(w));
    }
    if !placed {
        words.extend(args.iter().cloned());
    }
    let program = words.remove(0);
    let program = if program.contains('/') && !program.starts_with('/') {
        root.join(&program).to_string_lossy().to_string()
    } else {
        program
    };
    (program, words)
}

pub fn run(r: &Runner, ticket: &str, notes: &[String]) {
    let Some(job) = r.store.job(ticket) else {
        return;
    };
    let Some(kind) = r.rules.kinds.get(&job.kind) else {
        return;
    };
    if kind.mode == Mode::Custom {
        match crate::extension::of(&r.exts, kind) {
            Some(ext) => return ext.run(r, &job, kind, notes),
            None => {
                r.finish(ticket, &crate::exec::Exit::NotRun(crate::extension::missing(kind)), notes.to_vec());
                return;
            }
        }
    }
    let changed = kind.binary.as_ref().and_then(|b| changed_since_built(r, &job, &b.path()));
    if changed.is_some_and(|why| send_back(r, ticket, &why)) {
        return;
    }
    let log = r.store.results(ticket).join("log");
    let mut own = notes.to_vec();
    if kind.prebuilds() {
        match crate::runner::prebuild::run(r, &job, kind) {
            Prebuilt::Built(n) => own.extend(n),
            Prebuilt::Blocked => return,
            Prebuilt::Failed(exit, n) => {
                own.extend(n);
                r.finish(ticket, &exit, own);
                return;
            }
        }
    }
    let (args, timed) = run_args(kind, &job.args);
    if timed {
        own.push(format!("timed: run without {}", kind.untimed_args.join(" ")));
    }
    let (program, args) = match (kind.mode, &kind.binary) {
        (Mode::Binary, Some(b)) => {
            let path = b.path();
            let fp = recorded_fingerprint(r, &path);
            own.push(ran_on(&path, &fp, job.rebuilt));
            r.store.update(ticket, |j| j.fingerprint = Some(fp));
            (r.root.join(path).to_string_lossy().to_string(), args)
        }
        _ => script_line(kind, &args, &r.root, ticket, &r.store.results(ticket)),
    };
    let spec = RunSpec {
        program,
        args,
        cwd: r.root.clone(),
        env: [kind.env(), crate::runner::env::job_env(r, &job, kind)].concat(),
        timeout_s: kind.timeout_s(),
        log: log.clone(),
        stdout: None,
        cancel_when: vec![r.cancel_file(ticket)],
        stop_when: vec![r.stop_file(ticket)],
    };
    append(&log, &format!("\n== {ticket} {}: {}\n", job.agent, spec.line()));
    let started = job.started.unwrap_or_else(crate::store::now);
    let exit = r.exec.run(&spec);
    append(&log, &format!("== exit: {exit}\n"));
    own.extend(crate::runner::env::notes_written(r, ticket));
    let pngs = collect_pngs(r, kind, &job.args, started, &r.store.results(ticket).join("png"));
    if !exit.passed() && r.rules.cargo.is_some() {
        let text = fs::read_to_string(&log).unwrap_or_default();
        let claims = Claims::load(&r.store);
        own.extend(attribute::from_log(&text, &r.root).iter().map(|d| attribute::describe(d, &claims)));
    }
    r.store.update(ticket, |j| j.pngs = pngs.iter().map(|p| p.to_string_lossy().into()).collect());
    r.finish(ticket, &exit, own);
}

/// The fingerprint the queue recorded for the binary at `path`, while it is
/// still that build.
pub fn recorded_fingerprint(r: &Runner, path: &str) -> String {
    let record = fingerprint::records(&r.store).remove(path);
    let (_, valid) = binary_state(&r.root.join(path), record.as_ref().map(|x| x.built_at));
    record.filter(|_| valid).map_or_else(|| "unrecorded (built outside the queue)".into(), |x| x.fingerprint)
}

/// The note on what binary a job ran on.
pub fn ran_on(path: &str, fingerprint: &str, rebuilt: bool) -> String {
    let how = if rebuilt { "built for it" } else { "no rebuild needed" };
    format!("ran on {path}, fingerprint {fingerprint}, {how}")
}

/// Why the binary built for a job is no longer that build: rebuilt since
/// (by the queue for others, or outside it), or built while its sources
/// moved. Checked as it is about to run, after any wait for its lane.
pub fn changed_since_built(r: &Runner, job: &Job, path: &str) -> Option<String> {
    if !job.rebuilt {
        return None;
    }
    let record = fingerprint::records(&r.store).remove(path);
    let (_, valid) = binary_state(&r.root.join(path), record.as_ref().map(|x| x.built_at));
    let built_in = job.built_in.as_deref().unwrap_or("its batch");
    match record {
        None => Some(format!("{path} has no build recorded")),
        Some(_) if !valid => Some(format!("{path} was rebuilt outside the queue after {built_in} built it")),
        Some(x) if job.built_in.as_ref().is_some_and(|b| *b != x.ticket) => {
            Some(format!("{path} was rebuilt in {} after {built_in} built it", x.ticket))
        }
        Some(x) if x.fingerprint.starts_with("uncertain-") => {
            Some(format!("files changed while {built_in} built {path}"))
        }
        _ => None,
    }
}

/// Back to the queue for the freshness check, once: false when it was sent
/// back before (it then runs on the binary as it is, and says so).
pub fn send_back(r: &Runner, ticket: &str, why: &str) -> bool {
    let mut sent = false;
    r.store.update(ticket, |j| {
        if j.rechecked {
            j.notes.push(format!("{why}; already sent back once, so it runs on it as it is"));
            return;
        }
        j.rechecked = true;
        j.rebuilt = false;
        j.built_in = None;
        j.requeue();
        j.notes.push(format!("{why}: sent back to the freshness check before running"));
        sent = true;
    });
    sent
}

/// Files of the kind's extensions written under its folders (and the
/// job's own output folder) since it started, hard-linked (copied where
/// they cannot be) into `dest` with their paths from the root.
fn collect_pngs(r: &Runner, kind: &Kind, args: &[String], since: f64, dest: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<String> = kind.artifact_dirs.clone();
    if let Some(flag) = &kind.out_flag
        && let Some(i) = args.iter().position(|a| a == flag)
    {
        dirs.extend(args.get(i + 1).cloned());
    }
    let mut found = Vec::new();
    for d in dirs {
        walk(&r.root.join(&d), since - 1.0, &kind.artifact_ext, &mut found);
    }
    link_pngs(r, found, dest)
}

/// PNGs hard-linked (copied where they cannot be) into `dest` with their
/// paths from the root.
pub fn link_pngs(r: &Runner, mut found: Vec<PathBuf>, dest: &Path) -> Vec<PathBuf> {
    found.sort();
    found.dedup();
    let mut out = Vec::new();
    for f in found {
        let rel = f.strip_prefix(&r.root).unwrap_or(&f).to_path_buf();
        let to = dest.join(&rel);
        if let Some(parent) = to.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::remove_file(&to);
        if fs::hard_link(&f, &to).is_err() && fs::copy(&f, &to).is_err() {
            continue;
        }
        out.push(to);
    }
    out
}

fn walk(dir: &Path, since: f64, exts: &[String], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, since, exts, out);
            continue;
        }
        let new = e.metadata().is_ok_and(|m| crate::store::mtime(&m) >= since);
        if new && p.extension().is_some_and(|x| exts.iter().any(|e| x == e.as_str())) {
            out.push(p);
        }
    }
}
