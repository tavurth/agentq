mod common;
use agentq::{app::Env, cli, diagnostics, exec::Exit, job::Status, runner::Runner, workflow};
use common::*;

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}
fn queue(r: &Runner, s: &str) -> String {
    cli::submit(&r.store, &r.rules, &[], words(s)).unwrap().lines().next().unwrap().into()
}
fn query(r: &Runner, cmd: &str, s: &str) -> serde_json::Value {
    let env = Env { root: &r.root, rules: &r.rules, store: &r.store, exts: &[] };
    let (text, code) = diagnostics::command(&env, cmd, words(&format!("{s} --json"))).unwrap();
    assert_eq!(code, 0, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn ordering_success_failure_and_group_reporting() {
    let s = scratch("edges");
    let (r, calls) = runner(&s, test_rules(), Box::new(|_| Exit::Code(4)));
    let a = queue(&r, "--agent A --group g checks");
    let b = queue(&r, &format!("--agent B --after {a} --group g checks"));
    let c = queue(&r, &format!("--agent C --after-success {a} --group g checks"));
    let d = queue(&r, &format!("--agent D --after-success {b},{c} checks"));
    assert!(query(&r, "why", &b)["reasons"][0].as_str().unwrap().contains(&a));
    drain(&r);
    assert_eq!(job(&r, &a).status, Status::Failed);
    assert_eq!(job(&r, &b).status, Status::Failed);
    assert_eq!(job(&r, &c).status, Status::Cancelled);
    assert_eq!(job(&r, &d).status, Status::Cancelled);
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert_eq!(query(&r, "group", "g")["done"], 3);
    assert_eq!(query(&r, "history", "--agent C --group g")[0]["ticket"], c);
    assert_eq!(query(&r, "stats", "--group g")["kinds"]["checks"]["counts"]["failed"], 2);
    assert_eq!(query(&r, "watch", "--once")["jobs"], serde_json::json!([]));
}

#[test]
fn equivalent_queued_requests_share_only_when_declared() {
    let s = scratch("share");
    let mut rules = test_rules();
    rules.kinds.get_mut("checks").unwrap().deduplicate = true;
    let (r, calls) = runner(&s, rules, Box::new(|_| Exit::Code(0)));
    let a = queue(&r, "--agent A checks");
    let b = queue(&r, "--agent B checks");
    let c = queue(&r, "--agent C checks --group forwarded --needs any --agent child");
    assert_eq!(job(&r, &b).workflow.shared, Some(a.clone()));
    assert_eq!(job(&r, &c).args, words("--group forwarded --needs any --agent child"));
    drain(&r);
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert_eq!(job(&r, &b).status, Status::Passed);
    assert_eq!(
        std::fs::read(r.store.results(&a).join("log")).unwrap(),
        std::fs::read(r.store.results(&b).join("log")).unwrap()
    );
    let p = queue(&r, "--agent A checks");
    let q = queue(&r, "--agent B checks");
    cli::cancel(&r.store, &p).unwrap();
    drain(&r);
    assert_eq!(job(&r, &q).status, Status::Passed);
    assert_eq!(calls.lock().unwrap().len(), 3);
}

#[test]
fn supersession_and_cascades_are_scoped() {
    let s = scratch("supersede");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let a = queue(&r, "--agent A --replace-pending preview checks");
    let b = queue(&r, "--agent B --replace-pending preview checks");
    let c = queue(&r, "--agent A --replace-pending preview --group g checks");
    assert_eq!(job(&r, &a).status, Status::Cancelled);
    assert_eq!(job(&r, &b).status, Status::Queued);
    let d = queue(&r, &format!("--agent A --after {c} checks"));
    let e = queue(&r, &format!("--agent A --after {d} checks"));
    workflow::cancel_many(&r.store, Some("g"), None, true).unwrap();
    for t in [c, d, e] {
        assert_eq!(job(&r, &t).status, Status::Cancelled);
    }
    drain(&r);
    assert_eq!(job(&r, &b).status, Status::Passed);
    for line in
        ["--agent A --after t999 checks", "--agent A --after bogus checks", "--agent A --after-success ../t1 checks"]
    {
        assert!(cli::submit(&r.store, &r.rules, &[], words(line)).is_err());
    }
}

#[test]
fn discovery_from_installed_binary_and_registry_and_ambiguous_writes() {
    let s = scratch("where");
    let project = s.root.join("app");
    let folder = project.join("target/debug");
    let other = s.root.join("other");
    let registry = s.root.join("config/agentq");
    for d in [&folder, &other, &registry] {
        std::fs::create_dir_all(d).unwrap();
    }
    let exe = folder.join("agentq");
    std::fs::copy(env!("CARGO_BIN_EXE_agentq"), &exe).unwrap();
    for p in [&project, &other] {
        std::fs::write(p.join("agentq.toml"), "[kinds.hello]\nmode='script'\ncommand=['true']\n").unwrap();
    }
    std::fs::write(
        registry.join("projects.toml"),
        format!("[projects]\nother='{}'\n", other.join("agentq.toml").display()),
    )
    .unwrap();
    let run = |dir: &std::path::Path, args: &[&str]| {
        std::process::Command::new(&exe)
            .env_remove("AGENTQ_CONFIG")
            .env_remove("AGENTQ_DIR")
            .env_remove("AGENTQ_PROJECT")
            .env("HOME", &s.root)
            .env("XDG_CONFIG_HOME", s.root.join("config"))
            .env("AGENTQ_NO_AUTOSTART", "1")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap()
    };
    let info = run(&s.root, &["where", "--json"]);
    assert!(info.status.success(), "{info:?}");
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(info["discovery"], "executable location");
    assert!(!run(&other, &["hold"]).status.success());
    assert!(!other.join(".agentq/hold.json").exists());
    let auto = s.root.join("src/auto");
    std::fs::create_dir_all(&auto).unwrap();
    std::fs::copy(other.join("agentq.toml"), auto.join("agentq.toml")).unwrap();
    assert!(run(&project, &["--project", "auto", "board"]).status.success());
    assert!(!run(&project, &["--project", "../other", "board"]).status.success());
    let short = run(&project, &["other", "where", "--json"]);
    let explicit = run(&other, &["--project", "other", "where", "--json"]);
    assert_eq!(short.stdout, explicit.stdout);
    assert!(run(&project, &["other", "board", "--json"]).status.success());
    std::fs::write(
        folder.join("agentq-projects.toml"),
        format!("[projects]\nshared='{}'\nboard='/missing'\n", other.join("agentq.toml").display()),
    )
    .unwrap();
    let board = run(&project, &["shared"]);
    assert!(board.status.success(), "{board:?}");
    assert_eq!(board.stdout, run(&other, &["board"]).stdout);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&explicit.stdout).unwrap()["discovery"], "--project");
}

