//! Limits that follow each job's estimate: overdue marked and told, stopped
//! past the multiple and the floor when the estimate is strong, never on a
//! weak one, `--expect` honoured, merged batches judged whole, the stopped
//! record's wording, and job files from before these fields still read.

mod common;

use std::fs;

use agentq::exec::{Exec, Exit, RealExec, RunSpec};
use agentq::job::{Job, Status};
use agentq::limits::{self, KindLimits};
use agentq::runner::Runner;
use common::*;

const NOW: f64 = 2_000_000_000.0;

fn limited() -> agentq::config::Rules {
    let mut rules = test_rules();
    rules.limits.warn_after = 3.0;
    rules.limits.warn_floor_s = 60;
    rules.limits.stop_after = 10.0;
    rules.limits.stop_floor_s = 300;
    rules.limits.strong_runs = 2;
    rules
}

/// A passed run of the request, `secs` long, finished an hour ago.
fn past(r: &Runner, line: &[&str], secs: f64) {
    let t = submit(r, "OLD", line, None);
    let mut j = job(r, &t);
    j.status = Status::Passed;
    j.started = Some(NOW - 3600.0 - secs);
    j.finished = Some(NOW - 3600.0);
    r.store.write_job(&j).unwrap();
}

/// The request running for `ago` seconds in batch `batch`.
fn running(r: &Runner, agent: &str, line: &[&str], ago: f64, status: Status, batch: &str) -> String {
    let t = submit(r, agent, line, None);
    r.store
        .update(&t, |j| {
            j.status = status;
            j.started = Some(NOW - ago);
            j.batch = Some(batch.into());
        })
        .unwrap();
    t
}

fn stop_line(r: &Runner, t: &str) -> Option<String> {
    fs::read_to_string(r.stop_file(t)).ok()
}

#[test]
fn a_job_past_its_warning_is_marked_overdue_and_told() {
    let s = scratch("lim_overdue");
    let (r, _) = runner(&s, limited(), Box::new(|_: &RunSpec| Exit::Code(0)));
    past(&r, &["check", "-p", "a"], 30.0);
    past(&r, &["check", "-p", "a"], 30.0);
    let t = running(&r, "FAY", &["check", "-p", "a"], 100.0, Status::Building, "b1");
    r.watch_limits(NOW);
    let j = job(&r, &t);
    let o = j.overdue.clone().expect("overdue");
    assert_eq!(o.estimate_s, 30.0);
    assert!(j.notes.iter().any(|n| n.contains("overdue 1m40s of ~30s (median of 2 passed runs of this same request)")));
    assert!(agentq::cli::result_text(&j, NOW).contains("overdue: past its limit's warning at 1m40s of ~30s"));
    assert!(limits::notices_for(&r.store, "FAY").contains("overdue 1m40s of ~30s"));
    assert!(limits::notices_for(&r.store, "owner").contains("FAY check -p a"));
    assert!(limits::notices_for(&r.store, "FAY").is_empty(), "told once");
    assert_eq!(stop_line(&r, &t), None, "100 s is under the floor");
    r.watch_limits(NOW + 1.0);
    assert_eq!(job(&r, &t).notes.iter().filter(|n| n.contains("overdue")).count(), 1, "marked once");
}

#[test]
fn a_strong_estimate_stops_past_the_multiple_and_the_floor() {
    let s = scratch("lim_stop");
    let (r, _) = runner(&s, limited(), Box::new(|_: &RunSpec| Exit::Code(0)));
    past(&r, &["check", "-p", "a"], 10.0);
    past(&r, &["check", "-p", "a"], 10.0);
    let t = running(&r, "FAY", &["check", "-p", "a"], 250.0, Status::Building, "b1");
    r.watch_limits(NOW);
    assert!(job(&r, &t).overdue.is_some());
    assert_eq!(stop_line(&r, &t), None, "25 times, but under the 300 s floor");
    r.watch_limits(NOW + 51.0);
    let line = stop_line(&r, &t).expect("stopped");
    assert_eq!(line, "stopped: 30 times its estimate of 10 s (the kind's limit is 1800 s)");
    assert!(limits::notices_for(&r.store, "FAY").contains(&line));
    assert!(job(&r, &t).notes.iter().any(|n| n.contains("the estimate: median of 2 passed runs of this same request")));
}

