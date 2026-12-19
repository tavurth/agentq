//! A script kind's build done by the queue first (`prebuild`): its errors
//! put to their files' claimers; a job whose build fails only in another
//! agent's file waits for it (told on the board and in the claimer's
//! notices) and runs once it changes or its claimer says ready; a failure
//! in its own or an unclaimed file fails it; the wait is bounded.

mod common;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use agentq::claims::Claims;
use agentq::exec::{Exit, RunSpec};
use agentq::job::Status;
use agentq::limits;
use agentq::runner::Runner;
use agentq::store::now;
use common::*;

fn claim(r: &Runner, agent: &str, path: &str) {
    let mut c = Claims::load(&r.store);
    c.claim(agent, &[path.to_string()], now());
    c.save(&r.store).unwrap();
}

/// A runner whose `cargo test --no-run` fails at crates/a/src/lib.rs:3
/// while `broken` is set; everything else passes.
fn broken_runner(s: &Scratch) -> (Runner, Arc<std::sync::Mutex<Vec<RunSpec>>>, Arc<AtomicBool>) {
    let mut rules = test_rules();
    rules.readiness.quiet_s = 0;
    let broken = Arc::new(AtomicBool::new(true));
    let b2 = broken.clone();
    let root = s.root.clone();
    let (r, calls) = runner(
        s,
        rules,
        Box::new(move |spec: &RunSpec| {
            if spec.program == "cargo" && b2.load(Ordering::Relaxed) {
                fs::write(spec.stdout.as_ref().unwrap(), error(&root, "a", "crates/a/src/lib.rs", 3)).unwrap();
                return Exit::Code(101);
            }
            Exit::Code(0)
        }),
    );
    (r, calls, broken)
}

fn scripts_run(calls: &std::sync::Mutex<Vec<RunSpec>>) -> usize {
    calls.lock().unwrap().iter().filter(|c| c.program.ends_with("scripts/shaders.sh")).count()
}

fn builds(calls: &std::sync::Mutex<Vec<RunSpec>>) -> usize {
    calls.lock().unwrap().iter().filter(|c| c.program == "cargo").count()
}

#[test]
fn a_script_blocked_by_anothers_file_waits_then_runs_once_it_changes() {
    let s = scratch("blk_wait");
    let (r, calls, broken) = broken_runner(&s);
    claim(&r, "DEV", "crates/a");
    let t = submit(&r, "FAY", &["shaders"], None);
    drain(&r);
    let c = calls.lock().unwrap()[0].clone();
    assert_eq!(c.args, ["test", "--no-run", "--lib", "--message-format=json", "-p", "b"]);
    assert!(c.env.contains(&("CARGO_BUILD_JOBS".into(), "4".into())), "the script's own environment");
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Queued, "never failed for another's file");
    assert_eq!(scripts_run(&calls), 0, "the script waits too");
    let w = j.waiting.clone().unwrap();
    assert!(w.starts_with("waiting on DEV: crates/a/src/lib.rs:3 (its build fails there"), "{w}");
    assert!(j.notes.iter().any(|n| n.contains("failed only in other agents' files")), "{:?}", j.notes);
    let told = limits::notices_for(&r.store, "DEV");
    assert!(told.contains(&format!("crates/a/src/lib.rs:3 (yours) breaks {t} FAY's shaders: error[E0425]")), "{told}");

    drain(&r);
    assert_eq!(builds(&calls), 1, "nothing changed: not built again");
    assert!(limits::notices_for(&r.store, "DEV").is_empty(), "told once a file");

    broken.store(false, Ordering::Relaxed);
    fs::write(s.root.join("crates/a/src/lib.rs"), "pub fn a() { let x = 1; }\n").unwrap();
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Passed, "{:?}", j.notes);
    assert_eq!(scripts_run(&calls), 1);
    assert!(j.notes.iter().any(|n| n.contains("crates/a/src/lib.rs changed") && n.contains("tried again")));
    assert!(j.notes.iter().any(|n| n.starts_with("built before the script ran: cargo test --no-run --lib")));
    assert!(j.blocked.is_none());
}

#[test]
fn the_claimer_saying_ready_lets_a_blocked_job_try_again() {
    let s = scratch("blk_ready");
    let (r, calls, broken) = broken_runner(&s);
    claim(&r, "DEV", "crates/a");
    let t = submit(&r, "FAY", &["shaders"], None);
    drain(&r);
    assert_eq!(job(&r, &t).status, Status::Queued);
    broken.store(false, Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(20));
    agentq::cli::claims::ready(&r.store, &s.root, vec!["--agent".into(), "DEV".into()], true).unwrap();
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Passed);
    assert!(j.notes.iter().any(|n| n == "DEV said ready: tried again"), "{:?}", j.notes);
    assert_eq!(scripts_run(&calls), 1);
}

