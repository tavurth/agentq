//! A cargo batch: one invocation for every request of the shape, then each
//! requester's own result. Tests are built with `--no-run` and each
//! requester's test binaries run apart with its own filter, so each gets
//! its own log section, pass or fail and exit code. A merged build that
//! fails somewhere a requester does not compile sends that requester round
//! again alone, never failed for another's crate.

use std::fs;

use crate::attribute::{self, Diag};
use crate::cargo_args;
use crate::cargo_json::{self, Output};
use crate::claims::Claims;
use crate::exec::{Exit, RunSpec};
use crate::job::Status;
use crate::runner::Runner;
use crate::store::now;

#[allow(clippy::too_many_arguments)]
pub fn run(
    r: &Runner,
    batch: &str,
    sub: &str,
    tickets: &[String],
    packages: &[String],
    shape: &[String],
    exact: bool,
    notes: &[String],
) {
    let dir = r.store.batch_dir(batch);
    let build_log = dir.join("build.log");
    let json = dir.join("build.json");
    let jobs: Vec<_> = tickets.iter().filter_map(|t| r.store.job(t)).collect();
    let Some(first) = jobs.first() else { return };
    let kind = &r.rules.kinds[&first.kind];
    let mut args = vec![sub.to_string()];
    if exact {
        if sub == "test" {
            args.push("--no-run".into());
        } else {
            args.push("--keep-going".into());
        }
        args.push("--message-format=json".into());
        for p in packages {
            args.extend(["-p".into(), p.clone()]);
        }
        args.extend(shape.iter().cloned());
    } else {
        args.extend(first.args.iter().cloned());
    }
    let spec = RunSpec {
        program: "cargo".into(),
        args,
        cwd: r.root.clone(),
        env: kind.env(),
        timeout_s: kind.timeout_s(),
        log: build_log.clone(),
        stdout: exact.then(|| json.clone()),
        cancel_when: tickets.iter().map(|t| r.cancel_file(t)).collect(),
    };
    let who: Vec<String> = jobs.iter().map(|j| format!("{} {}", j.ticket, j.agent)).collect();
    let _ = fs::write(&build_log, format!("== batch {batch}: {} (for {})\n", spec.line(), who.join(", ")));
    let known = if exact && sub == "build" { known_binaries(r, packages, shape) } else { Vec::new() };
    let pre = crate::run_build::snapshots(r, &r.graph(), &known);
    let exit = r.exec.run(&spec);
    let graph = r.graph();
    let out = match exact {
        true => cargo_json::parse(&fs::read_to_string(&json).unwrap_or_default(), &r.root, &graph),
        false => Output::default(),
    };
    let recorded = crate::run_build::record(r, &graph, &out, batch, &known, &pre, "recorded");
    let mut build_text = fs::read_to_string(&build_log).unwrap_or_default();
    if exact {
        build_text.push_str(&out.diagnostics_section());
        let _ = fs::write(&build_log, &build_text);
    }
    build_text.push_str(&format!("== build exit: {exit}\n"));
    let claims = Claims::load(&r.store);
    let mut to_test: Vec<(String, cargo_args::CargoRequest, Vec<String>)> = Vec::new();
    for job in &jobs {
        let others: Vec<&String> = who.iter().filter(|w| !w.starts_with(&format!("{} ", job.ticket))).collect();
        let merged_note = (!others.is_empty()).then(|| {
            format!("merged with {} in batch {batch}", others.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))
        });
        let mut own: Vec<String> = notes.iter().cloned().chain(merged_note).collect();
        let log = r.store.results(&job.ticket).join("log");
        let _ = fs::write(&log, format!("== {} {}: {}\n{build_text}", job.ticket, job.agent, job.line()));
        if job.cancel || exit == Exit::Cancelled {
            r.finish(&job.ticket, &Exit::Cancelled, own);
            continue;
        }
        if !exact {
            let diags = attribute::from_log(&build_text, &r.root);
            own.extend(diags.iter().map(|d| attribute::describe(d, &claims)));
            r.finish(&job.ticket, &exit, own);
            continue;
        }
        let req = cargo_args::parse(&job.args);
        let crates = graph.closure(&req.packages, sub == "test");
        let errors = out.errors_in(&crates);
        if !errors.is_empty() {
            own.extend(described(&errors, &claims));
            r.finish(&job.ticket, &exit, own);
            continue;
        }
        let built = exit.passed() || (sub != "test" && out.built_all(&req.packages));
        if !built && !job.solo && tickets.len() > 1 {
            r.store.update(&job.ticket, |j| {
                j.status = Status::Queued;
                j.solo = true;
                j.notes.push(format!("batch {batch}'s build failed outside your crates: queued again to build alone"));
            });
            continue;
        }
        if !built {
            own.push("the build failed with no error cargo placed in your crates: see the log".into());
            r.finish(&job.ticket, &exit, own);
            continue;
        }
        if sub == "test" {
            to_test.push((job.ticket.clone(), req, own));
            continue;
        }
        for (_, n) in
            recorded.iter().filter(|(p, _)| known.iter().any(|b| b.path() == *p && req.packages.contains(&b.package)))
        {
            own.extend(n.iter().cloned());
        }
        r.finish(&job.ticket, &Exit::Code(0), own);
    }
    let slots = crate::slots::allowed(&r.rules, &r.store.jobs()).min(to_test.len().max(1));
    let beside = (slots > 1).then(|| format!("test binaries run beside other requesters', {slots} at a time"));
    crate::slots::in_slots(to_test, slots, |(ticket, req, mut own)| {
        own.extend(beside.clone());
        let exit = run_tests(r, &ticket, &req, &out, &mut own);
        r.finish(&ticket, &exit, own);
    });
}