#[test]
fn a_weak_estimate_warns_and_never_stops() {
    let s = scratch("lim_weak");
    let (r, _) = runner(&s, limited(), Box::new(|_: &RunSpec| Exit::Code(0)));
    past(&r, &["check", "-p", "b"], 10.0);
    past(&r, &["check", "-p", "b"], 10.0);
    past(&r, &["check", "-p", "a"], 10.0);
    let t = running(&r, "FAY", &["check", "-p", "a"], 5000.0, Status::Building, "b1");
    r.watch_limits(NOW);
    let j = job(&r, &t);
    assert!(j.overdue.unwrap().from.contains("weak, 1 of 2 passed runs of this same request"));
    assert_eq!(stop_line(&r, &t), None, "only the kind's ceiling stops it");
}

#[test]
fn a_kind_may_turn_the_stop_off() {
    let s = scratch("lim_kind");
    let mut rules = limited();
    rules.kinds.get_mut("check").unwrap().limits = Some(KindLimits { stop_after: Some(0.0), ..Default::default() });
    let (r, _) = runner(&s, rules, Box::new(|_: &RunSpec| Exit::Code(0)));
    past(&r, &["check", "-p", "a"], 10.0);
    past(&r, &["check", "-p", "a"], 10.0);
    let t = running(&r, "FAY", &["check", "-p", "a"], 5000.0, Status::Building, "b1");
    r.watch_limits(NOW);
    assert!(job(&r, &t).overdue.is_some());
    assert_eq!(stop_line(&r, &t), None);
}

#[test]
fn expect_is_used_in_place_of_the_estimate() {
    let s = scratch("lim_expect");
    let (r, _) = runner(&s, limited(), Box::new(|_: &RunSpec| Exit::Code(0)));
    let args = ["--agent", "FAY", "--expect", "20m", "check", "-p", "a"].map(String::from).to_vec();
    let out = agentq::cli::submit(&r.store, &r.rules, &[], args).unwrap();
    assert!(out.contains("expect: 20m00s as you said"), "{out}");
    let t = out.lines().next().unwrap().to_string();
    let j = job(&r, &t);
    assert_eq!((j.expect_s, j.args.clone()), (Some(1200.0), vec!["-p".to_string(), "a".into()]));
    r.store
        .update(&t, |j| {
            j.status = Status::Building;
            j.started = Some(NOW - 3000.0);
            j.batch = Some("b1".into());
        })
        .unwrap();
    r.watch_limits(NOW);
    assert!(job(&r, &t).overdue.is_none(), "3000 s is under 3 times 20m");
    r.watch_limits(NOW + 1000.0);
    assert!(job(&r, &t).overdue.unwrap().from.contains("declared with --expect"));
    assert_eq!(stop_line(&r, &t), None);
    r.watch_limits(NOW + 9001.0);
    assert_eq!(stop_line(&r, &t).unwrap(), "stopped: 10 times its estimate of 1200 s (the kind's limit is 1800 s)");
}

#[test]
fn a_merged_build_is_judged_whole_and_test_runs_apart() {
    let s = scratch("lim_merged");
    let (r, _) = runner(&s, limited(), Box::new(|_: &RunSpec| Exit::Code(0)));
    for line in [["check", "-p", "a"], ["check", "-p", "b"], ["test", "-p", "a"], ["test", "-p", "b"]] {
        past(&r, &line, 10.0);
        past(&r, &line, 10.0);
    }
    past(&r, &["check", "-p", "c"], 10.0);
    let a = running(&r, "A", &["check", "-p", "a"], 400.0, Status::Building, "b1");
    let c = running(&r, "C", &["check", "-p", "c"], 400.0, Status::Building, "b1");
    r.watch_limits(NOW);
    assert!(job(&r, &a).overdue.unwrap().from.contains("the batch's estimate, the longest of its 2 requests'"));
    assert_eq!((stop_line(&r, &a), stop_line(&r, &c)), (None, None), "c's estimate is weak: the batch's is");
    let b = running(&r, "B", &["check", "-p", "b"], 400.0, Status::Building, "b2");
    let a2 = running(&r, "A", &["check", "-p", "a"], 400.0, Status::Building, "b2");
    r.watch_limits(NOW);
    assert!(stop_line(&r, &b).is_some() && stop_line(&r, &a2).is_some(), "both strong: the build stops");
    let ta = running(&r, "A", &["test", "-p", "a"], 400.0, Status::Running, "b3");
    let tb = running(&r, "B", &["test", "-p", "b"], 400.0, Status::Running, "b3");
    r.store.update(&tb, |j| j.expect_s = Some(600.0)).unwrap();
    r.watch_limits(NOW);
    assert!(stop_line(&r, &ta).is_some(), "a's test binaries, by a's own estimate");
    assert_eq!(stop_line(&r, &tb), None, "b's, by b's");
}

