//! Exercise the real CLI, worker and process boundary on an isolated queue.
mod common;

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn client(root: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_agentq"));
    c.current_dir(root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("AGENTQ_DIR")
        .env_remove("AGENTQ_AGENT")
        .env_remove("AGENTQ_PROJECT")
        .env("AGENTQ_CONFIG", root.join("agentq.toml"))
        .env("AGENTQ_NO_AUTOSTART", "1")
        .args(args);
    c
}

struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn good(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn run(root: &Path, args: &[&str]) -> String {
    good(client(root, args).output().unwrap())
}

fn start(root: &Path, mode: &str) -> Worker {
    start_with_registry(root, mode, &root.join("config"))
}

fn start_with_registry(root: &Path, mode: &str, registry: &Path) -> Worker {
    fs::write(
        root.join("agentq.toml"),
        format!(
            r#"
[control]
database = "{mode}"

[runner]
poll_ms = 30000
idle_exit_s = 120

[owner]
approver = "tty"

[kinds.true]
mode = "script"
command = ["/usr/bin/true"]

[kinds.exit]
mode = "script"
command = ["/bin/sh","-c","exit 124"]
"#
        ),
    )
    .unwrap();
    let mut c = client(root, &["run"]);
    c.env("XDG_CONFIG_HOME", registry);
    let mut worker = Worker(c.env("AGENTQ_AGENT", "worker").stdout(Stdio::null()).spawn().unwrap());
    let start = Instant::now();
    loop {
        assert!(worker.0.try_wait().unwrap().is_none(), "runner exited early");
        if agentq::socket::status(&root.join(".agentq")).contains("socket present")
            && registry
                .join("agentq/active")
                .join(format!(
                    "{}.json",
                    blake3::hash(root.join(".agentq").canonicalize().unwrap().as_os_str().as_encoded_bytes())
                ))
                .exists()
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no control socket");
        std::thread::sleep(Duration::from_millis(20));
    }
    worker
}

#[test]
fn redb_cli_uses_one_runner_and_wakes_held_work_without_waiting_for_poll() {
    let s = common::scratch("socket_redb");
    let r = &s.root;
    let mut worker = start(r, "redb");
    assert!(run(r, &["hold"]).contains("by owner"));
    assert!(run(r, &["submit", "--agent", "a", "true"]).starts_with("t1\n"));
    let pending = client(r, &["wait", "t1", "--timeout", "0.1"]).output().unwrap();
    assert_eq!(pending.status.code(), Some(124));
    assert!(String::from_utf8_lossy(&pending.stdout).contains("still queued"));
    let mut agent = client(r, &["hold"]);
    assert!(good(agent.env("AGENTQ_AGENT", "guest").output().unwrap()).contains("by guest"));
    assert!(run(r, &["go"]).contains("hold lifted"));
    assert!(run(r, &["wait", "t1", "--timeout", "5"]).contains("passed"));
    assert!(run(r, &["submit", "--agent", "a", "exit"]).starts_with("t2\n"));
    let result = client(r, &["wait", "t2", "--timeout", "10"]).output().unwrap();
    assert_eq!(result.status.code(), Some(124));
    assert!(String::from_utf8_lossy(&result.stdout).contains("failed"));
    assert!(run(r, &["result", "t1", "--json"]).contains("passed"));
    let cfg = r.join("agentq.toml");
    let changed = fs::read_to_string(&cfg).unwrap().replace("poll_ms = 30000", "poll_ms = 5000");
    fs::write(cfg, changed).unwrap();
    let stale = client(r, &["submit", "--agent", "a", "true"]).output().unwrap();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("configuration changed"));
    let diagnosis = client(r, &["doctor"]).output().unwrap();
    assert_eq!(diagnosis.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&diagnosis.stdout).contains("changed since runner startup"));
    run(r, &["pause"]);
    run(r, &["stop"]);
    assert!(worker.0.wait().unwrap().success());
    assert!(!agentq::socket::status(&r.join(".agentq")).contains("socket present"));
}

