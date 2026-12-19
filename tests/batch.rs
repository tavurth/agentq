//! A binary built for a job checked again as it is about to run; a bare
//! `build` of a known binary recorded; queued shot asks run together in
//! one process and split back to each requester.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use agentq::claims::Claims;
use agentq::config::{BatchRule, Rules};
use agentq::exec::{Exit, RunSpec};
use agentq::fingerprint;
use agentq::job::Status;
use agentq::runner::batch::{asks_file, pngs_named, split, Section};
use agentq::store::now;
use common::*;

fn batch_rules() -> Rules {
    let mut r = test_rules();
    let rule =
        BatchRule { flag: "--batch".into(), max: 3, require: vec!["--quick".into()], forbid: vec!["--live".into()] };
    r.kinds.get_mut("shot").unwrap().batch = Some(rule);
    r
}

/// Writes a fake binary and its dep-info as cargo would, for `--bin` names.
fn fake_build(root: &Path, spec: &RunSpec) -> Exit {
    let mut lines = Vec::new();
    for (i, a) in spec.args.iter().enumerate() {
        if a != "--bin" {
            continue;
        }
        let (pkg, bin) = (&spec.args[i - 1], &spec.args[i + 1]);
        let dir = root.join("target/debug");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(bin), "binary").unwrap();
        let src = root.join("crates/c/src/lib.rs").display().to_string();
        fs::write(dir.join(format!("{bin}.d")), format!("{}: {src}\n", dir.join(bin).display())).unwrap();
        lines.push(artifact(root, pkg, "bin", bin, false, Some(&dir.join(bin).display().to_string())));
    }
    fs::write(spec.stdout.as_ref().unwrap(), lines.join("\n")).unwrap();
    Exit::Code(0)
}

fn out_of(args: &[String]) -> Option<&String> {
    args.iter().position(|a| a == "--out").and_then(|i| args.get(i + 1))
}

/// A fake shot tool: a single ask writes `shot.png` under its `--out`; a batch
/// does each ask between markers, failing those named `bad` and stopping
/// dead (signal 9) at one named `crash`.
fn shot_tool(root: PathBuf) -> Behaviour {
    Box::new(move |spec: &RunSpec| {
        if spec.program == "cargo" {
            return fake_build(&root, spec);
        }
        let shot = |args: &[String]| {
            let out = root.join(out_of(args).unwrap());
            fs::create_dir_all(&out).unwrap();
            fs::write(out.join("shot.png"), "png").unwrap();
            out.join("shot.png")
        };
        if spec.args.first().map(String::as_str) != Some("--batch") {
            shot(&spec.args);
            return Exit::Code(0);
        }
        let file = fs::read_to_string(&spec.args[1]).unwrap();
        for (k, line) in file.lines().enumerate() {
            let args: Vec<String> = line.split('\t').map(String::from).collect();
            append(&spec.log, &format!("== ask {}: start\n", k + 1));
            if args.contains(&"crash".to_string()) {
                append(&spec.log, "drawing...\n");
                return Exit::Signal(9);
            }
            let failed = args.contains(&"bad".to_string());
            if !failed {
                append(&spec.log, &format!("{} (written)\n", shot(&args).display()));
            }
            append(&spec.log, &format!("== ask {}: exit {}\n", k + 1, i32::from(failed)));
        }
        Exit::Code(0)
    })
}

fn set_mtime(path: &Path, at: SystemTime) {
    fs::File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
}

fn cargo_calls(calls: &std::sync::Mutex<Vec<RunSpec>>) -> usize {
    calls.lock().unwrap().iter().filter(|c| c.program == "cargo").count()
}

#[test]
fn a_binary_replaced_after_its_build_is_checked_again_before_it_runs() {
    let s = scratch("recheck");
    let (r, calls) = runner(&s, test_rules(), shot_tool(s.root.clone()));
    let t = submit(&r, "A", &["shot", "x", "--out", "target/a"], None);
    assert!(r.tick("build"), "its build");
    let j = job(&r, &t);
    assert!(j.rebuilt && j.built_in.is_some(), "{j:?}");
    // Rebuilt by someone else while it waited for its lane.
    set_mtime(&s.root.join("target/debug/shot"), SystemTime::now() + Duration::from_secs(30));
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Passed, "{:?}", j.notes);
    assert!(j.rechecked);
    assert!(
        j.notes.iter().any(|n| n.contains("rebuilt outside the queue") && n.contains("sent back")),
        "{:?}",
        j.notes
    );
    assert_eq!(cargo_calls(&calls), 2, "built again for it");
}

