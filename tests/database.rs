//! Database-mode durability, migration and the indexes used by the scheduler.
mod common;

use agentq::exec::Exit;
use agentq::job::{Job, Status};
use agentq::store::{Hold, Store, Timing};
use std::fs;

fn ticket(store: &Store, agent: &str, group: &str) -> Job {
    let lock = store.lock().unwrap();
    let id = store.next_ticket(&lock).unwrap();
    let mut job = Job::new(&id, agent, "test", vec!["one".into()], None, 10.);
    job.workflow.group = Some(group.into());
    store.write_job(&job).unwrap();
    job
}

#[test]
fn ticket_transitions_indexes_and_event_cursors_survive_restart() {
    let scratch = common::scratch("db_transitions");
    let root = scratch.root.join("db");
    let store = Store::open_redb(&root).unwrap();
    assert!(store.is_redb());
    let first = ticket(&store, "FAY", "green");
    let second = ticket(&store, "DEV", "green");
    assert_eq!(store.unfinished(), vec![first.clone(), second.clone()]);
    assert_eq!(store.jobs_by_agent("DEV"), vec![second.clone()]);
    assert_eq!(store.jobs_by_group("green"), store.unfinished());
    let running = store
        .update(&first.ticket, |j| {
            j.status = Status::Building;
            j.workflow.group = Some("blue".into());
        })
        .unwrap()
        .unwrap();
    assert_eq!(store.jobs_by_group("blue"), vec![running.clone()]);
    assert_eq!(store.jobs_by_group("green"), vec![second.clone()]);
    assert_eq!(store.unfinished(), vec![running, second.clone()]);
    let done = store.update(&first.ticket, |j| j.finish(&Exit::Code(0), 100.)).unwrap().unwrap();
    store.update(&first.ticket, |j| j.log = None).unwrap();
    assert_eq!(store.unfinished(), vec![second.clone()]);
    let events = store.events(2).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, 3);
    assert_eq!(events[0].1["status"], "building");
    assert_eq!(events[1].1["status"], "passed");
    assert!(store.events(u64::MAX).unwrap().is_empty());
    assert!(!root.join("jobs/t1.json").exists());
    drop(store);
    let reopened = Store::open_redb(&root).unwrap();
    assert_eq!(reopened.events(2).unwrap(), events);
    assert_eq!(reopened.jobs(), vec![done, second.clone()]);
    assert_eq!(reopened.unfinished(), vec![second]);
    assert_eq!(ticket(&reopened, "GUS", "red").ticket, "t3");
}

#[test]
fn migration_preserves_held_work_timings_counters_and_originals() {
    let s = common::scratch("db_migrate");
    let root = s.root.join("queue");
    let old = Store::open(&root).unwrap();
    let job = ticket(&old, "FAY", "g");
    let raw = fs::read(root.join("jobs/t1.json")).unwrap();
    let timing = Timing { kind: "test".into(), key: "one".into(), secs: 12., passed: true, at: 15. };
    let hold = Hold { by: "owner".into(), reason: "measuring".into(), since: 11. };
    old.set_hold(Some(&hold)).unwrap();
    old.add_timing(&timing).unwrap();
    old.batch_dir("b8");
    fs::write(old.path("next_ticket"), "100").unwrap();
    assert!(Store::open_redb(&root).unwrap_err().contains("migrate"));
    assert!(!root.join("queue.redb").exists());
    Store::migrate_redb(&root).unwrap();
    assert!(Store::migrate_redb(&root).is_err());
    assert!(Store::open(&root).is_err());
    assert!(old.write_job(&job).is_err());
    let store = Store::open_redb(&root).unwrap();
    assert_eq!(store.hold(0, 20.), Some(hold));
    let cursor = old.events(0).unwrap()[0].0;
    assert_eq!(store.events(0).unwrap()[0].0, cursor);
    assert_eq!(store.events(cursor).unwrap()[0].1["imported"], true);
    assert_eq!(store.timings(), vec![timing.clone()]);
    store.add_timing(&timing).unwrap();
    assert_eq!(store.timings().len(), 2);
    assert_eq!(store.job("t1"), Some(job.clone()));
    assert_eq!(store.unfinished(), vec![job]);
    assert_eq!(ticket(&store, "DEV", "g").ticket, "t100");
    assert_eq!(store.next_batch(&store.lock().unwrap()).unwrap(), "b9");
    store.set_hold(None).unwrap();
    assert!(store.hold(0, 20.).is_none());
    store.update("t1", |j| j.finish(&Exit::Cancelled, 50.)).unwrap();
    assert_eq!(raw, fs::read(root.join("jobs/t1.json")).unwrap());
    assert!(root.join("hold.json").exists());
    assert_eq!(fs::read_to_string(root.join("next_ticket")).unwrap(), "100");
}

