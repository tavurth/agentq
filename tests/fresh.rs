//! Binaries run at once when fresh enough: fingerprints from dep-info, the
//! four `--needs`, a build recorded, the untimed arguments on app runs.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use agentq::exec::{Exit, RunSpec};
use agentq::fingerprint::{self, Decision};
use agentq::job::Status;
use agentq::needs::Needs;
use common::*;

/// A fake cargo build that writes the binary and its dep-info (c's and
/// b's sources and a's include), and a fake binary that writes a PNG.
fn build_behaviour(root: PathBuf) -> Behaviour {
    Box::new(move |spec: &RunSpec| {
        if spec.program == "cargo" {
            let bins: Vec<&String> = spec.args.iter().skip_while(|a| *a != "--bin").step_by(2).skip(1).collect();
            let release = spec.args.contains(&"--release".to_string());
            let mut lines = Vec::new();
            for (i, a) in spec.args.iter().enumerate() {
                if a != "--bin" {
                    continue;
                }
                let bin = &spec.args[i + 1];
                let pkg = &spec.args[i - 1];
                let dir = root.join(if release { "target/release" } else { "target/debug" });
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(bin), "binary").unwrap();
                let srcs = ["crates/c/src/lib.rs", "crates/b/src/lib.rs", "crates/a/data/inc.txt"];
                let d: Vec<String> = srcs.iter().map(|s| root.join(s).display().to_string()).collect();
                fs::write(dir.join(format!("{bin}.d")), format!("{}: {}\n", dir.join(bin).display(), d.join(" ")))
                    .unwrap();
                lines.push(artifact(&root, pkg, "bin", bin, false, Some(&dir.join(bin).display().to_string())));
            }
            let _ = bins;
            fs::write(spec.stdout.as_ref().unwrap(), lines.join("\n")).unwrap();
            return Exit::Code(0);
        }
        if let Some(i) = spec.args.iter().position(|a| a == "--out") {
            let out = root.join(&spec.args[i + 1]);
            fs::create_dir_all(&out).unwrap();
            fs::write(out.join("shot.png"), "png").unwrap();
        }
        Exit::Code(0)
    })
}

fn touch(root: &Path, rel: &str, text: &str) {
    fs::write(root.join(rel), text).unwrap();
}

#[test]
fn sibling_include_and_manifest_invalidate_only_consuming_binaries() {
    let s = scratch("siblings");
    let root = s.root.join("viewer");
    let lib = s.root.join("shared");
    let included = lib.join("tables.txt");
    let manifest = lib.join("Cargo.toml");
    fs::create_dir_all(&lib).unwrap();
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::write(&included, "old").unwrap();
    fs::write(&manifest, "[package]").unwrap();
    let metadata = serde_json::json!({"packages": [{
        "name": "viewer", "manifest_path": root.join("crates/viewer/Cargo.toml"),
        "dependencies": [{"name": "shared", "path": lib}]
    }]});
    let graph = agentq::graph::Graph::from_metadata(&metadata, &root);
    let bin = agentq::config::Binary { package: "viewer".into(), bin: "view".into(), release: false };
    let dep = root.join("target/debug/view.d");
    fs::write(&dep, format!("view: {}/shared-extra/ignored.rs\n", s.root.display())).unwrap();
    let unused = fingerprint::inputs(&root, &bin, &graph);
    assert!(unused.iter().all(|path| !Path::new(path).is_absolute()));
    fs::write(dep, format!("view: {}\n", included.display())).unwrap();
    let files = fingerprint::inputs(&root, &bin, &graph);
    let store = agentq::store::Store::at(&s.root);
    let snapshot = || fingerprint::snapshot(&store, &root, &files);
    let first = snapshot();
    fs::write(included, "changed").unwrap();
    let second = snapshot();
    assert_ne!(first, second);
    fs::write(manifest, "[package]\nversion = \"2.0.0\"").unwrap();
    assert_ne!(second, snapshot());
}

#[test]
fn dep_info_reads_escaped_spaces() {
    let files = fingerprint::dep_info_files("/t/bin: /a/x.rs /a/my\\ file.rs  /a/z.rs\n");
    assert_eq!(files, ["/a/x.rs", "/a/my file.rs", "/a/z.rs"]);
}