#[test]
fn a_build_that_saw_its_sources_move_is_checked_again_once() {
    let s = scratch("uncertain");
    let (r, calls) = runner(&s, test_rules(), shot_tool(s.root.clone()));
    let t = submit(&r, "A", &["shot", "x", "--out", "target/a"], None);
    assert!(r.tick("build"));
    let path = "target/debug/shot";
    let mut rec = fingerprint::records(&r.store).remove(path).unwrap();
    rec.fingerprint = format!("uncertain-{}", rec.fingerprint);
    fingerprint::save_record(&r.store, path, rec).unwrap();
    drain(&r);
    let j = job(&r, &t);
    assert_eq!(j.status, Status::Passed, "{:?}", j.notes);
    assert!(j.notes.iter().any(|n| n.contains("files changed while")), "{:?}", j.notes);
    assert_eq!(cargo_calls(&calls), 2);
    // Sent back once already: it runs on what it has, and says so.
    assert!(!agentq::runner::job::send_back(&r, &t, "moved again"));
    assert!(job(&r, &t).notes.iter().any(|n| n.contains("already sent back once")));
}

#[test]
fn a_bare_build_of_a_known_binary_is_recorded_and_the_run_after_it_builds_nothing() {
    let s = scratch("barebuild");
    let (r, calls) = runner(&s, test_rules(), shot_tool(s.root.clone()));
    let b = submit(&r, "A", &["build", "-p", "c", "--bin", "shot"], None);
    drain(&r);
    let jb = job(&r, &b);
    assert_eq!(jb.status, Status::Passed);
    assert!(jb.notes.iter().any(|n| n.contains("target/debug/shot recorded")), "{:?}", jb.notes);
    let t = submit(&r, "A", &["shot", "x", "--out", "target/a"], None);
    drain(&r);
    let j = job(&r, &t);
    assert_eq!((j.status, j.rebuilt), (Status::Passed, false), "{:?}", j.notes);
    assert_eq!(cargo_calls(&calls), 1);
}

#[test]
fn queued_shot_asks_share_one_process_and_each_gets_its_own_result() {
    let s = scratch("batchrun");
    let (r, calls) = runner(&s, batch_rules(), shot_tool(s.root.clone()));
    let a = submit(&r, "A", &["shot", "x", "--quick", "--out", "target/a"], None);
    let b = submit(&r, "B", &["shot", "y", "bad", "--quick", "--out", "target/b"], None);
    let c = submit(&r, "C", &["shot", "z", "--quick", "--out", "target/c"], None);
    let d = submit(&r, "D", &["shot", "w", "--out", "target/d"], None);
    let e = submit(&r, "E", &["shot", "v", "--quick", "--out", "target/e"], None);
    drain(&r);
    let runs: Vec<RunSpec> = calls.lock().unwrap().iter().filter(|c| c.program != "cargo").cloned().collect();
    assert_eq!(cargo_calls(&calls), 1, "one build for all five");
    let batches: Vec<&RunSpec> = runs.iter().filter(|c| c.args.first().is_some_and(|a| a == "--batch")).collect();
    assert_eq!(batches.len(), 1, "max 3: a, b, c together; d not quick; e alone after");
    assert_eq!(fs::read_to_string(&batches[0].args[1]).unwrap().lines().count(), 3);
    assert_eq!(runs.len(), 3, "the batch, d alone, e alone");
    for (t, out, status) in
        [(&a, "target/a", Status::Passed), (&b, "", Status::Failed), (&c, "target/c", Status::Passed)]
    {
        let j = job(&r, t);
        assert_eq!(j.status, status, "{t}: {:?}", j.notes);
        assert!(j.notes.iter().any(|n| n.contains("of 3 in one")), "{:?}", j.notes);
        let log = fs::read_to_string(r.store.results(t).join("log")).unwrap();
        assert_eq!(log.matches(": start").count(), 1, "{t} sees only its own ask: {log}");
        assert!(log.find("== process exit").unwrap() > log.find(": start").unwrap(), "{log}");
        match out.is_empty() {
            true => assert!(j.pngs.is_empty()),
            false => assert!(j.pngs.len() == 1 && j.pngs[0].ends_with(&format!("png/{out}/shot.png")), "{:?}", j.pngs),
        }
    }
    assert_eq!(job(&r, &d).status, Status::Passed);
    assert_eq!(job(&r, &e).status, Status::Passed);
}