#[test]
fn live_runner_and_malformed_ticket_both_prevent_publication() {
    let s = common::scratch("db_no_partial");
    let store = Store::open(&s.root.join("queue")).unwrap();
    let first = ticket(&store, "DEV", "g");
    let runner = fs::File::create(store.path("runner.lock")).unwrap();
    runner.lock().unwrap();
    assert!(Store::migrate_redb(&store.root).unwrap_err().contains("runner"));
    drop(runner);
    fs::write(store.path("jobs/t2.json"), b"broken").unwrap();
    assert!(Store::migrate_redb(&store.root).unwrap_err().contains("t2.json"));
    assert!(!store.path("queue.redb").exists());
    assert_eq!(store.job("t1"), Some(first));
    ticket(&store, "GUS", "g");
    Store::migrate_redb(&store.root).unwrap();
    assert_eq!(Store::open_redb(&store.root).unwrap().jobs().len(), 2);
}

#[test]
fn json_cursor_returns_only_following_transitions() {
    let s = common::scratch("db_follow");
    let store = Store::open(&s.root.join("queue")).unwrap();
    assert!(store.events(0).unwrap().is_empty());
    ticket(&store, "FAY", "g");
    let cursor = store.events(0).unwrap()[0].0;
    store.update("t1", |j| j.notes.push("context".into())).unwrap();
    assert!(store.events(cursor).unwrap().is_empty());
    store.update("t1", |j| j.waiting = Some("held".into())).unwrap();
    let later = store.events(cursor).unwrap();
    assert_eq!(later.len(), 1);
    assert_eq!(later[0].1["waiting"], "held");
    assert!(later[0].0 > cursor);
    assert!(store.events(later[0].0).unwrap().is_empty());
}

#[test]
fn failed_batch_preserves_tickets_indexes_and_events() {
    let s = common::scratch("db_batch");
    let store = Store::open_redb(&s.root.join("queue")).unwrap();
    let first = ticket(&store, "A", "g");
    let mut cancelled = first.clone();
    cancelled.finish(&Exit::Cancelled, 11.);
    let invalid = Job::new("not-a-ticket", "A", "test", Vec::new(), None, 12.);
    assert!(store.write_jobs(&[cancelled, invalid]).is_err());
    assert_eq!(store.events(0).unwrap().len(), 1);
    assert_eq!(store.unfinished(), vec![first.clone()]);
    assert_eq!(store.jobs_by_group("g"), vec![first]);
}