#[test]
fn a_job_on_a_binary_is_judged_from_its_own_run() {
    let s = scratch("lim_binary");
    let (r, _) = runner(&s, limited(), Box::new(|_: &RunSpec| Exit::Code(0)));
    past(&r, &["tool", "x"], 10.0);
    past(&r, &["tool", "x"], 10.0);
    let building = running(&r, "A", &["tool", "x"], 900.0, Status::Building, "b1");
    let t = running(&r, "A", &["tool", "x"], 900.0, Status::Running, "b2");
    r.store.update(&t, |j| j.running_since = Some(NOW - 50.0)).unwrap();
    r.watch_limits(NOW);
    assert!(job(&r, &t).overdue.is_none(), "50 s of its run; its build is not counted");
    assert!(job(&r, &building).overdue.is_none(), "its binary's build is the build's");
}

#[test]
fn a_stopped_job_is_recorded_plainly_and_not_timed() {
    let s = scratch("lim_record");
    let line = limits::stopped_line(400.0, 10.0, 300);
    assert_eq!(line, "stopped: 40 times its estimate of 10 s (the kind's limit is 300 s)");
    assert_eq!(limits::stopped_line(45.0, 10.0, 0), "stopped: 4.5 times its estimate of 10 s (the kind has no limit)");
    let said = line.clone();
    let (r, _) = runner(&s, limited(), Box::new(move |_: &RunSpec| Exit::Stopped(said.clone())));
    let t = submit(&r, "A", &["checks"], None);
    drain(&r);
    let j = job(&r, &t);
    assert_eq!((j.status, j.exit.as_deref(), agentq::cli::exit_of(&j)), (Status::Failed, Some(line.as_str()), 1));
    assert!(r.store.timings().is_empty(), "a stopped run says nothing of how long the request takes");
}

#[test]
fn the_exec_stops_a_process_on_its_stop_file() {
    let s = scratch("lim_exec");
    fs::create_dir_all(&s.root).unwrap();
    let stop = s.root.join("stop");
    let spec = RunSpec {
        program: "sleep".into(),
        args: vec!["30".into()],
        cwd: s.root.clone(),
        env: vec![],
        timeout_s: 60,
        log: s.root.join("log"),
        stdout: None,
        cancel_when: vec![],
        stop_when: vec![s.root.join("other"), stop.clone()],
    };
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        fs::write(stop, "stopped: 12 times its estimate of 2 s (the kind's limit is 60 s)").unwrap();
    });
    let started = std::time::Instant::now();
    let exit = RealExec.run(&spec);
    writer.join().unwrap();
    assert_eq!(exit, Exit::Stopped("stopped: 12 times its estimate of 2 s (the kind's limit is 60 s)".into()));
    assert!(started.elapsed().as_secs() < 10);
}

#[test]
fn job_files_from_before_the_limits_still_read() {
    let mut j = Job::new("t9", "A", "check", vec!["-p".into(), "a".into()], None, NOW);
    j.expect_s = Some(5.0);
    let mut v = serde_json::to_value(&j).unwrap();
    for k in ["expect_s", "running_since", "overdue"] {
        v.as_object_mut().unwrap().remove(k);
    }
    let old: Job = serde_json::from_value(v).unwrap();
    assert_eq!((old.expect_s, old.running_since, old.overdue), (None, None, None));
    let rules = test_rules();
    assert_eq!(rules.limits.stop_after, 0.0, "with no [limits], nothing is stopped on its estimate");
    assert_eq!(rules.limits_for("check").warn_after, 3.0);
}
