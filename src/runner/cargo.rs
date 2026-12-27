//! A cargo batch: one invocation for every request of the shape, then each
//! requester's own result. Tests are built with `--no-run` and each
//! requester's test binaries run apart with its own filter, so each gets
//! its own log section, pass or fail and exit code. A merged build that
//! fails somewhere a requester does not compile sends that requester round
//! again alone, never failed for another's crate.

use std::fs;

use crate::cargo::args as cargo_args;
use crate::cargo::attribute::{self, Diag};
use crate::cargo::json::{self as cargo_json, Output};
use crate::claims::Claims;
use crate::exec::{Exit, RunSpec};
use crate::job::{Job, Status};
use crate::runner::Runner;
use crate::store::append;

/// A cargo batch as the plan made it (`Action::Cargo`).
pub struct CargoBatch<'a> {
    pub id: &'a str,
    pub sub: &'a str,
    pub tickets: &'a [String],
    pub packages: &'a [String],
    pub shape: &'a [String],
    /// Built with cargo's JSON messages (and `--no-run` for tests), else as typed.
    pub exact: bool,
    pub notes: &'a [String],
}

/// A requester whose build is good, waiting to run its tests: its ticket,
/// its request and its notes so far.
type TestRun = (String, cargo_args::CargoRequest, Vec<String>);

pub fn run(r: &Runner, b: &CargoBatch) {
    let jobs: Vec<Job> = b.tickets.iter().filter_map(|t| r.store.job(t)).collect();
    let Some(first) = jobs.first() else { return };
    let kind = &r.rules.kinds[&first.kind];
    let dir = r.store.batch_dir(b.id);
    let build_log = dir.join("build.log");
    let json = dir.join("build.json");
    let spec = RunSpec {
        program: "cargo".into(),
        args: invocation(b, first),
        cwd: r.root.clone(),
        env: kind.env(),
        timeout_s: kind.timeout_s(),
        log: build_log.clone(),
        stdout: b.exact.then(|| json.clone()),
        cancel_when: b.tickets.iter().map(|t| r.cancel_file(t)).collect(),
        stop_when: b.tickets.iter().map(|t| r.stop_file(t)).collect(),
    };
    let who: Vec<String> = jobs.iter().map(|j| format!("{} {}", j.ticket, j.agent)).collect();
    crate::store::or_warn(
        fs::write(&build_log, format!("== batch {}: {} (for {})\n", b.id, spec.line(), who.join(", "))),
        "write the log",
        &build_log,
    );
    let known = if b.exact && b.sub == "build" { known_binaries(r, b.packages, b.shape) } else { Vec::new() };
    let pre = crate::runner::build::snapshots(r, &r.graph(), &known);
    let exit = r.exec.run(&spec);
    let graph = r.graph();
    let out = match b.exact {
        true => cargo_json::parse(&fs::read_to_string(&json).unwrap_or_default(), &r.root, &graph),
        false => Output::default(),
    };
    let recorded = crate::runner::build::record(r, &graph, &out, b.id, &known, &pre, "recorded");
    let mut build_text = fs::read_to_string(&build_log).unwrap_or_default();
    if b.exact {
        build_text.push_str(&out.diagnostics_section());
        crate::store::or_warn(fs::write(&build_log, &build_text), "write the log", &build_log);
    }
    build_text.push_str(&format!("== build exit: {exit}\n"));
    let shared = Shared { b, exit: &exit, out: &out, graph: &graph, build_text: &build_text, who: &who };
    let claims = Claims::load(&r.store);
    let mut to_test = Vec::new();
    for job in &jobs {
        let notes = settle(r, &shared, job, &claims);
        let Some(mut own) = notes else { continue };
        let req = cargo_args::parse(&job.args);
        if b.sub == "test" {
            to_test.push((job.ticket.clone(), req, own));
            continue;
        }
        let built_here = |p: &String| known.iter().any(|k| k.path() == *p && req.packages.contains(&k.package));
        for (_, n) in recorded.iter().filter(|(p, _)| built_here(p)) {
            own.extend(n.iter().cloned());
        }
        r.finish(&job.ticket, &Exit::Code(0), own);
    }
    run_test_slots(r, &out, to_test);
}

