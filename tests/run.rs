//! The runner with a fake cargo: merged tests with each requester's own
//! result, compile errors put to their claimer, a merged build failed
//! elsewhere sending its innocent requesters round alone, cancel, recover.

mod common;

use std::fs;

use agentq::claims::Claims;
use agentq::exec::{Exit, RunSpec};
use agentq::job::Status;
use agentq::store::now;
use common::*;

/// A fake cargo test --no-run that builds a's and b's test binaries; the
/// binaries pass for a and fail for b.
fn tests_behaviour(root: std::path::PathBuf, errors: Vec<String>) -> Behaviour {
    Box::new(move |spec: &RunSpec| {
        if spec.program == "cargo" {
            append(&spec.log, "   Compiling a\n   Compiling b\n");
            let mut lines = errors.clone();
            if errors.is_empty() {
                lines.push(artifact(&root, "a", "lib", "a", true, Some("/bin/a-test")));
                lines.push(artifact(&root, "b", "lib", "b", true, Some("/bin/b-test")));
                lines.push(artifact(&root, "b", "test", "more", true, Some("/bin/b-more")));
            } else {
                lines.push(artifact(&root, "a", "lib", "a", true, Some("/bin/a-test")));
            }
            fs::write(spec.stdout.as_ref().unwrap(), lines.join("\n")).unwrap();
            return if errors.is_empty() { Exit::Code(0) } else { Exit::Code(101) };
        }
        append(&spec.log, &format!("running {} with {:?}\n", spec.program, spec.args));
        match spec.program.as_str() {
            "/bin/b-more" => Exit::Code(101),
            _ => Exit::Code(0),
        }
    })
}

#[test]
fn a_merged_test_batch_gives_each_requester_its_own_log_and_exit() {
    let s = scratch("mergedrun");
    let (r, calls) = runner(&s, test_rules(), tests_behaviour(s.root.clone(), vec![]));
    let t1 = submit(&r, "FAY", &["test", "-p", "a", "--", "density"], None);
    let t2 = submit(&r, "DEV", &["test", "-p", "b"], None);
    drain(&r);
    let calls = calls.lock().unwrap();
    let cargo: Vec<&RunSpec> = calls.iter().filter(|c| c.program == "cargo").collect();
    assert_eq!(cargo.len(), 1, "one cargo for both");
    assert_eq!(cargo[0].args, ["test", "--no-run", "--message-format=json", "-p", "a", "-p", "b"]);
    assert!(cargo[0].env.contains(&("CARGO_BUILD_JOBS".into(), "4".into())));
    let a_run = calls.iter().find(|c| c.program == "/bin/a-test").unwrap();
    assert_eq!(a_run.args, ["density"], "the filter goes to a's binaries only");
    assert!(a_run.cwd.ends_with("crates/a"));
    assert!(calls.iter().find(|c| c.program == "/bin/b-test").unwrap().args.is_empty());
    let (j1, j2) = (job(&r, &t1), job(&r, &t2));
    assert_eq!((j1.status, j1.code), (Status::Passed, Some(0)));
    assert_eq!((j2.status, j2.code), (Status::Failed, Some(101)));
    let l1 = fs::read_to_string(j1.log.unwrap()).unwrap();
    let l2 = fs::read_to_string(j2.log.unwrap()).unwrap();
    assert!(l1.contains("Compiling a") && l1.contains("a-test") && !l1.contains("b-more"), "{l1}");
    assert!(l2.contains("b-test") && l2.contains("b-more") && l2.contains("== exit: 101"), "{l2}");
    assert!(j1.notes.iter().any(|n| n.contains("merged with")), "{:?}", j1.notes);
    assert_eq!(r.store.timings().len(), 2, "both timed");
}