#[test]
fn a_script_broken_by_its_own_or_an_unclaimed_file_fails_with_the_errors_placed() {
    let s = scratch("blk_own");
    let (r, calls, _) = broken_runner(&s);
    let unclaimed = submit(&r, "FAY", &["shaders"], None);
    drain(&r);
    let j = job(&r, &unclaimed);
    assert_eq!((j.status, j.exit.as_deref()), (Status::Failed, Some("101")));
    assert!(
        j.notes.iter().any(|n| n.starts_with("failed to compile: crates/a/src/lib.rs:3 (unclaimed): error[E0425]")),
        "{:?}",
        j.notes
    );
    claim(&r, "FAY", "crates/a");
    let own = submit(&r, "FAY", &["shaders"], None);
    drain(&r);
    let j = job(&r, &own);
    assert_eq!(j.status, Status::Failed);
    assert!(j.notes.iter().any(|n| n.contains("crates/a/src/lib.rs:3 (claimed by FAY)")), "{:?}", j.notes);
    assert!(j.notes.iter().any(|n| n == "the errors are in files claimed by FAY"));
    assert!(j.notes.iter().any(|n| n == "the script did not run"));
    assert_eq!(scripts_run(&calls), 0);
    let log = fs::read_to_string(r.store.results(&own).join("log")).unwrap();
    assert!(log.contains("the script's build first: cargo test --no-run --lib --message-format=json -p b"), "{log}");
    assert!(log.contains("--> crates/a/src/lib.rs:3:5"), "rustc's own words in the log: {log}");
}

#[test]
fn a_blocked_job_is_told_after_a_while_and_failed_at_the_limit() {
    let s = scratch("blk_limit");
    let (r, _, _) = broken_runner(&s);
    claim(&r, "DEV", "crates/a");
    let t = submit(&r, "FAY", &["shaders"], None);
    drain(&r);
    limits::notices_for(&r.store, "DEV");
    let since = job(&r, &t).blocked.unwrap().since;
    let lim = r.rules.limits.clone();
    r.watch_blocked(since + lim.blocked_tell_s as f64 - 1.0);
    assert!(limits::notices_for(&r.store, "owner").is_empty());
    r.watch_blocked(since + lim.blocked_tell_s as f64 + 1.0);
    let owner = limits::notices_for(&r.store, "owner");
    assert!(owner.contains(&format!("{t} FAY shaders has waited 15m01s on DEV: crates/a/src/lib.rs:3")), "{owner}");
    assert!(limits::notices_for(&r.store, "DEV").contains("still break its build"));
    r.watch_blocked(since + lim.blocked_tell_s as f64 + 2.0);
    assert!(limits::notices_for(&r.store, "owner").is_empty(), "told once");
    assert_eq!(job(&r, &t).status, Status::Queued);
    r.watch_blocked(since + lim.blocked_max_s as f64 + 1.0);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Failed);
    assert!(
        j.exit.as_deref().unwrap().starts_with("not run: waited 1h00m on DEV: crates/a/src/lib.rs:3"),
        "{:?}",
        j.exit
    );
    assert!(j.notes.iter().any(|n| n.starts_with("failed to compile: crates/a/src/lib.rs:3 (claimed by DEV)")));
    assert!(limits::notices_for(&r.store, "FAY").contains("failed"));
}

#[test]
fn the_board_names_the_file_breaking_others_jobs() {
    let s = scratch("blk_board");
    let (r, _, _) = broken_runner(&s);
    claim(&r, "DEV", "crates/a");
    let t1 = submit(&r, "FAY", &["shaders"], None);
    let t2 = submit(&r, "GUS", &["shaders"], None);
    drain(&r);
    let board = agentq::board::render(&r.store, &r.rules, &[], now());
    assert!(board.contains("breaking others' jobs (they wait for a change there or `agentq ready`):"), "{board}");
    assert!(board.contains(&format!("  DEV    crates/a/src/lib.rs:3 holds {t1} FAY, {t2} GUS for ")), "{board}");
    assert!(board.contains(": error[E0425]: cannot find value `x` in this scope"), "{board}");
    assert!(board.contains("waiting on DEV: crates/a/src/lib.rs:3"), "each job's own line: {board}");
}

#[test]
fn an_unready_source_holds_a_script_that_compiles_it() {
    let s = scratch("blk_unready");
    let (r, calls, _) = broken_runner(&s);
    let mut c = Claims::load(&r.store);
    c.claim("DEV", &["crates/a/src/lib.rs".into()], now());
    c.set_ready("DEV", &[], false);
    c.save(&r.store).unwrap();
    let t = submit(&r, "FAY", &["shaders"], None);
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Queued);
    assert!(j.waiting.unwrap().contains("DEV (crates/a/src/lib.rs unready)"));
    assert_eq!(builds(&calls), 0, "held before any build");
}