/// The shared build as each requester's outcome reads it.
struct Shared<'a> {
    b: &'a CargoBatch<'a>,
    exit: &'a Exit,
    out: &'a Output,
    graph: &'a crate::graph::Graph,
    build_text: &'a str,
    who: &'a [String],
}

/// The cargo command line for the batch: the merged shape with every
/// package, or the first request as typed.
fn invocation(b: &CargoBatch, first: &Job) -> Vec<String> {
    let mut args = vec![b.sub.to_string()];
    if !b.exact {
        args.extend(first.args.iter().cloned());
        return args;
    }
    args.push(if b.sub == "test" { "--no-run" } else { "--keep-going" }.into());
    args.push("--message-format=json".into());
    for p in b.packages {
        args.extend(["-p".into(), p.clone()]);
    }
    args.extend(b.shape.iter().cloned());
    args
}

/// One requester after the shared build: its log written, and either
/// finished here (cancelled, failed in its crates, sent round again alone)
/// or its notes so far, when its build is good.
fn settle(r: &Runner, sh: &Shared, job: &Job, claims: &Claims) -> Option<Vec<String>> {
    let (b, exit) = (sh.b, sh.exit);
    let mine = format!("{} ", job.ticket);
    let others: Vec<&str> = sh.who.iter().filter(|w| !w.starts_with(&mine)).map(String::as_str).collect();
    let merged = (!others.is_empty()).then(|| format!("merged with {} in batch {}", others.join(", "), b.id));
    let mut own: Vec<String> = b.notes.iter().cloned().chain(merged).collect();
    let log = r.store.results(&job.ticket).join("log");
    crate::store::or_warn(
        fs::write(&log, format!("== {} {}: {}\n{}", job.ticket, job.agent, job.line(), sh.build_text)),
        "write the log",
        &log,
    );
    if job.cancel || *exit == Exit::Cancelled {
        r.finish(&job.ticket, &Exit::Cancelled, own);
        return None;
    }
    if matches!(exit, Exit::Stopped(_)) {
        r.finish(&job.ticket, exit, own);
        return None;
    }
    if !b.exact {
        let diags = attribute::from_log(sh.build_text, &r.root);
        own.extend(diags.iter().map(|d| attribute::describe(d, claims)));
        r.finish(&job.ticket, exit, own);
        return None;
    }
    let req = cargo_args::parse(&job.args);
    let errors = sh.out.errors_in(&sh.graph.closure(&req.packages, b.sub == "test"));
    if !errors.is_empty() {
        own.extend(described(&errors, claims));
        r.finish(&job.ticket, exit, own);
        return None;
    }
    let built = exit.passed() || (b.sub != "test" && sh.out.built_all(&req.packages));
    if !built && !job.solo && b.tickets.len() > 1 {
        r.update(&job.ticket, |j| {
            j.status = Status::Queued;
            j.solo = true;
            j.notes.push(format!("batch {}'s build failed outside your crates: queued again to build alone", b.id));
        });
        return None;
    }
    if !built {
        own.push("the build failed with no error cargo placed in your crates: see the log".into());
        r.finish(&job.ticket, exit, own);
        return None;
    }
    Some(own)
}

/// Each tested requester's binaries, a few requesters at a time.
fn run_test_slots(r: &Runner, out: &Output, to_test: Vec<TestRun>) {
    let slots = crate::runner::slots::allowed(&r.rules, &r.store.unfinished()).min(to_test.len().max(1));
    let beside = (slots > 1).then(|| format!("test binaries run beside other requesters', {slots} at a time"));
    crate::runner::slots::in_slots(to_test, slots, |(ticket, req, mut own)| {
        own.extend(beside.clone());
        let exit = run_tests(r, &ticket, &req, out, &mut own);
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
        .binaries()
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
    r.update(ticket, |j| j.status = Status::Running);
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
            stop_when: vec![r.stop_file(ticket)],
        };
        let e = r.exec.run(&spec);
        append(&log, &format!("== exit: {e}\n"));
        ran += 1;
        note(&e, &mut worst);
        if matches!(e, Exit::Cancelled | Exit::Stopped(_)) {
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
            stop_when: vec![r.stop_file(ticket)],
        };
        let e = r.exec.run(&spec);
        append(&log, &format!("== exit: {e}\n"));
        ran += 1;
        note(&e, &mut worst);
        if matches!(e, Exit::Cancelled | Exit::Stopped(_)) {
            return e;
        }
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