#[test]
fn a_shot_job_builds_once_then_runs_at_once_while_only_data_moves() {
    let s = scratch("fresh");
    touch(&s.root, "crates/a/data/inc.txt", "included");
    let (r, calls) = runner(&s, test_rules(), build_behaviour(s.root.clone()));
    let t1 = submit(&r, "GUS", &["shot", "scene", "--out", "target/me"], None);
    drain(&r);
    let j1 = job(&r, &t1);
    assert_eq!(j1.status, Status::Passed, "{:?}", j1.notes);
    assert!(j1.rebuilt);
    let fp = j1.fingerprint.clone().unwrap();
    assert!(j1.notes.iter().any(|n| n.contains("built for it")), "{:?}", j1.notes);
    assert_eq!(j1.pngs.len(), 1);
    assert!(Path::new(&j1.pngs[0]).ends_with("png/target/me/shot.png"));
    {
        let c = calls.lock().unwrap();
        assert_eq!(c[0].args, ["build", "--keep-going", "--message-format=json", "-p", "c", "--bin", "shot"]);
        assert!(c[1].program.ends_with("target/debug/shot"));
    }
    touch(&s.root, "crates/c/data/styles.toml", "data edit");
    let t2 = submit(&r, "GUS", &["shot", "scene"], None);
    drain(&r);
    let j2 = job(&r, &t2);
    assert_eq!((j2.status, j2.rebuilt, j2.fingerprint.as_deref()), (Status::Passed, false, Some(fp.as_str())));
    assert_eq!(calls.lock().unwrap().iter().filter(|c| c.program == "cargo").count(), 1, "no second build");
    touch(&s.root, "crates/b/src/lib.rs", "pub fn b() { 1; }\n");
    let t3 = submit(&r, "GUS", &["shot", "scene"], Some("any"));
    let t4 = submit(&r, "GUS", &["shot", "scene"], Some("crates=c"));
    drain(&r);
    assert!(!job(&r, &t3).rebuilt, "any: the last build");
    assert!(!job(&r, &t4).rebuilt, "c did not move");
    assert_eq!(calls.lock().unwrap().iter().filter(|c| c.program == "cargo").count(), 1);
    let t5 = submit(&r, "GUS", &["shot", "scene"], None);
    drain(&r);
    let j5 = job(&r, &t5);
    assert!(j5.rebuilt, "b moved: built");
    assert_ne!(j5.fingerprint.as_deref(), Some(fp.as_str()));
    touch(&s.root, "crates/a/data/inc.txt", "an include moved");
    let t6 = submit(&r, "GUS", &["shot", "scene"], None);
    drain(&r);
    assert!(job(&r, &t6).rebuilt, "a file the binary includes is a compile input");
}

#[test]
fn the_four_needs_decide_from_the_record_and_the_sources_now() {
    let s = scratch("needs");
    let g = graph(&s.root);
    let snap = |b: &str| {
        [("crates/b/src/lib.rs", b), ("crates/c/src/lib.rs", "c1")]
            .iter()
            .map(|(p, h)| (p.to_string(), h.to_string()))
            .collect()
    };
    let was: fingerprint::Snapshot = snap("b1");
    let (rec, note) = fingerprint::after_build(&was, &was, &g, "b1", 10.0);
    assert_eq!(note, None);
    let now_same = snap("b1");
    let now_moved = snap("b2");
    let d = |n: &str, exists, valid, cur: &fingerprint::Snapshot| {
        fingerprint::decide(&Needs::parse(n).unwrap(), exists, Some(&rec), valid, cur, &g)
    };
    assert_eq!(d("built", true, true, &now_same), Decision::Run);
    assert!(matches!(d("built", true, true, &now_moved), Decision::Build(_)));
    assert!(matches!(d("built", true, false, &now_same), Decision::Build(_)), "rebuilt by someone else: unknown");
    assert_eq!(d("any", true, false, &now_moved), Decision::Run);
    assert!(matches!(d("any", false, false, &now_moved), Decision::Build(_)));
    assert_eq!(d("crates=c", true, true, &now_moved), Decision::Run);
    assert!(matches!(d("crates=b", true, true, &now_moved), Decision::Build(_)));
    assert!(matches!(d("crates=zz", true, true, &now_moved), Decision::Fail(_)));
    let pin = format!("fingerprint={}", rec.fingerprint);
    assert_eq!(d(&pin, true, true, &now_moved), Decision::Run, "pinned to the build that exists");
    assert!(
        matches!(d("fingerprint=0000", true, true, &now_moved), Decision::Fail(m) if m.contains("never compiles old code"))
    );
    let (moved, note) = fingerprint::after_build(&was, &now_moved, &g, "b2", 11.0);
    assert!(moved.fingerprint.starts_with("uncertain-"));
    assert!(note.unwrap().contains("crates/b/src/lib.rs"));
    assert!(Needs::parse("soon").is_err());
}

