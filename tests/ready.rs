//! Readiness: claims marked unready by hand, and the four tiers found
//! from the files (parse, quiet, unready, a real check), each holding a
//! build or run of another agent's until ready or the wait runs out.

mod common;

use std::fs;

use agentq::claims::{normalize, overlaps, rust_input, Claims, Plan};
use agentq::exec::{Exit, RunSpec};
use agentq::job::Status;
use agentq::readiness;
use agentq::store::now;
use common::*;

fn claim(r: &agentq::runner::Runner, agent: &str, path: &str, ready: bool) {
    let mut c = Claims::load(&r.store);
    c.claim(agent, &[path.to_string()], now());
    c.set_ready(agent, &[path.to_string()], ready);
    c.save(&r.store).unwrap();
}

#[test]
fn claims_overlap_by_whole_components_and_the_deepest_owns_a_file() {
    assert!(overlaps("crates/server", "crates/server/src/plots.rs"));
    assert!(!overlaps("crates/server", "crates/server_extra"));
    let mut c = Claims::default();
    c.claim("DEV", &["crates/server".into()], 0.0);
    c.claim("GUS", &["crates/server/src/plots.rs".into()], 0.0);
    assert_eq!(c.owner("crates/server/src/plots.rs"), Some("GUS"));
    assert_eq!(c.owner("crates/server/src/lib.rs"), Some("DEV"));
    assert_eq!(c.owner("crates/client/src/lib.rs"), None);
    assert_eq!(c.conflicts().len(), 1);
    assert!(c.claims.iter().all(|x| x.ready), "a claim is ready until its agent says unready");
    assert_eq!(normalize("/r/crates/a/", std::path::Path::new("/r")), "crates/a");
    assert_eq!(normalize("/r", std::path::Path::new("/r")), "");
    assert_eq!(normalize("/r2/src/x.rs", std::path::Path::new("/r")), "r2/src/x.rs", "a sibling is not under the root");
    c.release("DEV", &[]);
    assert_eq!(c.claims.len(), 1);
}

#[test]
fn a_release_of_some_paths_keeps_the_plan_and_readiness_follows_folders() {
    let mut c = Claims::default();
    c.claim("DEV", &["crates/a".into(), "crates/b/src".into()], 10.0);
    c.plans.insert("DEV".into(), Plan { what: "test a".into(), at: 100.0 });
    c.claim("DEV", &["crates/a".into()], 50.0);
    assert_eq!(c.claims.len(), 2, "claimed again, not twice");
    assert_eq!(c.claims[0].since, 50.0, "a claim made again is fresh (not stale)");
    assert_eq!(c.set_ready("DEV", &["crates/b".into()], false), 1, "a folder marks the claims under it");
    assert_eq!(c.unready().map(|x| x.path.as_str()).collect::<Vec<_>>(), ["crates/b/src"]);
    assert_eq!(c.set_ready("GUS", &[], false), 0, "nothing of another agent's");
    c.release("DEV", &["crates/a".into()]);
    assert_eq!(c.claims.len(), 1);
    assert!(c.plans.contains_key("DEV"), "a release of some paths keeps the plan");
    c.release("DEV", &[]);
    assert!(c.claims.is_empty() && c.plans.is_empty(), "a release of all drops the plan too");
}

#[test]
fn only_sources_manifests_and_folders_outside_runtime_dirs_are_build_inputs() {
    let runtime = vec!["data".to_string(), "assets".to_string()];
    assert!(rust_input("crates/a/src/lib.rs", &runtime));
    assert!(rust_input("crates/a/Cargo.toml", &runtime));
    assert!(rust_input("Cargo.lock", &runtime));
    assert!(rust_input("crates/a", &runtime), "a folder may hold sources");
    assert!(!rust_input("crates/a/data", &runtime), "a run-time folder does not");
    assert!(!rust_input("crates/a/data/trees.toml", &runtime));
    assert!(!rust_input("README.md", &runtime));
}

#[test]
fn only_faults_in_a_file_are_told_not_a_wait_for_quiet() {
    let block = |why: &str| readiness::Block { path: "a.rs".into(), owner: None, why: why.into() };
    assert!(block("does not parse: expected `;`").is_fault());
    assert!(block("brackets: `)` on line 3 closes nothing").is_fault());
    assert!(block("cargo check: error[E0425]").is_fault());
    assert!(!block("changed 3s ago, ready when quiet for 45 s").is_fault());
}