#[test]
fn an_unbounded_wait_survives_multiple_control_requests() {
    let s = common::scratch("socket_long");
    let r = &s.root;
    let mut worker = start(r, "json");
    run(r, &["pause"]);
    run(r, &["submit", "--agent", "a", "true"]);
    let mut wait = client(r, &["wait", "t1"]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(5400));
    assert!(wait.try_wait().unwrap().is_none(), "wait expired after one request");
    run(r, &["go"]);
    let deadline = Instant::now() + Duration::from_secs(6);
    while wait.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = wait.kill();
            let _ = wait.wait();
            panic!("go did not wake the lane");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(good(wait.wait_with_output().unwrap()).contains("passed"));
    run(r, &["stop"]);
    assert!(worker.0.wait().unwrap().success());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn legacy_json_write_wakes_the_runner_before_the_30_second_poll() {
    use agentq::store::{now, Store};
    let s = common::scratch("socket_file");
    let mut worker = start(&s.root, "json");
    let store = Store::open(&s.root.join(".agentq")).unwrap();
    let job = agentq::job::Job::new("t1", "foo", "true", vec![], None, now());
    // Ensure the server is listening and allow the initial idle tick.
    run(&s.root, &["board"]);
    std::thread::sleep(Duration::from_millis(100));
    store.write_job(&job).unwrap();
    assert!(run(&s.root, &["wait", "t1", "--timeout", "5"]).contains("passed"));
    run(&s.root, &["stop"]);
    assert!(worker.0.wait().unwrap().success());
}

#[test]
fn fresh_redb_autostarts_and_stop_does_not_restart_the_service() {
    let s = common::scratch("socket_boot");
    let r = &s.root;
    fs::write(
        r.join("agentq.toml"),
        r#"
[control]
database = "redb"
[runner]
idle_exit_s = 5
[owner]
approver = "tty"
[kinds.ok]
mode = "script"
command = ["/usr/bin/true"]
"#,
    )
    .unwrap();
    let mut c = client(r, &["submit", "--agent", "auto", "ok"]);
    assert!(good(c.env_remove("AGENTQ_NO_AUTOSTART").output().unwrap()).starts_with("t1\n"));
    run(r, &["wait", "t1", "--timeout", "5"]);
    assert!(run(r, &["stop"]).contains("stopped"));
    let stopped = client(r, &["stop"]).env_remove("AGENTQ_NO_AUTOSTART").output().unwrap();
    assert!(good(stopped).contains("already stopped"));
}

#[test]
fn legacy_runner_cannot_silently_ignore_dependencies() {
    let s = common::scratch("socket_legacy");
    let r = &s.root;
    fs::write(r.join("agentq.toml"), "[kinds.ok]\nmode='script'\ncommand=['/usr/bin/true']\n").unwrap();
    let state = r.join(".agentq");
    fs::create_dir_all(&state).unwrap();
    let lock = fs::File::create(state.join("runner.lock")).unwrap();
    lock.lock().unwrap();
    let out = client(r, &["submit", "--agent", "a", "--after", "t1", "ok"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("upgrade the running worker"), "{out:?}");
}

#[test]
fn progress_reports_changes_once_and_keeps_exit_codes() {
    for db in ["redb", "json"] {
        let scratch = common::scratch(&format!("progress_{db}"));
        let root = &scratch.root;
        let mut worker = start(root, db);
        run(root, &["pause", "--reason", "waiting for input"]);
        run(root, &["submit", "--agent", "a", "exit"]);
        let out = client(root, &["wait", "t1", "--progress", "--timeout", "1.2"]).output().unwrap();
        assert_eq!(out.status.code(), Some(124));
        let lines = String::from_utf8(out.stderr).unwrap();
        assert!(lines.contains("t1 queued | hold: waiting for input"), "{lines}");
        assert_eq!(lines.matches("waiting for input").count(), 1, "{lines}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("still queued"));
        run(root, &["go"]);
        let out = client(root, &["wait", "t1", "--progress", "--timeout", "10"]).output().unwrap();
        assert_eq!(out.status.code(), Some(124));
        assert!(String::from_utf8_lossy(&out.stdout).contains("failed"));
        run(root, &["stop"]);
        assert!(worker.0.wait().unwrap().success());
    }
}

#[test]
fn repeated_clients_get_one_tip_on_stderr_without_changing_the_result() {
    let scratch = common::scratch("repeated_checks");
    let root = &scratch.root;
    let mut worker = start(root, "redb");
    run(root, &["pause"]);
    run(root, &["submit", "--agent", "a", "true"]);
    for i in 1..=6 {
        let out = client(root, &["wait", "t1", "--timeout", "0"]).env("AGENTQ_SESSION", "sample").output().unwrap();
        assert_eq!(out.status.code(), Some(124));
        assert_eq!(String::from_utf8_lossy(&out.stderr).contains("Tip:"), i == 4);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("Tip:"));
    }
    for i in 1..=5 {
        run(root, &["submit", "--agent", "a", "true"]);
        let ticket = format!("t{}", i + 1);
        let out = client(root, &["wait", &ticket, "--timeout", "0"]).env("AGENTQ_SESSION", "mixed").output().unwrap();
        assert_eq!(out.status.code(), Some(124));
        assert_eq!(String::from_utf8_lossy(&out.stderr).contains("Tip:"), i == 4);
    }
    for i in 1..=5 {
        let out = client(root, &["board"]).env("AGENTQ_SESSION", "board-test").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stderr).contains("Tip:"), i == 4);
        assert!(out.status.success());
    }
    run(root, &["stop"]);
    assert!(worker.0.wait().unwrap().success());
}

