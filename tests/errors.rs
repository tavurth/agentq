//! What a person or an agent sees when the queue's files or config fail:
//! one message naming what agentq was doing, the path, the error and the
//! fix, a non-zero exit, and never a panic. The runner meeting a job file
//! it cannot write carries on.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use agentq::config::Rules;
use agentq::exec::Exit;
use agentq::job::Status;
use agentq::store::Store;
use common::*;

/// Root reads and writes every file: the permission cases mean nothing then.
fn root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// `agentq ARGS` in `dir`, with no runner started and no config above it.
fn agentq(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentq"))
        .args(args)
        .current_dir(dir)
        .env("AGENTQ_NO_AUTOSTART", "1")
        .env_remove("AGENTQ_DIR")
        .env_remove("AGENTQ_CONFIG")
        .env_remove("AGENTQ_AGENT")
        .output()
        .unwrap()
}

/// Its stderr, checked to be a plain failure: exit 2 and no panic.
fn failed(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(!err.contains("panicked") && !err.contains("backtrace"), "{err}");
    assert!(!err.contains("Os {"), "the error in words, not its debug form: {err}");
    err
}

/// A folder with a config of one kind and its queue's state made.
fn project(s: &Scratch) -> std::path::PathBuf {
    fs::write(s.root.join("agentq.toml"), "[kinds.run]\nmode = \"script\"\ncommand = [\"{args}\"]\n").unwrap();
    let out = agentq(&s.root, &["claim", "--agent", "ada", "crates/a"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // As the queue names it: from the config's real path.
    s.root.canonicalize().unwrap().join(".agentq")
}

#[test]
fn a_read_only_lock_names_the_file_its_mode_and_the_fix() {
    if root() {
        return;
    }
    let s = scratch("errors_lock");
    let state = project(&s);
    chmod(&state.join("state.lock"), 0o444);
    let err = failed(&agentq(&s.root, &["claim", "--agent", "ada", "crates/b"]));
    chmod(&state.join("state.lock"), 0o644);
    assert!(err.starts_with("agentq claim: could not open the queue's state lock "), "{err}");
    assert!(err.contains(".agentq/state.lock: Permission denied (os error 13)."), "{err}");
    assert!(err.contains("You are running agentq as `"), "{err}");
    assert!(err.contains("with mode 444"), "{err}");
    assert!(err.contains(&format!("chmod -R u+w {}", state.display())), "{err}");
}

#[test]
fn a_folder_that_refuses_writes_names_the_file_and_the_folder() {
    if root() {
        return;
    }
    let s = scratch("errors_folder");
    let state = project(&s);
    chmod(&state, 0o555);
    let out = agentq(&s.root, &["release", "--agent", "ada"]);
    chmod(&state, 0o755);
    let err = failed(&out);
    assert!(err.starts_with("agentq release: could not save the claims to "), "{err}");
    assert!(err.contains("claims.json: Permission denied"), "{err}");
    assert!(err.contains(&format!("Its folder {} belongs to", state.display())), "{err}");
    assert!(err.contains("with mode 555"), "{err}");
    let left: Vec<_> =
        fs::read_dir(&state).unwrap().flatten().filter(|e| e.path().to_string_lossy().contains(".tmp")).collect();
    assert!(left.is_empty(), "no half-written copy is left: {left:?}");
}

#[test]
fn a_malformed_config_names_the_file_the_line_and_the_key() {
    let s = scratch("errors_config");
    let config = "[runner]\npoll_ms = 500\n\n[kinds.run]\nmode = \"script\"\ncommand = [\"x\"]\nestimate = 5\n";
    fs::write(s.root.join("agentq.toml"), config).unwrap();
    let err = failed(&agentq(&s.root, &["board"]));
    let path = s.root.canonicalize().unwrap().join("agentq.toml");
    assert!(
        err.starts_with(&format!("agentq: {}:7: kinds.run.estimate: unknown field `estimate`", path.display())),
        "{err}"
    );
    assert!(err.contains("\n  7 | estimate = 5"), "{err}");

    let checked = "[kinds.run]\nmode = \"script\"\ncommand = [\"x\"]\nlane = \"gpu\"\n\n[lanes.main]\n";
    let e = Rules::parse(checked, "agentq.toml").unwrap_err();
    assert!(e.starts_with("agentq.toml:1: kinds.run: no lane \"gpu\""), "{e}");
}

#[test]
fn a_state_folder_that_cannot_be_made_says_why() {
    let s = scratch("errors_missing");
    fs::write(s.root.join("blocker"), "a file, not a folder").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentq"));
    cmd.args(["board"])
        .current_dir(&s.root)
        .env("AGENTQ_NO_AUTOSTART", "1")
        .env("AGENTQ_DIR", s.root.join("blocker/q"));
    let err = failed(&cmd.output().unwrap());
    assert!(err.starts_with("agentq board: could not make the state folder "), "{err}");
    assert!(err.contains("blocker/q/jobs: Not a directory"), "{err}");
    assert!(err.contains("a file where a folder should be"), "{err}");
}

#[test]
fn a_state_folder_deleted_under_the_queue_is_said_and_made_again() {
    let s = scratch("errors_deleted");
    let store = Store::open(&s.root.join("q")).unwrap();
    fs::remove_dir_all(s.root.join("q")).unwrap();
    let job = agentq::job::Job::new("t1", "ada", "run", vec![], None, 0.0);
    let e = store.write_job(&job).unwrap_err();
    assert!(e.starts_with("could not save job t1 to "), "{e}");
    assert!(e.contains("q/jobs is missing"), "{e}");
    assert!(Store::open(&s.root.join("q")).unwrap().write_job(&job).is_ok(), "made again by the next command");
}

#[test]
fn state_that_cannot_be_read_is_never_written_over() {
    let s = scratch("errors_unreadable");
    let state = project(&s);
    fs::write(state.join("claims.json"), "{ not json").unwrap();
    let err = failed(&agentq(&s.root, &["claim", "--agent", "bo", "crates/c"]));
    assert!(err.contains("could not read the claims from "), "{err}");
    assert!(err.contains("not the JSON agentq writes"), "{err}");
    assert_eq!(fs::read_to_string(state.join("claims.json")).unwrap(), "{ not json", "left as it was");
    let board = agentq(&s.root, &["board"]);
    assert!(board.status.success(), "the board still shows, with a warning");
    assert!(String::from_utf8_lossy(&board.stderr).contains("warning: could not read the claims"));
}

#[test]
fn a_read_only_timings_file_is_an_error_naming_it() {
    if root() {
        return;
    }
    let s = scratch("errors_timings");
    let store = Store::open(&s.root.join("q")).unwrap();
    let path = s.root.join("q/durations.jsonl");
    fs::write(&path, "").unwrap();
    chmod(&path, 0o444);
    let t = agentq::store::Timing { kind: "run".into(), key: "x".into(), secs: 1.0, passed: true, at: 0.0 };
    let e = store.add_timing(&t).unwrap_err();
    chmod(&path, 0o644);
    assert!(e.starts_with("could not keep a run's time in "), "{e}");
    assert!(e.contains("with mode 444"), "{e}");
}

#[test]
fn the_runner_carries_on_past_a_job_file_it_cannot_write() {
    if root() {
        return;
    }
    let s = scratch("errors_runner");
    let (r, calls) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let t = submit(&r, "ada", &["lint"], None);
    let jobs = r.store.root.join("jobs");
    chmod(&jobs, 0o555);
    let lane = r.rules.kinds["lint"].lane().to_string();
    let did = r.tick(&lane);
    chmod(&jobs, 0o755);
    assert!(!did, "nothing started while its file could not be marked");
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(job(&r, &t).status, Status::Queued, "still queued, not lost");
    drain(&r);
    assert_eq!(job(&r, &t).status, Status::Passed, "run once the folder is writable again");
}

#[test]
fn an_agent_name_cannot_point_outside_the_state_folder() {
    // At the command line's own check:
    let mut args = vec!["--agent".to_string(), "../evil".to_string()];
    assert!(agentq::cli::agent(&mut args).is_err());
    let mut args = vec!["--agent".to_string(), "ada".to_string()];
    assert_eq!(agentq::cli::agent(&mut args).unwrap(), "ada");

    // End to end: the binary refuses the name, and nothing is touched.
    let s = scratch("errors_agent_name");
    let state = project(&s);
    let job = state.join("jobs/t1.json");
    fs::write(&job, "{}").unwrap();
    let err = failed(&agentq(&s.root, &["notices", "--agent", "../jobs/t1.json"]));
    assert!(err.contains("agent name"), "{err}");
    assert_eq!(fs::read_to_string(&job).unwrap(), "{}", "the job file is not read or deleted through a name");
    let err = failed(&agentq(&s.root, &["submit", "--agent", "../../evil", "run", "echo", "hi"]));
    assert!(err.contains("agent name"), "{err}");
    assert!(!s.root.join("evil").exists());
}