/// The binaries the queue's kinds run that a `build` of these packages and
/// this shape makes: recorded like the queue's own builds of them, so a run
/// after it finds them fresh.
fn known_binaries(r: &Runner, packages: &[String], shape: &[String]) -> Vec<crate::config::Binary> {
    let release = shape.iter().any(|s| s == "--release");
    let named: Vec<&String> = shape.windows(2).filter(|w| w[0] == "--bin").map(|w| &w[1]).collect();
    let mut out: Vec<crate::config::Binary> = r
        .rules
        .kinds
        .values()
        .flat_map(|k| k.binary.iter().chain(k.also_binaries.iter()))
        .filter(|b| b.release == release && packages.contains(&b.package))
        .filter(|b| named.is_empty() || named.contains(&&b.bin))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

fn described(errors: &[Diag], claims: &Claims) -> Vec<String> {
    let mut lines: Vec<String> = errors.iter().map(|d| attribute::describe(d, claims)).collect();
    lines.dedup();
    let culprits = attribute::culprits(errors, claims);
    if !culprits.is_empty() {
        lines.push(format!("the errors are in files claimed by {}", culprits.join(", ")));
    }
    lines
}

/// Each of the requester's test binaries, then its doctests where cargo
/// would run them; the first failure is the exit, and every one runs.
fn run_tests(r: &Runner, ticket: &str, req: &cargo_args::CargoRequest, out: &Output, notes: &mut Vec<String>) -> Exit {
    r.store.update(ticket, |j| j.status = Status::Running);
    let graph = r.graph();
    let log = r.store.results(ticket).join("log");
    let kind_timeout = r.store.job(ticket).and_then(|j| r.rules.kinds.get(&j.kind).map(|k| k.timeout_s())).unwrap_or(0);
    let mut worst = Exit::Code(0);
    let mut ran = 0;
    let note = |e: &Exit, worst: &mut Exit| {
        if worst.passed() && !e.passed() {
            *worst = e.clone();
        }
    };
    for a in out.test_binaries(&req.packages) {
        let Some(pkg) = graph.packages.get(&a.package) else {
            continue;
        };
        let exe = a.executable.clone().unwrap_or_default();
        append(
            &log,
            &format!("\n== {ticket}: running {} {} ({}): {exe} {}\n", a.package, a.target, a.kind, req.after.join(" ")),
        );
        let spec = RunSpec {
            program: exe,
            args: req.after.clone(),
            cwd: r.root.join(&pkg.dir),
            env: test_env(r, &a.package, &pkg.dir, &pkg.version),
            timeout_s: kind_timeout,
            log: log.clone(),
            stdout: None,
            cancel_when: vec![r.cancel_file(ticket)],
        };
        let e = r.exec.run(&spec);
        append(&log, &format!("== exit: {e}\n"));
        ran += 1;
        note(&e, &mut worst);
        if e == Exit::Cancelled {
            return e;
        }
    }
    for p in req.packages.iter().filter(|p| graph.packages.get(*p).is_some_and(|x| x.doctest) && req.all_targets()) {
        let mut args = vec!["test".into(), "--doc".into(), "-p".into(), p.clone()];
        if !req.after.is_empty() {
            args.push("--".into());
            args.extend(req.after.iter().cloned());
        }
        append(&log, &format!("\n== {ticket}: doctests of {p}: cargo {}\n", args.join(" ")));
        let spec = RunSpec {
            program: "cargo".into(),
            args,
            cwd: r.root.clone(),
            env: vec![],
            timeout_s: kind_timeout,
            log: log.clone(),
            stdout: None,
            cancel_when: vec![r.cancel_file(ticket)],
        };
        let e = r.exec.run(&spec);
        append(&log, &format!("== exit: {e}\n"));
        ran += 1;
        note(&e, &mut worst);
    }
    if ran == 0 {
        notes.push(format!("no test binaries were built for {}", req.packages.join(", ")));
    }
    notes.push(format!("{ran} test binaries run, every one even after a failure (cargo would stop at the first)"));
    append(&log, &format!("\n== {ticket}: exit {worst}\n"));
    worst
}

/// What cargo sets for a test binary it runs.
fn test_env(r: &Runner, name: &str, dir: &str, version: &str) -> Vec<(String, String)> {
    vec![
        ("CARGO_MANIFEST_DIR".into(), r.root.join(dir).to_string_lossy().into()),
        ("CARGO_PKG_NAME".into(), name.into()),
        ("CARGO_CRATE_NAME".into(), name.replace('-', "_")),
        ("CARGO_PKG_VERSION".into(), version.into()),
        ("CARGO".into(), "cargo".into()),
    ]
}

pub fn append(path: &std::path::Path, text: &str) {
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Seconds since a time, for notes.
pub fn since(t: f64) -> u64 {
    (now() - t).max(0.0) as u64
}
