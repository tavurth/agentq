//! A scratch repository, the tests' config, a three-crate graph and a
//! fake command runner: the runner driven with no cargo.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agentq::config::Rules;
use agentq::exec::{Exec, Exit, RunSpec};
use agentq::graph::{Graph, Package};
use agentq::job::Job;
use agentq::runner::Runner;
use agentq::store::{now, Store};

pub struct Scratch {
    pub root: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A fresh folder with crates a (no deps), b (on a) and c (on b, dev on a).
pub fn scratch(name: &str) -> Scratch {
    let root = std::env::temp_dir().join(format!("agentq_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for c in ["a", "b", "c"] {
        fs::create_dir_all(root.join(format!("crates/{c}/src"))).unwrap();
        fs::create_dir_all(root.join(format!("crates/{c}/data"))).unwrap();
        fs::write(root.join(format!("crates/{c}/Cargo.toml")), format!("[package]\nname = \"{c}\"\n")).unwrap();
        fs::write(root.join(format!("crates/{c}/src/lib.rs")), format!("pub fn {c}() {{}}\n")).unwrap();
    }
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(root.join("Cargo.lock"), "# lock\n").unwrap();
    Scratch { root }
}

pub fn id(root: &Path, c: &str) -> String {
    format!("path+file://{}/crates/{c}#0.1.0", root.display())
}

pub fn graph(root: &Path) -> Graph {
    let mut packages = BTreeMap::new();
    let deps: [(&str, Vec<(String, bool)>); 3] =
        [("a", vec![]), ("b", vec![("a".into(), false)]), ("c", vec![("b".into(), false), ("a".into(), true)])];
    for (name, d) in deps {
        packages.insert(
            name.to_string(),
            Package {
                dir: format!("crates/{name}"),
                version: "0.1.0".into(),
                deps: d,
                doctest: false,
                id: id(root, name),
            },
        );
    }
    Graph { packages, ..Graph::default() }
}

pub fn rules() -> Rules {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agentq.toml");
    Rules::load(&path).expect("the tests' agentq.toml loads")
}

/// The binary kinds point at crates a, b and c in tests.
pub fn test_rules() -> Rules {
    let mut r = rules();
    for (k, pkg) in [("shot", "c"), ("app", "b"), ("render", "a"), ("tool", "a")] {
        if let Some(b) = r.kinds.get_mut(k).and_then(|k| k.binary.as_mut()) {
            b.package = pkg.into();
        }
    }
    r
}

pub type Behaviour = Box<dyn Fn(&RunSpec) -> Exit + Send + Sync>;

/// Records every command; answers by the behaviour given.
pub struct FakeExec {
    pub calls: Arc<Mutex<Vec<RunSpec>>>,
    pub behaviour: Behaviour,
}

impl Exec for FakeExec {
    fn run(&self, spec: &RunSpec) -> Exit {
        self.calls.lock().unwrap().push(spec.clone());
        (self.behaviour)(spec)
    }
}

pub fn runner(s: &Scratch, rules: Rules, behaviour: Behaviour) -> (Runner, Arc<Mutex<Vec<RunSpec>>>) {
    let store = Store::open(&s.root.join("target/queue")).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let g = graph(&s.root);
    let exec = FakeExec { calls: calls.clone(), behaviour };
    (Runner::new(store, rules, &s.root, Box::new(exec), Box::new(move || Ok(g.clone()))), calls)
}

/// Queues a request as `agentq submit` would.
pub fn submit(r: &Runner, agent: &str, line: &[&str], needs: Option<&str>) -> String {
    let g = r.store.lock().unwrap();
    let t = r.store.next_ticket(&g).unwrap();
    let args: Vec<String> = line[1..].iter().map(|s| s.to_string()).collect();
    let job = agentq::cli::request(&r.rules, agent, line[0], args, needs.map(String::from), &t, now()).unwrap();
    r.store.write_job(&job).unwrap();
    t
}

pub fn job(r: &Runner, t: &str) -> Job {
    r.store.job(t).unwrap()
}

/// Runs every lane until none has anything to do.
pub fn drain(r: &Runner) {
    for _ in 0..50 {
        let did: Vec<bool> = r.rules.lane_names().iter().map(|l| r.tick(l)).collect();
        if !did.contains(&true) {
            return;
        }
    }
    panic!("the lanes never went quiet");
}

pub fn append(path: &Path, text: &str) {
    use std::io::Write;
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

/// A cargo JSON artifact line.
pub fn artifact(root: &Path, c: &str, kind: &str, target: &str, test: bool, exe: Option<&str>) -> String {
    serde_json::json!({
        "reason": "compiler-artifact",
        "package_id": id(root, c),
        "target": {"name": target, "kind": [kind]},
        "profile": {"test": test},
        "executable": exe,
    })
    .to_string()
}

/// A cargo JSON error line at `file:line` in crate `c`.
pub fn error(root: &Path, c: &str, file: &str, line: u64) -> String {
    serde_json::json!({
        "reason": "compiler-message",
        "package_id": id(root, c),
        "message": {
            "level": "error",
            "message": "cannot find value `x` in this scope",
            "code": {"code": "E0425"},
            "rendered": format!("error[E0425]: cannot find value `x` in this scope\n --> {file}:{line}:5\n"),
            "spans": [{"file_name": file, "line_start": line, "is_primary": true}],
        },
    })
    .to_string()
}

/// An approver that answers as told and keeps every prompt it was shown.
pub struct Stub {
    pub presence: bool,
    pub available: bool,
    pub verdict: agentq::owner::approver::Verdict,
    pub asked: Arc<Mutex<Vec<agentq::owner::prompt::Prompt>>>,
}

impl agentq::owner::approver::Approver for Stub {
    fn name(&self) -> &str {
        "stub"
    }

    fn presence(&self) -> bool {
        self.presence
    }

    fn available(&self) -> bool {
        self.available
    }

    fn approve(
        &self,
        prompt: &agentq::owner::prompt::Prompt,
        _timeout: std::time::Duration,
    ) -> agentq::owner::approver::Verdict {
        self.asked.lock().unwrap().push(prompt.clone());
        self.verdict.clone()
    }
}

/// A stub approver: `presence` and `available`, answering `verdict`.
pub fn stub(
    presence: bool,
    verdict: agentq::owner::approver::Verdict,
) -> (Stub, Arc<Mutex<Vec<agentq::owner::prompt::Prompt>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    (Stub { presence, available: true, verdict, asked: asked.clone() }, asked)
}

/// The owner's gate over the runner's store with this approver.
pub fn gate(r: &Runner, approver: Stub) -> agentq::owner::Gate<'_> {
    agentq::owner::Gate { rules: &r.rules.owner, store: &r.store, approver: Box::new(approver), replaying: None }
}
