//! One `cargo build` of the binaries waiting jobs need, their fingerprints
//! recorded from what they were built from; each job then runs on its
//! build in its own lane.

use std::fs;

use crate::cargo::attribute;
use crate::cargo::json::{self as cargo_json, Output};
use crate::claims::Claims;
use crate::config::Binary;
use crate::exec::{Exit, RunSpec};
use crate::fingerprint;
use crate::graph::Graph;
use crate::job::Status;
use crate::runner::Runner;
use crate::store::append;
use crate::store::now;

pub fn run(r: &Runner, batch: &str, binaries: &[Binary], release: bool, tickets: &[String], notes: &[String]) {
    let graph = r.graph();
    let dir = r.store.batch_dir(batch);
    let build_log = dir.join("build.log");
    let json = dir.join("build.json");
    let pre = snapshots(r, &graph, binaries);
    let mut args: Vec<String> = vec!["build".into(), "--keep-going".into(), "--message-format=json".into()];
    if release {
        args.push("--release".into());
    }
    for b in binaries {
        args.extend(["-p".into(), b.package.clone(), "--bin".into(), b.bin.clone()]);
    }
    let jobs: Vec<_> = tickets.iter().filter_map(|t| r.store.job(t)).collect();
    let jobs_n = jobs.iter().filter_map(|j| r.rules.kinds.get(&j.kind).and_then(|k| k.jobs)).min();
    let timeout = jobs.iter().filter_map(|j| r.rules.kinds.get(&j.kind).map(|k| k.timeout_s())).max().unwrap_or(0);
    let spec = RunSpec {
        program: "cargo".into(),
        args,
        cwd: r.root.clone(),
        env: jobs_n.map(|n| ("CARGO_BUILD_JOBS".to_string(), n.to_string())).into_iter().collect(),
        timeout_s: timeout,
        log: build_log.clone(),
        stdout: Some(json.clone()),
        cancel_when: tickets.iter().map(|t| r.cancel_file(t)).collect(),
        stop_when: Vec::new(),
    };
    let who: Vec<String> = jobs.iter().map(|j| format!("{} {}", j.ticket, j.agent)).collect();
    crate::store::or_warn(
        fs::write(&build_log, format!("== batch {batch}: {} (for {})\n", spec.line(), who.join(", "))),
        "write the log",
        &build_log,
    );
    let exit = r.exec.run(&spec);
    let out = cargo_json::parse(&fs::read_to_string(&json).unwrap_or_default(), &r.root, &graph);
    append(&build_log, &format!("{}== build exit: {exit}\n", out.diagnostics_section()));
    let build_text = fs::read_to_string(&build_log).unwrap_or_default();
    let built_notes = record(r, &graph, &out, batch, binaries, &pre, "built for it");
    let claims = Claims::load(&r.store);
    for job in &jobs {
        let log = r.store.results(&job.ticket).join("log");
        crate::store::or_warn(
            fs::write(&log, format!("== {} {}: {}\n{build_text}", job.ticket, job.agent, job.line())),
            "write the log",
            &log,
        );
        let mut own: Vec<String> = notes.to_vec();
        if job.cancel || exit == Exit::Cancelled {
            r.finish(&job.ticket, &Exit::Cancelled, own);
            continue;
        }
        let Some(bin) = r.rules.kinds.get(&job.kind).and_then(|k| k.binary.clone()) else {
            continue;
        };
        if let Some((_, n)) = built_notes.iter().find(|(p, _)| *p == bin.path()) {
            own.extend(n.iter().cloned());
            r.update(&job.ticket, |j| {
                j.status = Status::Queued;
                j.rebuilt = true;
                j.built_in = Some(batch.to_string());
                j.notes.extend(own);
            });
            continue;
        }
        let errors = out.errors_in(&graph.closure(std::slice::from_ref(&bin.package), false));
        own.extend(errors.iter().map(|d| attribute::describe(d, &claims)));
        let culprits = attribute::culprits(&errors, &claims);
        if !culprits.is_empty() {
            own.push(format!("the errors are in files claimed by {}", culprits.join(", ")));
        }
        own.push(format!("{} did not build; the job did not run", bin.path()));
        let exit = if exit.passed() { Exit::NotRun("cargo built no binary".into()) } else { exit.clone() };
        r.finish(&job.ticket, &exit, own);
    }
}

/// Each binary's inputs as they are now, taken before a build.
pub fn snapshots(r: &Runner, graph: &Graph, binaries: &[Binary]) -> Vec<fingerprint::Snapshot> {
    binaries.iter().map(|b| fingerprint::snapshot(&r.store, &r.root, &fingerprint::inputs(&r.root, b, graph))).collect()
}

/// The binaries cargo made in a batch, recorded with what they were built
/// from (`pre` against now), and a note on each by its path.
pub fn record(
    r: &Runner,
    graph: &Graph,
    out: &Output,
    batch: &str,
    binaries: &[Binary],
    pre: &[fingerprint::Snapshot],
    how: &str,
) -> Vec<(String, Vec<String>)> {
    let mut notes = Vec::new();
    for (b, pre) in binaries.iter().zip(pre) {
        let made = out.artifacts.iter().any(|a| a.target == b.bin && a.kind == "bin" && a.executable.is_some());
        if !made {
            continue;
        }
        let post = fingerprint::snapshot(&r.store, &r.root, &fingerprint::inputs(&r.root, b, graph));
        let (rec, note) = fingerprint::after_build(pre, &post, graph, batch, now());
        let mut n = vec![format!("{} {how} in batch {batch}: fingerprint {}", b.path(), rec.fingerprint)];
        n.extend(note);
        if let Err(e) = fingerprint::save_record(&r.store, &b.path(), rec) {
            crate::store::warn_once(&format!(
                "run: batch {batch}: its build is not kept, so the next run builds again: {e}"
            ));
        }
        notes.push((b.path(), n));
    }
    notes
}