#[test]
fn compile_errors_go_to_the_claimer_and_innocent_requesters_build_again_alone() {
    let s = scratch("attrib");
    let err = error(&s.root, "b", "crates/b/src/lib.rs", 12);
    let (r, calls) = runner(&s, test_rules(), tests_behaviour(s.root.clone(), vec![err]));
    {
        let mut c = Claims::load(&r.store);
        c.claim("DEV", &["crates/b/src".into()], now());
        c.set_ready("DEV", &[], true);
        c.save(&r.store).unwrap();
    }
    let t1 = submit(&r, "FAY", &["test", "-p", "a"], None);
    let t2 = submit(&r, "GUS", &["test", "-p", "b"], None);
    assert!(r.tick("build"));
    let (j1, j2) = (job(&r, &t1), job(&r, &t2));
    assert_eq!(j2.status, Status::Failed);
    assert!(
        j2.notes.iter().any(|n| n.starts_with("failed to compile: crates/b/src/lib.rs:12 (claimed by DEV)")),
        "{:?}",
        j2.notes
    );
    assert!(j2.notes.iter().any(|n| n.contains("claimed by DEV")));
    assert_eq!((j1.status, j1.solo), (Status::Queued, true), "a compiles none of b: round again alone");
    assert!(j1.notes.iter().any(|n| n.contains("outside your crates")));
    assert!(r.tick("build"));
    let cargo: Vec<Vec<String>> =
        calls.lock().unwrap().iter().filter(|c| c.program == "cargo").map(|c| c.args.clone()).collect();
    assert_eq!(cargo[1], ["test", "--no-run", "--message-format=json", "-p", "a"]);
    let j1 = job(&r, &t1);
    assert_eq!(j1.status, Status::Failed, "the fake build fails again; alone its exit is its own");
}

#[test]
fn a_request_cargo_cannot_merge_runs_as_typed_and_its_errors_are_read_from_the_log() {
    let s = scratch("astyped");
    let root = s.root.clone();
    let (r, calls) = runner(
        &s,
        test_rules(),
        Box::new(move |spec: &RunSpec| {
            append(
                &spec.log,
                &format!("error[E0308]: mismatched types\n  --> {}/crates/c/src/lib.rs:7:9\n", root.display()),
            );
            Exit::Code(101)
        }),
    );
    let t = submit(&r, "XX", &["check", "--workspace"], None);
    drain(&r);
    assert_eq!(calls.lock().unwrap()[0].args, ["check", "--workspace"]);
    let j = job(&r, &t);
    assert_eq!((j.status, j.exit.as_deref()), (Status::Failed, Some("101")));
    assert!(
        j.notes.iter().any(|n| n.starts_with("failed to compile: crates/c/src/lib.rs:7 (unclaimed)")),
        "{:?}",
        j.notes
    );
}

#[test]
fn a_queued_job_cancels_at_once_and_a_dead_runners_jobs_go_round_again() {
    let s = scratch("cancel");
    let (r, calls) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let t1 = submit(&r, "A", &["check", "-p", "a"], None);
    agentq::cli::cancel(&r.store, &t1).unwrap();
    assert_eq!(job(&r, &t1).status, Status::Cancelled);
    let t2 = submit(&r, "A", &["check", "-p", "b"], None);
    r.store.update(&t2, |j| j.status = Status::Building).unwrap();
    r.recover().unwrap();
    assert_eq!((job(&r, &t2).status, job(&r, &t2).attempts), (Status::Queued, 1));
    r.store.update(&t2, |j| j.status = Status::Running).unwrap();
    r.recover().unwrap();
    let j = job(&r, &t2);
    assert_eq!(j.status, Status::Failed, "max_attempts 2");
    assert!(j.exit.unwrap().starts_with("not run"));
    drain(&r);
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn a_timeout_and_a_signal_are_said_as_they_were() {
    let s = scratch("exits");
    let (r, _) = runner(
        &s,
        test_rules(),
        Box::new(
            |spec: &RunSpec| {
                if spec.args.contains(&"--quick".to_string()) {
                    Exit::Timeout(300)
                } else {
                    Exit::Signal(9)
                }
            },
        ),
    );
    let t1 = submit(&r, "A", &["checks", "--quick"], None);
    let t2 = submit(&r, "A", &["checks"], None);
    drain(&r);
    let (j1, j2) = (job(&r, &t1), job(&r, &t2));
    assert_eq!((j1.status, j1.exit.as_deref(), j1.code), (Status::Failed, Some("timeout after 300 s (killed)"), None));
    assert_eq!((j2.exit.as_deref(), agentq::cli::exit_of(&j2)), (Some("signal 9"), 1));
}

#[test]
fn recovery_finishes_interrupted_cancellations_without_retrying() {
    let s = scratch("recover_cancel");
    let (r, calls) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    for status in [Status::Running, Status::Building, Status::Queued] {
        let t = submit(&r, "A", &["check", "-p", "a"], None);
        r.store
            .update(&t, |j| {
                j.status = status;
                j.cancel = true;
            })
            .unwrap();
        r.recover().unwrap();
        assert_eq!(job(&r, &t).status, Status::Cancelled);
    }
    assert!(r.store.unfinished().is_empty());
    assert!(calls.lock().unwrap().is_empty());
}
