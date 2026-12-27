//! The queue's files, the cargo request's shape, the plan's batching, the
//! hold and the estimates.

mod common;

use agentq::cargo::args as cargo_args;
use agentq::claims::Claims;
use agentq::estimate::{self, parse_duration};
use agentq::job::{Job, Status};
use agentq::plan::{self, Action, Ctx};
use agentq::store::{now, Hold, Store, Timing};
use common::*;

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

#[test]
fn a_job_file_round_trips_and_tickets_count_up() {
    let s = scratch("roundtrip");
    let store = Store::open(&s.root.join("target/queue")).unwrap();
    let (t1, t2) = {
        let g = store.lock().unwrap();
        (store.next_ticket(&g).unwrap(), store.next_ticket(&g).unwrap())
    };
    assert_eq!((t1.as_str(), t2.as_str()), ("t1", "t2"));
    let mut j = Job::new(&t2, "FAY", "test", words("-p planner -- density"), None, 12.5);
    j.notes.push("a note".into());
    store.write_job(&j).unwrap();
    assert_eq!(store.job("t2"), Some(j.clone()));
    store.write_job(&Job::new(&t1, "DEV", "check", words("-p server"), None, 10.0)).unwrap();
    assert_eq!(store.jobs().iter().map(|j| j.ticket.as_str()).collect::<Vec<_>>(), ["t1", "t2"]);
    assert!(!s.root.join("target/queue/jobs").read_dir().unwrap().any(|e| e
        .unwrap()
        .path()
        .to_string_lossy()
        .contains(".tmp")));
    let t = Timing { kind: "test".into(), key: "planner".into(), secs: 3.0, passed: true, at: 1.0 };
    store.add_timing(&t).unwrap();
    store.add_timing(&t).unwrap();
    assert_eq!(store.timings(), vec![t.clone(), t]);
}

#[test]
fn the_hold_round_trips_and_lifts_after_its_max() {
    let s = scratch("hold");
    let store = Store::open(&s.root.join("target/queue")).unwrap();
    assert_eq!(store.hold(0, now()), None);
    let h = Hold { reason: "perf testing".into(), by: "owner".into(), since: 100.0 };
    store.set_hold(Some(&h)).unwrap();
    assert_eq!(store.hold(0, 10_000.0), Some(h.clone()));
    assert_eq!(store.hold(60, 10_000.0), None, "max_s 60 has passed");
    store.set_hold(None).unwrap();
    assert_eq!(store.hold(0, 200.0), None);
}

#[test]
fn a_cargo_request_reads_into_packages_shape_and_filter() {
    let r = cargo_args::parse(&words("-p planner --lib -p server -- density --exact"));
    assert_eq!(r.packages, ["planner", "server"]);
    assert_eq!(r.shape, ["--lib"]);
    assert_eq!(r.after, ["density", "--exact"]);
    assert!(r.mergeable);
    for (line, why) in [
        ("--workspace", "--workspace"),
        ("-p a --features x", "--features"),
        ("-p a --doc", "--doc"),
        ("--lib", "no -p"),
    ] {
        let r = cargo_args::parse(&words(line));
        assert!(!r.mergeable, "{line}");
        assert!(r.alone_because.unwrap().contains(why), "{line}");
    }
    assert_eq!(cargo_args::parse(&words("--package=a -pb")).packages, ["a", "b"]);
}

fn ctx_plan(r: &agentq::runner::Runner, lane: &str, hold: Option<&str>) -> plan::Plan {
    let jobs = r.store.jobs();
    let claims = Claims::load(&r.store);
    let g = r.graph();
    let decisions = r.decisions(&jobs, &g);
    let ctx = Ctx {
        rules: &r.rules,
        jobs: &jobs,
        claims: &claims,
        graph: &g,
        hold: hold.map(String::from),
        now: now(),
        decisions: &decisions,
        auto: &[],
        first: &Default::default(),
        exts: &[],
    };
    plan::plan(lane, &ctx)
}

