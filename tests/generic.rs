//! A project with no cargo: script kinds from templates, lanes of several
//! slots, claims holding scripts that read the whole tree, a custom kind
//! run by a project's handler, and the config's checks.

mod common;

use std::sync::{Arc, Mutex};

use agentq::config::{Kind, Rules};
use agentq::exec::Exit;
use agentq::extension::Extension;
use agentq::graph::Graph;
use agentq::job::{Job, Status};
use agentq::runner::Runner;
use agentq::store::{now, Store};
use common::*;

const CONFIG: &str = r#"
[project]
state_dir = ".agentq"

[lanes.main]
slots = 2

[lanes.slow]

[kinds.lint]
mode = "script"
command = ["scripts/lint.sh", "--fast", "{args}", "{ticket}"]
estimate_s = 10

[kinds.e2e]
mode = "script"
command = ["npm", "run", "e2e"]
lane = "slow"
reads = ["web"]
estimate_s = 100

[kinds.ask]
mode = "custom"
handler = "echo"
"#;

fn rules() -> Rules {
    Rules::parse(CONFIG, "test").unwrap()
}

/// A handler that ends its job with the arguments as its note.
struct Echo(Arc<Mutex<Vec<String>>>);

impl Extension for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn run(&self, r: &Runner, job: &Job, _kind: &Kind, notes: &[String]) {
        self.0.lock().unwrap().push(job.args.join(" "));
        let mut own = notes.to_vec();
        own.push(format!("echo: {}", job.args.join(" ")));
        r.finish(&job.ticket, &Exit::Code(0), own);
    }

    fn held(&self, _job: &Job, _kind: &Kind) -> Option<String> {
        Some("the echo waits for the owner".into())
    }
}

fn plain_runner(s: &Scratch) -> (Runner, Arc<Mutex<Vec<agentq::exec::RunSpec>>>) {
    let store = Store::open(&s.root.join(".agentq")).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let exec = FakeExec { calls: calls.clone(), behaviour: Box::new(|_| Exit::Code(0)) };
    let mut r = Runner::new(store, rules(), &s.root, Box::new(exec), Box::new(|| Ok(Graph::default())));
    r.changed = Box::new(Vec::new);
    (r, calls)
}

#[test]
fn the_config_fills_lanes_and_defaults_and_refuses_what_cannot_run() {
    let r = rules();
    assert_eq!(r.lane_names(), ["main", "slow"]);
    assert_eq!(r.lanes["main"].slots, 2);
    assert_eq!((r.kinds["lint"].lane(), r.kinds["lint"].timeout_s(), r.kinds["lint"].priority()), ("main", 3600, 0));
    assert_eq!(r.project.state_dir, ".agentq");
    assert_eq!(r.owner.gated, ["priority"]);
    let bad = |extra: &str, want: &str| {
        let e = Rules::parse(&format!("{CONFIG}\n{extra}"), "t").unwrap_err();
        assert!(e.contains(want), "{e}");
    };
    bad("[kinds.t]\nmode = \"cargo\"\ncargo = \"test\"", "want a [cargo] section");
    bad("[kinds.t]\nmode = \"script\"\ncommand = [\"x\"]\nlane = \"nowhere\"", "no lane \"nowhere\"");
    bad("[kinds.t]\nmode = \"custom\"", "wants a handler");
    bad("[kinds.t]\nmode = \"script\"\ncommand = [\"x\"]\nunknown = 1", "unknown field");
    let e =
        Rules::parse(&CONFIG.replace("[lanes.slow]", "[lanes.slow]\n[owner]\napprover = \"retina\""), "t").unwrap_err();
    assert!(e.contains("no approver \"retina\""), "{e}");
}

#[test]
fn a_script_runs_its_template_with_the_requests_arguments() {
    let s = scratch("gen_template");
    let (r, calls) = plain_runner(&s);
    let t = submit(&r, "A", &["lint", "src/a.js", "src/b.js"], None);
    drain(&r);
    let c = calls.lock().unwrap();
    assert_eq!(c[0].program, s.root.join("scripts/lint.sh").to_string_lossy());
    assert_eq!(c[0].args, ["--fast", "src/a.js", "src/b.js", t.as_str()]);
    let t2 = submit(&r, "A", &["e2e", "--grep", "login"], None);
    drop(c);
    drain(&r);
    let c = calls.lock().unwrap();
    assert_eq!(
        (c[1].program.as_str(), c[1].args.clone()),
        ("npm", vec!["run".to_string(), "e2e".into(), "--grep".into(), "login".into()])
    );
    assert_eq!(job(&r, &t2).status, Status::Passed);
}

#[test]
fn without_cargo_an_unready_claim_holds_scripts_that_read_it() {
    let s = scratch("gen_claims");
    let (r, _) = plain_runner(&s);
    let mut c = agentq::claims::Claims::default();
    c.claim("B", &["web/login.js".into()], now());
    c.set_ready("B", &[], false);
    c.save(&r.store).unwrap();
    let lint = submit(&r, "A", &["lint"], None);
    let e2e = submit(&r, "A", &["e2e"], None);
    let mine = submit(&r, "B", &["lint"], None);
    drain(&r);
    assert_eq!(job(&r, &mine).status, Status::Passed, "an agent is never held by its own files");
    for t in [&lint, &e2e] {
        let j = job(&r, t);
        assert_eq!(j.status, Status::Queued);
        assert!(j.waiting.as_deref().unwrap_or_default().contains("B (web/login.js unready)"), "{:?}", j.waiting);
    }
    c.set_ready("B", &[], true);
    c.save(&r.store).unwrap();
    drain(&r);
    assert_eq!(job(&r, &e2e).status, Status::Passed);
}