#[test]
fn asks_a_dead_process_never_reached_run_again_alone() {
    let s = scratch("batchcrash");
    let (r, _) = runner(&s, batch_rules(), shot_tool(s.root.clone()));
    let a = submit(&r, "A", &["shot", "x", "--quick", "--out", "target/a"], None);
    let b = submit(&r, "B", &["shot", "crash", "--quick", "--out", "target/b"], None);
    let c = submit(&r, "C", &["shot", "z", "--quick", "--out", "target/c"], None);
    drain(&r);
    assert_eq!(job(&r, &a).status, Status::Passed);
    let jb = job(&r, &b);
    assert_eq!((jb.status, jb.exit.as_deref()), (Status::Failed, Some("signal 9")));
    let jc = job(&r, &c);
    assert_eq!(jc.status, Status::Passed, "{:?}", jc.notes);
    assert!(jc.solo && jc.notes.iter().any(|n| n.contains("queued again to run alone")), "{:?}", jc.notes);
}

#[test]
fn an_agent_with_unready_data_never_shares_a_process_with_another() {
    let s = scratch("batchgate");
    let (r, calls) = runner(&s, batch_rules(), shot_tool(s.root.clone()));
    let mut cl = Claims::load(&r.store);
    cl.claim("A", &["crates/c/data/styles.toml".into()], now());
    cl.set_ready("A", &["crates/c/data/styles.toml".into()], false);
    cl.save(&r.store).unwrap();
    let a = submit(&r, "A", &["shot", "x", "--quick", "--out", "target/a"], None);
    let b = submit(&r, "B", &["shot", "y", "--quick", "--out", "target/b"], None);
    drain(&r);
    assert_eq!(job(&r, &a).status, Status::Passed, "its own unready file never holds its own run");
    assert_eq!(job(&r, &b).status, Status::Queued, "A's unready data holds B's run");
    assert!(calls.lock().unwrap().iter().all(|c| c.args.first().is_none_or(|a| a != "--batch")));
}

#[test]
fn the_log_splits_by_markers_and_each_ask_keeps_its_pngs() {
    let s = scratch("split");
    assert_eq!(asks_file(&[vec!["x".into(), "--out".into(), "a b".into()], vec!["y".into()]]), "x\t--out\ta b\ny\n");
    let log = "== batch b1\nloading\n== ask 1: start\nt/a/1.png (written)\n== ask 1: exit 0\nbetween\n== ask 2: start\nboom\n";
    let (shared, sections) = split(log, 3);
    assert_eq!(shared, "== batch b1\nloading\nbetween\n");
    assert_eq!(
        sections[0],
        Section {
            text: "== ask 1: start\nt/a/1.png (written)\n== ask 1: exit 0\n".into(),
            started: true,
            exit: Some(0)
        }
    );
    assert_eq!((sections[1].started, sections[1].exit, sections[1].text.contains("boom")), (true, None, true));
    assert_eq!(sections[2], Section::default());
    let (_, odd) = split("== ask 9: start\n== ask 1: exit x\n", 1);
    assert_eq!(odd[0].exit, Some(1), "an exit with no code is a failure");
    fs::create_dir_all(s.root.join("t/a")).unwrap();
    fs::write(s.root.join("t/a/1.png"), "png").unwrap();
    let abs = s.root.join("t/a/1.png").display().to_string();
    let found = pngs_named(&format!("t/a/1.png (written)\n{abs}\nt/a/missing.png\n"), &s.root);
    assert_eq!(found, vec![s.root.join("t/a/1.png")]);
}