#[test]
fn an_unready_claim_holds_others_builds_until_the_wait_runs_out() {
    let s = scratch("unready");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    claim(&r, "DEV", "crates/a/src", false);
    let mine = submit(&r, "DEV", &["check", "-p", "a"], None);
    let theirs = submit(&r, "FAY", &["check", "-p", "b"], None);
    let c_only = submit(&r, "GUS", &["check", "-p", "c", "--lib"], None);
    drain(&r);
    assert_eq!(job(&r, &mine).status, Status::Passed, "an agent's own unready claim never holds its own job");
    let j = job(&r, &theirs);
    assert_eq!(j.status, Status::Queued);
    assert!(j.waiting.as_deref().unwrap().starts_with("waiting on DEV (crates/a/src unready)"), "{:?}", j.waiting);
    assert_eq!(job(&r, &c_only).status, Status::Queued, "c builds a too");
    r.store.update(&theirs, |j| j.submitted -= 601.0).unwrap();
    drain(&r);
    let j = job(&r, &theirs);
    assert_eq!(j.status, Status::Passed);
    assert!(j.notes.iter().any(|n| n.contains("after waiting") && n.contains("DEV")), "{:?}", j.notes);
    claim(&r, "DEV", "crates/a/src", true);
    drain(&r);
    assert_eq!(job(&r, &c_only).status, Status::Passed);
}

#[test]
fn an_unready_data_file_holds_a_run_and_an_unready_source_holds_a_build() {
    let s = scratch("datarun");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    claim(&r, "DEV", "crates/a/data/styles.toml", false);
    claim(&r, "DEV", "crates/a/src/lib.rs", false);
    let build = submit(&r, "FAY", &["check", "-p", "c"], None);
    let run = submit(&r, "FAY", &["shot", "x"], Some("any"));
    fs::create_dir_all(s.root.join("target/debug")).unwrap();
    fs::write(s.root.join("target/debug/shot"), "bin").unwrap();
    drain(&r);
    assert_eq!(job(&r, &build).status, Status::Queued, "the unready source holds the build");
    let j = job(&r, &run);
    assert_eq!(j.status, Status::Queued);
    let w = j.waiting.unwrap();
    assert!(w.contains("crates/a/data/styles.toml") && !w.contains("lib.rs"), "a run reads data, not sources: {w}");
    claim(&r, "DEV", "crates/a/src/lib.rs", true);
    drain(&r);
    assert_eq!(job(&r, &build).status, Status::Passed, "the data file never holds a build");
}

#[test]
fn brackets_say_where_they_fail() {
    assert_eq!(readiness::brackets("fn f() { let a = (1 + 2); } // )"), None);
    assert!(readiness::brackets("fn f() {\n  let a = (1;\n}").unwrap().contains("line 3 closes `(` from line 2"));
    assert!(readiness::brackets("fn f() {").unwrap().contains("never closed"));
}

#[cfg(feature = "rust")]
#[test]
fn a_file_that_does_not_parse_holds_others_and_its_owner_is_told() {
    let s = scratch("tier1");
    let mut rules = test_rules();
    rules.readiness.quiet_s = 0;
    rules.cargo.as_mut().unwrap().check_before_build = false;
    let (mut r, _) = runner(&s, rules, Box::new(|_| Exit::Code(0)));
    r.changed = Box::new(|| vec!["crates/a/src/lib.rs".into()]);
    claim(&r, "DEV", "crates/a", true);
    fs::write(s.root.join("crates/a/src/lib.rs"), "pub fn a( {\n").unwrap();
    let t = submit(&r, "FAY", &["check", "-p", "b"], None);
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Queued);
    assert!(j.waiting.as_deref().unwrap().contains("DEV (crates/a/src/lib.rs: does not parse"), "{:?}", j.waiting);
    let told = readiness::take_notices(&r.store, "DEV");
    assert!(told.starts_with("crates/a/src/lib.rs: does not parse"), "{told}");
    assert_eq!(readiness::take_notices(&r.store, "DEV"), "", "read once");
    fs::write(s.root.join("crates/a/src/lib.rs"), "pub fn a() {}\n// saved again\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    drain(&r);
    assert_eq!(job(&r, &t).status, Status::Passed);
}

#[test]
fn a_file_that_parses_waits_until_quiet() {
    let s = scratch("tier2");
    let mut rules = test_rules();
    rules.cargo.as_mut().unwrap().check_before_build = false;
    let (mut r, _) = runner(&s, rules, Box::new(|_| Exit::Code(0)));
    r.changed = Box::new(|| vec!["crates/a/src/lib.rs".into()]);
    fs::write(s.root.join("crates/a/src/lib.rs"), "pub fn a() { }\n").unwrap();
    let t = submit(&r, "FAY", &["check", "-p", "b"], None);
    drain(&r);
    let w = job(&r, &t).waiting.unwrap();
    assert!(w.contains("unclaimed (crates/a/src/lib.rs: changed 0s ago, ready when quiet for 45 s)"), "{w}");
}

