//! Requesters' test binaries side by side, at most `runner.test_slots` at
//! once, and one at a time while a timed job runs.

mod common;

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agentq::exec::{Exit, RunSpec};
use agentq::job::Status;
use agentq::runner::slots::{allowed, in_slots};
use common::*;

/// Runs `f` on 12 items with `n` slots: how many ran, and the most at once.
fn busiest(n: usize) -> (usize, usize) {
    let (now, most, ran) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    in_slots((0..12).collect(), n, |_: i32| {
        let at = now.fetch_add(1, Ordering::SeqCst) + 1;
        most.fetch_max(at, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(15));
        now.fetch_sub(1, Ordering::SeqCst);
        ran.fetch_add(1, Ordering::SeqCst);
    });
    (ran.into_inner(), most.into_inner())
}

#[test]
fn every_item_runs_once_and_never_more_than_the_slots_at_once() {
    assert_eq!(busiest(1), (12, 1));
    let (ran, most) = busiest(3);
    assert_eq!(ran, 12);
    assert!((2..=3).contains(&most), "{most}");
    assert_eq!(busiest(0), (12, 1), "no slots is one");
    in_slots(Vec::<i32>::new(), 4, |_| panic!("nothing to run"));
}

#[test]
fn a_running_timed_job_leaves_one_slot() {
    let s = scratch("slotstimed");
    let mut rules = test_rules();
    rules.runner.test_slots = 3;
    let (r, _) = runner(&s, rules, Box::new(|_| Exit::Code(0)));
    let t = submit(&r, "A", &["app", "--workdir", "target/agents/A/run", "--timed"], None);
    let untimed = submit(&r, "B", &["app", "--workdir", "target/agents/B/run"], None);
    assert_eq!(allowed(&r.rules, &r.store.jobs()), 3, "queued timed jobs do not count");
    r.store.update(&untimed, |j| j.status = Status::Running).unwrap();
    assert_eq!(allowed(&r.rules, &r.store.jobs()), 3);
    r.store.update(&t, |j| j.status = Status::Running).unwrap();
    assert_eq!(allowed(&r.rules, &r.store.jobs()), 1);
}

#[test]
fn two_requesters_test_binaries_run_at_once_each_with_its_own_log_and_exit() {
    let s = scratch("slotsrun");
    let mut rules = test_rules();
    rules.runner.test_slots = 2;
    let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (n2, m2, root) = (now.clone(), most.clone(), s.root.clone());
    let behaviour: Behaviour = Box::new(move |spec: &RunSpec| {
        if spec.program == "cargo" {
            let a = artifact(&root, "a", "lib", "a", true, Some("/bin/a-test"));
            let b = artifact(&root, "b", "lib", "b", true, Some("/bin/b-test"));
            fs::write(spec.stdout.as_ref().unwrap(), format!("{a}\n{b}")).unwrap();
            return Exit::Code(0);
        }
        let at = n2.fetch_add(1, Ordering::SeqCst) + 1;
        m2.fetch_max(at, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        n2.fetch_sub(1, Ordering::SeqCst);
        append(&spec.log, &format!("ran {}\n", spec.program));
        if spec.program == "/bin/b-test" {
            Exit::Code(101)
        } else {
            Exit::Code(0)
        }
    });
    let (r, _) = runner(&s, rules, behaviour);
    let ta = submit(&r, "A", &["test", "-p", "a"], None);
    let tb = submit(&r, "B", &["test", "-p", "b"], None);
    drain(&r);
    assert_eq!(most.load(Ordering::SeqCst), 2, "both requesters' binaries at once");
    let (ja, jb) = (job(&r, &ta), job(&r, &tb));
    assert_eq!((ja.status, jb.status, jb.code), (Status::Passed, Status::Failed, Some(101)));
    let la = fs::read_to_string(ja.log.unwrap()).unwrap();
    assert!(la.contains("ran /bin/a-test") && !la.contains("b-test"), "{la}");
    assert!(ja.notes.iter().any(|n| n.contains("2 at a time")), "{:?}", ja.notes);
}