#[test]
fn the_same_workflow_and_replay_work_on_both_backends() {
    for redb in [false, true] {
        let s = scratch(if redb { "edges_redb" } else { "edges_json" });
        let mut rules = test_rules();
        rules.kinds.get_mut("checks").unwrap().deduplicate = true;
        let (mut r, calls) = runner(&s, rules, Box::new(|_| Exit::Code(0)));
        if redb {
            r.store = agentq::store::Store::open_redb(&s.root.join("db")).unwrap();
        }
        let a = queue(&r, "--agent A --group nightly checks");
        let b = queue(&r, "--agent B --group nightly checks");
        let c = queue(&r, &format!("--agent A --after-success {b} --group nightly checks"));
        let events = query(&r, "events", "");
        let cursor = events.as_array().unwrap().last().unwrap()[0].as_u64().unwrap();
        drain(&r);
        assert_eq!(calls.lock().unwrap().len(), 2);
        for id in [&a, &b, &c] {
            assert_eq!(job(&r, id).status, Status::Passed);
        }
        assert_eq!(query(&r, "group", "nightly")["done"], 3);
        let earlier = query(&r, "replay", &format!("--until {cursor}"));
        assert_eq!(earlier["tickets"][0][1]["status"], "queued");
        let current = query(&r, "replay", "");
        assert_eq!(current["tickets"][2][1]["status"], "passed");
        let changes = query(&r, "events", &format!("--since {cursor}"));
        assert!(changes.as_array().unwrap().iter().all(|e| e[0].as_u64().unwrap() > cursor));
        let f = queue(&r, "--agent A --replace-pending pic checks");
        let g = queue(&r, "--agent A --replace-pending pic checks");
        assert_eq!(job(&r, &f).status, Status::Cancelled);
        assert_eq!(job(&r, &g).status, Status::Queued);
    }
}