#[test]
fn a_real_check_of_others_changed_files_holds_the_batch_once_a_state() {
    let s = scratch("tier4");
    let mut rules = test_rules();
    rules.readiness.quiet_s = 0;
    let root = s.root.clone();
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let f2 = fail.clone();
    let (mut r, calls) = runner(
        &s,
        rules,
        Box::new(move |spec: &RunSpec| {
            if spec.program == "nice" && f2.load(std::sync::atomic::Ordering::Relaxed) {
                fs::write(spec.stdout.as_ref().unwrap(), error(&root, "a", "crates/a/src/lib.rs", 3)).unwrap();
                return Exit::Code(101);
            }
            Exit::Code(0)
        }),
    );
    r.changed = Box::new(|| vec!["crates/a/src/lib.rs".into()]);
    claim(&r, "DEV", "crates/a", true);
    fs::write(s.root.join("crates/a/src/lib.rs"), "pub fn a() { x }\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    let t = submit(&r, "FAY", &["check", "-p", "b"], None);
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Queued);
    assert!(
        j.waiting.as_deref().unwrap().contains("DEV (crates/a/src/lib.rs: cargo check: error[E0425]"),
        "{:?}",
        j.waiting
    );
    let checks: Vec<RunSpec> = calls.lock().unwrap().iter().filter(|c| c.program == "nice").cloned().collect();
    assert_eq!(checks.len(), 1, "once for the state");
    assert_eq!(checks[0].args, ["-n", "10", "cargo", "check", "--keep-going", "--message-format=json", "-p", "a"]);
    assert!(checks[0].env.contains(&("CARGO_BUILD_JOBS".into(), "2".into())));
    assert!(readiness::take_notices(&r.store, "DEV").contains("cargo check"));
    fail.store(false, std::sync::atomic::Ordering::Relaxed);
    fs::write(s.root.join("crates/a/src/lib.rs"), "pub fn a() { }\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    drain(&r);
    assert_eq!(job(&r, &t).status, Status::Passed);
    assert_eq!(calls.lock().unwrap().iter().filter(|c| c.program == "nice").count(), 2, "a new state, checked again");
}

#[test]
fn brackets_ignore_strings_and_comments() {
    assert_eq!(readiness::brackets("fn f() { let s = \"{\"; }"), None);
    assert_eq!(readiness::brackets("# a comment with (\nlet x = [1, 2];"), None);
    assert_eq!(readiness::brackets("let u = \"http://example\"; // ("), None);
    assert_eq!(readiness::brackets("let c = '}';"), None);
    assert_eq!(readiness::brackets("(\n)"), None);
    assert!(readiness::brackets("let x = (1;").unwrap().contains("never closed"));
    assert!(readiness::brackets("a ) b").unwrap().contains("closes nothing"));
}

#[test]
fn brackets_ignore_block_comments() {
    assert_eq!(readiness::brackets("/* { */ let x = 1;"), None);
    assert_eq!(readiness::brackets("/*\n{\n*/ let x = [1];"), None);
    assert_eq!(readiness::brackets("let x = 1; /* }"), None, "an unclosed comment hides no brackets");
    assert!(readiness::brackets("/* ok */ let x = (1;").unwrap().contains("never closed"));
}

#[test]
fn a_configured_parser_marks_its_files_not_ready() {
    let s = scratch("ready_parser");
    let store = agentq::store::Store::open(&s.root.join("q")).unwrap();
    fs::write(s.root.join("crates/a/src/lib.py"), "BROKEN\n").unwrap();
    fs::write(s.root.join("crates/a/src/other.py"), "fine\n").unwrap();
    let mut rules = readiness::ReadyRules { quiet_s: 0, ..Default::default() }; // no quiet blocks: the faults alone
    rules.parsers.insert(
        "py".into(),
        vec!["sh".into(), "-c".into(), "! grep -q BROKEN \"$1\"".into(), "sh".into(), "{file}".into()],
    );
    let files = vec!["crates/a/src/lib.py".to_string(), "crates/a/src/other.py".to_string()];
    let blocks = readiness::assess(&store, &s.root, &files, &Claims::default(), &rules, now());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0].path, "crates/a/src/lib.py");
    assert!(blocks[0].why.starts_with("parser:"), "{}", blocks[0].why);
    assert!(blocks[0].is_fault(), "a parser fault is told to its owner");

    // A parser that cannot start lets the files through, with a warning.
    let mut rules = readiness::ReadyRules { quiet_s: 0, ..Default::default() };
    rules.parsers.insert("py".into(), vec!["no-such-parser-xyz".into()]);
    let blocks = readiness::assess(&store, &s.root, &files, &Claims::default(), &rules, now());
    assert!(blocks.is_empty(), "{blocks:?}");
}

#[test]
fn the_parsers_config_loads_from_toml() {
    let dir = std::env::temp_dir().join(format!("agentq_parsers_toml_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("agentq.toml");
    fs::write(
        &path,
        "[kinds.run]\nmode = \"script\"\ncommand = [\"{args}\"]\n\n[readiness.parsers]\npy = [\"python3\", \"-m\", \"py_compile\", \"{file}\"]\n",
    )
    .unwrap();
    let rules = agentq::config::Rules::load(&path).unwrap();
    assert_eq!(rules.readiness.parsers["py"], vec!["python3", "-m", "py_compile", "{file}"]);
    assert_eq!(rules.readiness.parser_timeout_s, 30, "the default timeout");
    let _ = fs::remove_dir_all(&dir);
}