#[test]
fn requests_of_one_shape_merge_and_others_wait_their_turn() {
    let s = scratch("merge");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| agentq::exec::Exit::Code(0)));
    let t1 = submit(&r, "FAY", &["test", "-p", "a", "--", "density"], None);
    let t2 = submit(&r, "DEV", &["test", "-p", "b"], None);
    let t3 = submit(&r, "GUS", &["test", "-p", "c", "--lib"], None);
    let t4 = submit(&r, "XX", &["test", "--workspace"], None);
    match ctx_plan(&r, "build", None).action {
        Some(Action::Cargo { tickets, packages, exact, .. }) => {
            assert_eq!(tickets, [t1, t2]);
            assert_eq!(packages, ["a", "b"]);
            assert!(exact);
        }
        other => panic!("{other:?}"),
    }
    for t in ["t1", "t2"] {
        r.store.update(t, |j| j.status = Status::Passed).unwrap();
    }
    match ctx_plan(&r, "build", None).action {
        Some(Action::Cargo { tickets, shape, .. }) => {
            assert_eq!((tickets, shape), (vec![t3], vec!["--lib".to_string()]))
        }
        other => panic!("{other:?}"),
    }
    r.store.update("t3", |j| j.status = Status::Passed).unwrap();
    match ctx_plan(&r, "build", None).action {
        Some(Action::Cargo { tickets, exact, notes, .. }) => {
            assert_eq!(tickets, [t4]);
            assert!(!exact);
            assert!(notes[0].contains("not merged"), "{notes:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn checks_go_before_tests_by_priority() {
    let s = scratch("priority");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| agentq::exec::Exit::Code(0)));
    submit(&r, "A", &["test", "-p", "a"], None);
    let t2 = submit(&r, "B", &["check", "-p", "b"], None);
    match ctx_plan(&r, "build", None).action {
        Some(Action::Cargo { sub, tickets, .. }) => {
            assert_eq!((sub.as_str(), tickets), ("check", vec![t2]))
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_hold_stops_the_build_and_gpu_lanes_but_not_the_light_one() {
    let s = scratch("holdlanes");
    let (r, calls) = runner(&s, test_rules(), Box::new(|_| agentq::exec::Exit::Code(0)));
    let t1 = submit(&r, "A", &["check", "-p", "a"], None);
    let t2 = submit(&r, "B", &["checks", "--quick"], None);
    let p = ctx_plan(&r, "build", Some("perf testing"));
    assert_eq!(p.action, None);
    assert_eq!(p.waiting, vec![(t1.clone(), "held: perf testing".to_string())]);
    assert!(matches!(ctx_plan(&r, "light", Some("perf testing")).action, Some(Action::Run { .. })));
    r.store.set_hold(Some(&Hold { reason: "perf".into(), by: "owner".into(), since: now() })).unwrap();
    drain(&r);
    assert_eq!(job(&r, &t1).status, Status::Queued, "held");
    assert_eq!(job(&r, &t1).waiting.as_deref(), Some("held: perf"));
    assert_eq!(job(&r, &t2).status, Status::Passed, "light lane ran");
    assert_eq!(calls.lock().unwrap().len(), 1);
    r.store.set_hold(None).unwrap();
    drain(&r);
    assert_eq!(job(&r, &t1).status, Status::Passed);
}

#[test]
fn estimates_come_from_past_runs_of_the_same_packages_then_the_kind_then_the_guess() {
    let rules = rules();
    let t = |key: &str, secs: f64| Timing { kind: "test".into(), key: key.into(), secs, passed: true, at: 0.0 };
    let none: Vec<Timing> = vec![];
    let e = estimate::estimate("test", "planner", &none, &rules);
    assert_eq!(e.secs, rules.kinds["test"].estimate_s() as f64);
    assert!(e.from.contains("never timed"));
    let past = vec![t("server", 100.0), t("planner", 10.0), t("planner", 20.0)];
    let e = estimate::estimate("test", "planner", &past, &rules);
    assert_eq!((e.secs, e.from.contains("2 past runs of test on planner")), (15.0, true));
    let e = estimate::estimate("test", "sites", &past, &rules);
    assert_eq!(e.secs, 20.0, "the median of 100, 10 and 20: one slow run does not move it");
    assert_eq!(parse_duration("15m").unwrap(), 900.0);
    assert_eq!(parse_duration("90s").unwrap(), 90.0);
    assert!(parse_duration("soon").is_err());
}

#[test]
fn a_queued_jobs_wait_counts_what_runs_and_each_batch_ahead_once() {
    let rules = rules();
    let mk = |t: &str, kind: &str, args: &str| Job::new(t, "A", kind, words(args), None, 0.0);
    let mut running = mk("t1", "build", "-p x");
    running.started = Some(100.0);
    let q = [mk("t2", "test", "-p a"), mk("t3", "test", "-p b"), mk("t4", "test", "-p c --lib")];
    let timings = vec![Timing { kind: "build".into(), key: "x".into(), secs: 50.0, passed: true, at: 0.0 }];
    let queued: Vec<&Job> = q.iter().collect();
    let w = estimate::waits(&[&running], &queued, &timings, &rules, 1, 120.0);
    let guess = rules.kinds["test"].estimate_s() as f64;
    assert_eq!(w["t2"], 30.0, "50 s estimate, 20 s in");
    assert_eq!(w["t3"], 30.0, "merges with t2");
    assert_eq!(w["t4"], 30.0 + guess, "another shape waits for the batch");
}

#[test]
fn heavy_processes_outside_the_runner_are_found_and_its_own_are_not() {
    let ps = "1 0 /sbin/launchd
100 1 target/debug/agentq run
101 100 cargo test --no-run -p a
102 101 rustc --crate-name a
200 1 cargo build -p server
201 200 rustc --crate-name server
300 1 target/release/app --window
400 1 cargo metadata --no-deps
500 1 /bin/zsh -c cargo test -p x";
    let found = agentq::outside::find(&rules().outside, ps, Some(100));
    assert_eq!(
        found,
        vec![(200, "cargo build -p server".to_string()), (300, "target/release/app --window".to_string())]
    );
}

/// The jobs kept between looks follow every write: this store's, another
/// process's (a second store on the same folder) and a job removed.
#[test]
fn the_kept_jobs_follow_every_write_to_the_folder() {
    let s = scratch("kept");
    let (one, other) = (Store::open(&s.root.join("target/queue")).unwrap(), Store::at(&s.root.join("target/queue")));
    let ticket =
        |store: &Store| -> Vec<(String, Status)> { store.jobs().into_iter().map(|j| (j.ticket, j.status)).collect() };
    one.write_job(&Job::new("t1", "A", "test", words("-p server"), None, 1.0)).unwrap();
    assert_eq!(ticket(&one), [("t1".to_string(), Status::Queued)]);
    let mut j = Job::new("t2", "B", "test", words("-p edits"), None, 2.0);
    other.write_job(&j).unwrap();
    assert_eq!(ticket(&one).len(), 2, "another store's new job");
    j.status = Status::Running;
    other.write_job(&j).unwrap();
    assert_eq!(ticket(&one)[1].1, Status::Running, "another store's change to a kept job");
    std::fs::remove_file(s.root.join("target/queue/jobs/t1.json")).unwrap();
    assert_eq!(ticket(&one), [("t2".to_string(), Status::Running)], "a removed job");
}

#[test]
fn the_median_ignores_one_slow_run() {
    let mut v = vec![10.0, 12.0, 11.0, 600.0, 9.0];
    assert_eq!(estimate::median(&mut v), 11.0);
    let mut even = vec![10.0, 20.0, 30.0, 600.0];
    assert_eq!(estimate::median(&mut even), 25.0);
}

#[test]
fn unfinished_tracks_changes_from_another_client_without_losing_history() {
    let s = scratch("unfinished");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| agentq::exec::Exit::Code(0)));
    let reader = Store::open(&s.root.join("target/queue")).unwrap();
    assert!(reader.unfinished().is_empty());
    let a = submit(&r, "A", &["checks"], None);
    let b = submit(&r, "B", &["checks"], None);
    assert_eq!(reader.unfinished().len(), 2);
    r.store.update(&a, |j| j.status = Status::Running).unwrap();
    assert_eq!(reader.unfinished()[0].status, Status::Running);
    r.finish(&a, &agentq::exec::Exit::Code(0), vec![]);
    let pending = reader.unfinished();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].ticket, b);
    agentq::cli::cancel(&r.store, &b).unwrap();
    assert!(reader.unfinished().is_empty());
    assert_eq!(reader.jobs().len(), 2);
}