#[test]
fn an_app_run_gets_its_untimed_args_unless_timed_and_must_name_its_workdir() {
    let s = scratch("untimed");
    let (r, calls) = runner(&s, test_rules(), build_behaviour(s.root.clone()));
    let bad = agentq::cli::request(
        &r.rules,
        "A",
        "app",
        vec!["--window".into(), "--workdir".into(), "d".into()],
        None,
        "t9",
        0.0,
    );
    assert!(bad.unwrap_err().contains("--window"));
    let bad = agentq::cli::request(&r.rules, "A", "app", vec![], None, "t9", 0.0);
    assert!(bad.unwrap_err().contains("--workdir"));
    let t1 = submit(&r, "A", &["app", "--workdir", "target/agents/A/run"], None);
    let t2 = submit(&r, "A", &["app", "--workdir", "target/agents/A/run", "--timed"], Some("any"));
    drain(&r);
    let c = calls.lock().unwrap();
    let runs: Vec<&RunSpec> = c.iter().filter(|c| c.program.ends_with("release/app")).collect();
    assert_eq!(runs[0].args, ["--workdir", "target/agents/A/run", "--threads", "2"]);
    assert_eq!(runs[1].args, ["--workdir", "target/agents/A/run"]);
    assert!(job(&r, &t2).notes.iter().any(|n| n.contains("timed: run without --threads 2")));
    assert_eq!(job(&r, &t1).status, Status::Passed);
}

#[test]
fn held_build_rechecks_restored_inputs_and_allows_any_on_an_open_lane() {
    use agentq::store::{now, Hold};
    let s = scratch("held_restore");
    let mut rules = test_rules();
    rules.hold.lanes = vec!["build".into()];
    let (r, calls) = runner(&s, rules, build_behaviour(s.root.clone()));
    let source = "crates/b/src/lib.rs";
    let original = fs::read_to_string(s.root.join(source)).unwrap();
    submit(&r, "A", &["shot", "scene"], None);
    drain(&r);
    touch(&s.root, source, "changed");
    r.store.set_hold(Some(&Hold { reason: "quiet".into(), by: "owner".into(), since: now() })).unwrap();
    let pending = submit(&r, "B", &["shot", "scene"], Some("built"));
    drain(&r);
    assert_eq!(job(&r, &pending).waiting.as_deref(), Some("held: quiet"));
    // A cold runner can establish the same mismatch from the job files.
    // Once known, a poll needs neither git status nor readiness parsing.
    let (mut second, _) = runner(&s, r.rules.clone(), build_behaviour(s.root.clone()));
    second.changed = Box::new(|| panic!("polled readiness for a held build"));
    let decisions = second.decisions(&second.store.unfinished(), &second.graph());
    assert!(matches!(decisions[&pending], Decision::Build(_)));
    assert!(!second.tick("gpu"));
    let quick = submit(&r, "C", &["shot", "scene"], Some("any"));
    drain(&r);
    assert_eq!(job(&r, &quick).status, Status::Passed);
    assert_eq!(job(&r, &pending).status, Status::Queued);
    touch(&s.root, source, &original);
    drain(&r);
    assert_eq!(job(&r, &pending).status, Status::Passed);
    assert_eq!(calls.lock().unwrap().iter().filter(|c| c.program == "cargo").count(), 1);
}

#[test]
fn unchanged_snapshots_do_not_replace_the_cache() {
    use std::os::unix::fs::MetadataExt;
    let s = scratch("stable_hash");
    let store = agentq::store::Store::open(&s.root.join("queue")).unwrap();
    let files = vec!["crates/b/src/lib.rs".to_string()];
    let before = fingerprint::snapshot(&store, &s.root, &files);
    let cache = store.path("hash_cache.json");
    let old = fs::File::open(&cache).unwrap();
    assert_eq!(fingerprint::snapshot(&store, &s.root, &files), before);
    assert_eq!(old.metadata().unwrap().ino(), fs::metadata(&cache).unwrap().ino());
    touch(&s.root, &files[0], "edited");
    assert_ne!(fingerprint::snapshot(&store, &s.root, &files), before);
}