#[test]
fn a_custom_kind_runs_through_its_handler_and_waits_under_a_hold() {
    let s = scratch("gen_custom");
    let (mut r, calls) = plain_runner(&s);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let t0 = submit(&r, "A", &["ask", "before"], None);
    drain(&r);
    assert!(
        job(&r, &t0).exit.as_deref().unwrap_or_default().contains("no handler \"echo\""),
        "{:?}",
        job(&r, &t0).exit
    );
    r.exts = vec![Box::new(Echo(seen.clone()))];
    r.rules.hold.lanes = vec!["slow".into()];
    let t = submit(&r, "A", &["ask", "hello", "world"], None);
    r.store.set_hold(Some(&agentq::store::Hold { reason: "quiet".into(), by: "owner".into(), since: now() })).unwrap();
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.waiting.as_deref(), Some("held: quiet (the echo waits for the owner)"));
    r.store.set_hold(None).unwrap();
    drain(&r);
    assert_eq!(*seen.lock().unwrap(), ["hello world"]);
    assert!(job(&r, &t).notes.iter().any(|n| n == "echo: hello world"));
    assert!(calls.lock().unwrap().is_empty(), "nothing ran as a process");
}

#[test]
fn a_lane_of_two_slots_estimates_two_at_a_time() {
    let r = rules();
    let jobs: Vec<Job> = (1..=4).map(|n| Job::new(&format!("t{n}"), "A", "lint", vec![], None, 0.0)).collect();
    let refs: Vec<&Job> = jobs.iter().collect();
    let w = agentq::estimate::waits(&[], &refs, &[], &r, 2, 0.0);
    assert_eq!((w["t1"], w["t2"], w["t3"], w["t4"]), (0.0, 0.0, 10.0, 10.0));
    let w = agentq::estimate::waits(&[], &refs, &[], &r, 1, 0.0);
    assert_eq!(w["t4"], 30.0);
}

#[test]
fn the_built_in_defaults_queue_any_command_line_and_refuse_an_empty_one() {
    let r = Rules::defaults().unwrap();
    assert_eq!(r.lane_names(), ["main"]);
    assert_eq!(r.owner.gated, ["priority"]);
    let run = agentq::cli::request(&r, "ada", "run", vec!["make".into(), "test".into()], None, "t1", 0.0).unwrap();
    assert_eq!(run.args, ["make", "test"]);
    let (program, args) = agentq::runner::job::script_line(
        &r.kinds["run"],
        &run.args,
        std::path::Path::new("/r"),
        "t1",
        std::path::Path::new("/x"),
    );
    assert_eq!((program.as_str(), args), ("make", vec!["test".to_string()]));
    let empty = agentq::cli::request(&r, "ada", "run", vec![], None, "t2", 0.0).unwrap_err();
    assert!(empty.contains("give a command line"), "{empty}");
}

#[test]
fn owner_hold_stops_the_group_and_keeps_waiting_tickets() {
    use std::time::{Duration, Instant};

    let s = scratch("owner_hold");
    let (mut r, _) = plain_runner(&s);
    let base = CONFIG.split_once("[kinds.ask]").unwrap().0;
    let config = s.root.join("agentq.toml");
    let text = format!("{base}\n[hold]\nlanes = [\"slow\"]");
    std::fs::write(&config, &text).unwrap();
    r.rules = Rules::parse(&text, "test").unwrap();
    r.exec = Box::new(agentq::exec::RealExec);
    let script = "sh -c 'trap \"\" TERM; echo $$ > child; exec sleep 10' & wait";
    r.rules.kinds.get_mut("e2e").unwrap().command = vec!["sh".into(), "-c".into(), script.into()];
    let active = submit(&r, "A", &["e2e"], None);
    let queued = submit(&r, "B", &["e2e"], None);
    let other = submit(&r, "C", &["lint"], None);
    r.store.update(&other, |j| j.status = Status::Running).unwrap();
    let hold = |args: &[&str]| {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_agentq"))
            .env_remove("AGENTQ_AGENT")
            .env_remove("AGENTQ_DIR")
            .arg("--config")
            .arg(&config)
            .arg("hold")
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    std::thread::scope(|scope| {
        let running = scope.spawn(|| r.tick("slow"));
        let start = Instant::now();
        let child: i32 = loop {
            if let Some(pid) = std::fs::read_to_string(s.root.join("child")).ok().and_then(|s| s.trim().parse().ok()) {
                break pid;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(20));
        };
        hold(&["--agent", "B"]);
        assert!(!job(&r, &active).cancel);
        hold(&[]);
        assert!(running.join().unwrap());
        assert_eq!(job(&r, &active).status, Status::Cancelled);
        assert_eq!(job(&r, &queued).status, Status::Queued);
        assert!(!job(&r, &other).cancel);
        let stopped = Instant::now();
        while agentq::exec::alive(child) {
            assert!(stopped.elapsed() < Duration::from_secs(2), "child survived hold");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}
