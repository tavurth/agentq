//! A project's own program as a kind's handler: a script kind on a built
//! binary, told its job in its environment and writing its own notes; a
//! kind held under any hold unless a flag says otherwise; the owner's
//! switches that jobs read.

mod common;

use std::fs;

use agentq::config::Rules;
use agentq::exec::{Exit, RunSpec};
use agentq::job::Status;
use agentq::owner::approver::Verdict;
use agentq::store::{now, Hold};
use common::*;

const CONFIG: &str = r#"
[lanes.build]
[lanes.light]

[hold]
lanes = ["build"]

[cargo]
lane = "build"

[owner]
approver = "none"
gated = ["switch share on"]

[switches.share]
about = "let jobs ask the running game"

[kinds.ask]
mode = "script"
command = ["{binary}", "--seat", "admin", "{args}"]
binary = { package = "a", bin = "asker" }
binary_needs = "any"
also_binaries = [{ package = "b", bin = "game", release = true }]
hold_unless = ["--data"]
lane = "light"
"#;

fn rules() -> Rules {
    Rules::parse(CONFIG, "test").unwrap()
}

fn env_of<'a>(spec: &'a RunSpec, name: &str) -> Option<&'a str> {
    spec.env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn built(s: &Scratch, path: &str) {
    let p = s.root.join(path);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, "").unwrap();
}

#[test]
fn a_script_on_a_binary_is_told_its_job_and_its_notes_are_kept() {
    let s = scratch("hooks_env");
    built(&s, "target/debug/asker");
    let behaviour = Box::new(|spec: &RunSpec| {
        let results = env_of(spec, "AGENTQ_JOB_RESULTS").unwrap();
        fs::write(format!("{results}/notes"), "answered by the game\n\n").unwrap();
        Exit::Code(0)
    });
    let (r, calls) = runner(&s, rules(), behaviour);
    let t = submit(&r, "ADA", &["ask", "trees.near"], Some("crates=b"));
    drain(&r);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "built already: no build, one run");
    let spec = &calls[0];
    assert!(spec.program.ends_with("target/debug/asker"), "{}", spec.program);
    assert_eq!(spec.args, ["--seat", "admin", "trees.near"]);
    assert_eq!(env_of(spec, "AGENTQ_JOB_TICKET"), Some(t.as_str()));
    assert_eq!(env_of(spec, "AGENTQ_JOB_AGENT"), Some("ADA"));
    assert_eq!(env_of(spec, "AGENTQ_JOB_NEEDS"), Some("crates=b"));
    assert_eq!(env_of(spec, "AGENTQ_JOB_HOLD"), None);
    assert_eq!(env_of(spec, "AGENTQ_JOB_ALSO_0"), Some("target/release/game"));
    assert!(env_of(spec, "AGENTQ_JOB_ALSO_0_COVERS").unwrap().starts_with("no: "), "the game is not built");
    assert_eq!(env_of(spec, "AGENTQ_SWITCH_SHARE"), Some("off"));
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Passed);
    assert!(j.notes.iter().any(|n| n == "answered by the game"), "{:?}", j.notes);
}

#[test]
fn a_script_on_an_unbuilt_binary_builds_it_first() {
    let s = scratch("hooks_build");
    let (r, calls) = runner(&s, rules(), Box::new(|_| Exit::Code(0)));
    submit(&r, "ADA", &["ask", "whoami"], None);
    r.tick("build");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].program, "cargo");
    assert!(calls[0].args.windows(2).any(|w| w == ["--bin", "asker"]), "{:?}", calls[0].args);
}

#[test]
fn a_kind_with_hold_unless_waits_under_any_hold_without_its_flag() {
    let s = scratch("hooks_hold");
    built(&s, "target/debug/asker");
    let (r, _) = runner(&s, rules(), Box::new(|_| Exit::Code(0)));
    r.store.set_hold(Some(&Hold { reason: "measuring".into(), by: "owner".into(), since: now() })).unwrap();
    let shared = submit(&r, "ADA", &["ask", "whoami"], None);
    let own = submit(&r, "ADA", &["ask", "--data", "/tmp/w", "whoami"], None);
    drain(&r);
    assert_eq!(job(&r, &own).status, Status::Passed, "the light lane is not held, and it has --data");
    let waiting = job(&r, &shared);
    assert_eq!(waiting.status, Status::Queued);
    assert_eq!(waiting.waiting.as_deref(), Some("held: measuring (it runs under a hold only with --data)"));
}

#[test]
fn a_switch_is_set_through_the_gate_and_told_to_jobs_and_the_board() {
    let s = scratch("hooks_switch");
    let (r, _) = runner(&s, rules(), Box::new(|_| Exit::Code(0)));
    let (approver, asked) = stub(true, Verdict::Approved);
    let gate = gate(&r, approver);
    let words = |w: &[&str]| w.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let out = agentq::switch::command(&r.store, &r.rules, &gate, words(&["share", "on"]), now()).unwrap();
    assert!(out.contains("switch share on"), "{out}");
    assert_eq!(asked.lock().unwrap().len(), 1, "on is gated");
    let env = agentq::switch::env(&r.store, &r.rules);
    assert_eq!(env, [("AGENTQ_SWITCH_SHARE".to_string(), "on".to_string())]);
    let board = agentq::switch::board_lines(&r.store, &r.rules, now());
    assert!(board[0].starts_with("switch share: on since"), "{board:?}");
    agentq::switch::command(&r.store, &r.rules, &gate, words(&["share", "off"]), now()).unwrap();
    assert_eq!(asked.lock().unwrap().len(), 1, "off is not gated here");
    assert!(agentq::switch::board_lines(&r.store, &r.rules, now()).is_empty());
    let err = agentq::switch::command(&r.store, &r.rules, &gate, words(&["lights", "on"]), now()).unwrap_err();
    assert!(err.contains("no switch \"lights\""), "{err}");
}

#[test]
fn a_switch_name_is_checked_and_a_scripts_binary_wants_cargo() {
    let bad = CONFIG.replace("[switches.share]", "[switches.Share]");
    assert!(Rules::parse(&bad, "t").unwrap_err().contains("switches.Share"));
    let no_cargo = CONFIG.replace("[cargo]\nlane = \"build\"\n", "");
    assert!(Rules::parse(&no_cargo, "t").unwrap_err().contains("a binary wants a [cargo] section"));
}
