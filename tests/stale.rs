//! Claims left behind: released once past their deadline, untouched and
//! with no job of their agent; kept while touched or while a job waits or
//! runs; an UNREADY ends with its claim; each release is recorded, shown on
//! the board and told to its agent once.

mod common;

use std::fs;
use std::time::{Duration, SystemTime};

use agentq::claims::stale::{self, last_touch};
use agentq::claims::{Claims, Plan};
use agentq::config::ClaimRules;
use agentq::exec::Exit;
use agentq::job::Status;
use agentq::store::now;
use common::*;

fn rules() -> ClaimRules {
    ClaimRules { untouched_s: 1800, no_plan_s: 7200, sweep_s: 60 }
}

/// Sets a file's (or folder's) change time `ago` seconds back.
fn age(path: &std::path::Path, ago: f64) {
    let t = SystemTime::now() - Duration::from_secs_f64(ago);
    fs::File::options().read(true).open(path).unwrap().set_modified(t).unwrap();
}

fn age_tree(path: &std::path::Path, ago: f64) {
    if path.is_dir() {
        for e in fs::read_dir(path).unwrap() {
            age_tree(&e.unwrap().path(), ago);
        }
    }
    age(path, ago);
}

/// Every file under crates/ untouched for three hours; `who` claims
/// `paths` made `made` seconds ago, its `--in` `due` seconds ago.
fn setup(r: &agentq::runner::Runner, s: &Scratch, who: &str, paths: &[&str], made: f64, due: f64, ready: bool) {
    age_tree(&s.root.join("crates"), 3.0 * 3600.0);
    let t = now();
    let mut c = Claims::load(&r.store);
    c.claim(who, &paths.iter().map(|p| p.to_string()).collect::<Vec<_>>(), t - made);
    c.set_ready(who, &[], ready);
    c.plans.insert(who.into(), Plan { what: "test a".into(), at: t - due });
    c.save(&r.store).unwrap();
}

#[test]
fn a_stale_unready_claim_is_released_recorded_and_told_once() {
    let s = scratch("stale_release");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    setup(&r, &s, "ALI", &["crates/a/src/lib.rs", "crates/b"], 4.0 * 3600.0, 7200.0, false);
    assert_eq!(Claims::load(&r.store).unready().count(), 2);
    let report = stale::report(&r.store, &s.root, &rules(), now());
    assert!(report.contains("stale: released at the runner's next look"), "{report}");
    let out = stale::sweep(&r.store, &s.root, &rules(), now()).unwrap();
    let paths: Vec<&str> = out.iter().map(|x| x.path.as_str()).collect();
    assert_eq!(paths, ["crates/a/src/lib.rs", "crates/b", "next: test a"]);
    assert!(out[0].was_unready && out[0].untouched_s >= 3.0 * 3600.0 - 5.0, "{out:?}");
    let c = Claims::load(&r.store);
    assert!(c.claims.is_empty() && c.plans.is_empty(), "the claims and the plan are gone: {c:?}");
    assert_eq!(c.unready().count(), 0, "nothing UNREADY left to hold a build");
    // serde_json reads floats back to within an ulp, not exactly (no `float_roundtrip`).
    let back = stale::released_since(&r.store, 0.0);
    let key = |x: &stale::Released| (x.agent.clone(), x.path.clone(), x.was_unready);
    assert_eq!(back.iter().map(key).collect::<Vec<_>>(), out.iter().map(key).collect::<Vec<_>>());
    assert!(back
        .iter()
        .zip(&out)
        .all(|(a, b)| (a.untouched_s - b.untouched_s).abs() < 1e-6 && (a.at - b.at).abs() < 1e-6));
    let board = agentq::board::render(&r.store, &r.rules, &[], now());
    assert!(board.contains("released ALI's claim on crates/b (was UNREADY): untouched 3h"), "{board}");
    let told = stale::notices_for(&r.store, "ALI");
    assert!(told.contains("released ALI's claim on crates/a/src/lib.rs"), "{told}");
    assert!(stale::notices_for(&r.store, "ALI").is_empty(), "told once");
    assert!(stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().is_empty(), "nothing left to release");
}

#[test]
fn a_recently_touched_file_or_one_deep_in_a_folder_keeps_the_claim() {
    let s = scratch("stale_touched");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    setup(&r, &s, "ALI", &["crates/a/src/lib.rs", "crates/b"], 4.0 * 3600.0, 7200.0, false);
    fs::write(s.root.join("crates/a/src/lib.rs"), "pub fn a() { }\n").unwrap();
    fs::write(s.root.join("crates/b/src/lib.rs"), "pub fn b() { }\n").unwrap();
    age(&s.root.join("crates/b/src"), 3.0 * 3600.0);
    age(&s.root.join("crates/b"), 3.0 * 3600.0);
    let after = now() - 1800.0;
    assert!(last_touch(&s.root, "crates/b", after).unwrap() > after, "a file deep in the folder counts");
    assert!(stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().is_empty());
    assert_eq!(Claims::load(&r.store).claims.len(), 2);
}

#[test]
fn a_claim_before_its_deadline_or_lately_made_is_kept() {
    let s = scratch("stale_deadline");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    setup(&r, &s, "ALI", &["crates/a"], 4.0 * 3600.0, -600.0, true);
    assert!(stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().is_empty(), "its --in is still ahead");
    setup(&r, &s, "BEA", &["crates/b"], 60.0, 7200.0, true);
    assert!(
        stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().is_empty(),
        "made a minute ago: the making is a touch"
    );
    let mut c = Claims::load(&r.store);
    c.plans.clear();
    c.claim("CAL", &["crates/c".into()], now() - 2700.0);
    c.save(&r.store).unwrap();
    let out: Vec<String> =
        stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().into_iter().map(|x| x.path).collect();
    assert_eq!(out, ["crates/a"], "no --in: each goes no_plan_s after its making (CAL's is 75 min ahead)");
}

#[test]
fn a_claim_whose_agent_has_a_job_queued_or_running_is_kept() {
    let s = scratch("stale_busy");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    setup(&r, &s, "ALI", &["crates/a"], 4.0 * 3600.0, 7200.0, false);
    let t = submit(&r, "ALI", &["check", "-p", "a"], None);
    assert!(stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().is_empty(), "queued");
    r.store.update(&t, |j| j.status = Status::Building).unwrap();
    assert!(stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().is_empty(), "running");
    let report = stale::report(&r.store, &s.root, &rules(), now());
    assert!(report.contains("kept: a job of its agent"), "{report}");
    r.store.update(&t, |j| j.status = Status::Passed).unwrap();
    assert_eq!(stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().len(), 2, "the claim and its plan");
}

#[test]
fn claiming_again_keeps_a_claim_alive() {
    let s = scratch("stale_reclaim");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    setup(&r, &s, "ALI", &["crates/a"], 4.0 * 3600.0, 7200.0, true);
    let mut c = Claims::load(&r.store);
    c.claim("ALI", &["crates/a".into()], now());
    c.save(&r.store).unwrap();
    assert!(stale::sweep(&r.store, &s.root, &rules(), now()).unwrap().is_empty());
}