#[test]
fn live_project_names_follow_the_runner_lock() {
    let s = common::scratch("live");
    let registry = s.root.join("config");
    let a = s.root.join("a/studio");
    let b = s.root.join("b/studio");
    for root in [&a, &b] {
        fs::create_dir_all(root).unwrap();
    }
    let lookup = || {
        client(&s.root, &["studio", "where", "--json"])
            .env_remove("AGENTQ_CONFIG")
            .env("HOME", &s.root)
            .output()
            .unwrap()
    };
    let mut first = start_with_registry(&a, "json", &registry);
    let info = || serde_json::from_str::<serde_json::Value>(&good(lookup())).unwrap();
    assert_eq!(info()["runner"], first.0.id());
    let second = start_with_registry(&b, "json", &registry);
    assert!(String::from_utf8_lossy(&lookup().stderr).contains("ambiguous project"));
    drop(second);
    assert_eq!(info()["runner"], first.0.id());
    run(&a, &["stop"]);
    first.0.wait().unwrap();
    assert!(!lookup().status.success());
}

#[test]
fn multi_wait_keeps_other_jobs_pending_and_streams_each_result_once() {
    for db in ["redb", "json"] {
        let scratch = common::scratch(&format!("multi_{db}"));
        let r = &scratch.root;
        let mut worker = start(r, db);
        run(r, &["pause"]);
        for _ in 0..2 {
            run(r, &["submit", "--agent", "a", "true"]);
        }
        let pending = client(r, &["wait", "t1", "t2", "--any", "--timeout", "0"]).output().unwrap();
        assert_eq!(pending.status.code(), Some(124));
        assert_eq!(String::from_utf8_lossy(&pending.stdout).trim(), "t1 queued\nt2 queued");
        let mut waiting = client(r, &["wait", "t1", "t2", "--progress", "--timeout", "5"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::BufRead;
        let mut line = String::new();
        std::io::BufReader::new(waiting.stderr.as_mut().unwrap()).read_line(&mut line).unwrap();
        assert!(line.starts_with("t1 queued"), "{line}");
        run(r, &["cancel", "t2"]);
        let first = waiting.wait_with_output().unwrap();
        assert_eq!(first.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&first.stdout).starts_with("t2 "));
        let queued = client(r, &["result", "t1", "--json"]).output().unwrap();
        assert_eq!(queued.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&queued.stdout).contains("queued"));
        for flag in ["--any", "t9999"] {
            assert!(!client(r, &["wait", "t2", "--all", flag]).output().unwrap().status.success());
        }
        let mut all =
            client(r, &["wait", "--all", "t1", "t2", "t2", "--timeout", "8"]).stdout(Stdio::piped()).spawn().unwrap();
        let mut reader = std::io::BufReader::new(all.stdout.take().unwrap());
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("t2 "), "{line}");
        assert!(all.try_wait().unwrap().is_none());
        run(r, &["go"]);
        let rest = reader.lines().map(Result::unwrap).collect::<Vec<_>>().join("\n");
        assert!(rest.contains("t1 a ") && !rest.contains("t2 a "), "{rest}");
        assert_eq!(all.wait().unwrap().code(), Some(2));
        run(r, &["submit", "--agent", "a", "exit"]);
        let failed = client(r, &["wait", "t3", "t1", "--all", "--timeout", "8"]).output().unwrap();
        assert_eq!(failed.status.code(), Some(124));
        assert!(String::from_utf8_lossy(&failed.stdout).contains("failed"));
        run(r, &["stop"]);
        assert!(worker.0.wait().unwrap().success());
        if db == "json" {
            let local = client(r, &["wait", "t1", "t2", "--any"]).output().unwrap();
            assert_eq!(local.status.code(), Some(2), "{local:?}");
        }
    }
}