#[test]
fn settings_and_builds_migrate_and_leave_the_originals_frozen() {
    use agentq::claims::Claims;
    use agentq::config::Switch;
    use agentq::fingerprint::{self, Built};
    use agentq::owner::approver::Verdict;
    let s = common::scratch("db_settings");
    let mut rules = common::test_rules();
    rules.switches.insert("demo".into(), Switch { about: "example".into() });
    let (mut r, _) = common::runner(&s, rules, Box::new(|_| Exit::Code(0)));
    let change = |r: &agentq::runner::Runner, word: &str| {
        let (approver, _) = common::stub(true, Verdict::Approved);
        agentq::switch::command(&r.store, &r.rules, &common::gate(r, approver), vec!["demo".into(), word.into()], 12.)
            .unwrap();
    };
    let mut claims = Claims::default();
    claims.claim("ADA", &["crates/b".into()], 11.);
    claims.save(&r.store).unwrap();
    change(&r, "on");
    let root = r.store.root.clone();
    let mut built = Built {
        fingerprint: "a".into(),
        files: Default::default(),
        crates: Default::default(),
        built_at: 10.,
        ticket: "b1".into(),
    };
    fingerprint::save_record(&r.store, "bin", built.clone()).unwrap();
    let originals =
        ["claims.json", "switches.json", "binaries.json"].map(|name| (name, fs::read(root.join(name)).unwrap()));
    assert!(Store::open_redb(&root).unwrap_err().contains("migrate"));
    Store::migrate_redb(&root).unwrap();
    r.store = Store::open_redb(&root).unwrap();
    assert_eq!(Claims::load(&r.store), claims);
    assert!(agentq::switch::load(&r.store)["demo"].on);
    assert_eq!(fingerprint::record(&r.store, "bin"), Some(built.clone()));
    let initial = r.store.builds_version().unwrap();
    claims.set_ready("ADA", &[], false);
    claims.save(&r.store).unwrap();
    change(&r, "off");
    assert_eq!(r.store.builds_version(), Some(initial.clone()));
    built.fingerprint = "b".into();
    fingerprint::save_record(&r.store, "bin", built.clone()).unwrap();
    let version = r.store.builds_version().unwrap();
    assert_ne!(version, initial);
    drop(r);
    let reopened = Store::open_redb(&root).unwrap();
    assert_eq!(reopened.builds_version(), Some(version));
    assert_eq!(fingerprint::records(&reopened)["bin"], built);
    assert_eq!(Claims::load_to_change(&reopened).unwrap(), claims);
    assert!(!agentq::switch::load(&reopened)["demo"].on);
    for (name, bytes) in originals {
        assert_eq!(fs::read(root.join(name)).unwrap(), bytes);
    }
}

#[test]
fn a_new_build_record_wakes_a_held_binary_without_a_source_edit() {
    use agentq::fingerprint;
    use agentq::store::now;
    let s = common::scratch("db_generation");
    let mut rules = common::test_rules();
    rules.hold.lanes = vec!["build".into()];
    let (mut r, calls) = common::runner(&s, rules, Box::new(|_| Exit::Code(0)));
    r.store = Store::open_redb(&r.store.root).unwrap();
    let bin = r.rules.kinds["shot"].binary.as_ref().unwrap();
    let path = bin.path();
    let source = s.root.join("crates/b/src/lib.rs");
    fs::create_dir_all(s.root.join(&path).parent().unwrap()).unwrap();
    fs::write(s.root.join(&path), "binary").unwrap();
    fs::write(s.root.join(format!("{path}.d")), format!("{path}: {}\n", source.display())).unwrap();
    let graph = r.graph();
    let save = || {
        let current = fingerprint::snapshot(&r.store, &r.root, &fingerprint::inputs(&r.root, bin, &graph));
        let (built, _) = fingerprint::after_build(&current, &current, &graph, "b1", now());
        fingerprint::save_record(&r.store, &path, built).unwrap();
    };
    save();
    fs::write(&source, "an edited source").unwrap();
    r.store.set_hold(Some(&Hold { reason: "quiet".into(), by: "owner".into(), since: now() })).unwrap();
    let t = common::submit(&r, "DEV", &["shot", "scene"], Some("built"));
    common::drain(&r);
    assert_eq!(common::job(&r, &t).waiting.as_deref(), Some("held: quiet"));
    assert!(!r.tick("gpu"));
    save();
    assert!(r.tick("gpu"));
    assert_eq!(common::job(&r, &t).status, Status::Passed);
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(!r.store.path("binaries.json").exists());
}
