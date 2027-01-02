//! The runner: one process, guarded by a lock file, a thread a lane. Each
//! lane takes the queue as it is, asks the plan what to do next, and does
//! it; it exits after a while with nothing to do (`submit` starts it).

pub mod batch;
pub mod build;
pub mod cargo;
pub mod env;
mod held;
pub mod job;
mod keep;
pub mod prebuild;
pub mod serve;
pub mod slots;
mod take;
pub mod watch;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

use crate::claims::Claims;
use crate::config::Rules;
use crate::exec::{Exec, Exit};
use crate::extension::Extension;
use crate::fingerprint::{self, Decision};
use crate::graph::Graph;
use crate::job::{Job, Status};
use crate::names::cmd;
use crate::needs::Needs;
use crate::plan::{Action, Ctx};
use crate::readiness::Block;
use crate::store::{now, Store, Timing};

pub use serve::{running, Served};

/// The runner's caches are behind locks only a panicking thread poisons.
const POISONED: &str = "a runner cache's lock is not poisoned (another thread panicked holding it)";

pub type GraphLoader = Box<dyn Fn() -> Result<Graph, String> + Send + Sync>;
pub type ChangedFiles = Box<dyn Fn() -> Vec<String> + Send + Sync>;
/// When looked at, the changed files, those not ready.
type Readiness = (f64, Vec<String>, Vec<Block>);

pub struct Runner {
    pub store: Store,
    pub rules: Rules,
    pub root: PathBuf,
    pub exec: Box<dyn Exec>,
    pub load_graph: GraphLoader,
    graph: Mutex<Option<(f64, Graph)>>,
    /// The changed files (`git status` unless a test says otherwise).
    pub changed: ChangedFiles,
    /// The project's handlers of custom kinds.
    pub exts: Vec<Box<dyn Extension>>,
    auto: Mutex<Option<Readiness>>,
    mismatches: Mutex<BTreeMap<String, held::Mismatch>>,
    pub(crate) activity: Mutex<crate::resources::Activity>,
    pub(crate) stop: AtomicBool,
}

impl Runner {
    pub fn new(store: Store, rules: Rules, root: &Path, exec: Box<dyn Exec>, load_graph: GraphLoader) -> Runner {
        let changed: ChangedFiles = {
            let root = root.to_path_buf();
            // The queue's own files are never another agent's work.
            let own = store.root.strip_prefix(&root).map(|p| p.to_string_lossy().to_string()).ok();
            Box::new(move || {
                let files = crate::readiness::changed_files(&root);
                files
                    .into_iter()
                    .filter(|f| own.as_deref().is_none_or(|o| o.is_empty() || !crate::claims::inside(f, o)))
                    .collect()
            })
        };
        Runner {
            store,
            rules,
            root: root.to_path_buf(),
            exec,
            load_graph,
            graph: Mutex::new(None),
            changed,
            auto: Mutex::new(None),
            mismatches: Mutex::default(),
            exts: Vec::new(),
            activity: Mutex::default(),
            stop: AtomicBool::new(false),
        }
    }

    /// The changed files and those not ready (tiers 1, 2 and the standing
    /// tier 4), looked at again after two seconds; owners told of new faults.
    pub fn readiness(&self) -> (Vec<String>, Vec<Block>) {
        let mut a = self.auto.lock().expect(POISONED);
        if let Some((_, changed, blocks)) = a.as_ref().filter(|(at, _, _)| now() - at < 2.0) {
            return (changed.clone(), blocks.clone());
        }
        let changed = (self.changed)();
        let claims = Claims::load(&self.store);
        let mut blocks =
            crate::readiness::assess(&self.store, &self.root, &changed, &claims, &self.rules.readiness, now());
        blocks.extend(crate::readiness::check::standing(self, &changed));
        crate::readiness::notify(&self.store, &blocks);
        *a = Some((now(), changed.clone(), blocks.clone()));
        (changed, blocks)
    }

    /// The workspace's crates, read again after ten seconds; none without cargo.
    pub fn graph(&self) -> Graph {
        if self.rules.cargo.is_none() {
            return Graph::default();
        }
        let mut g = self.graph.lock().expect(POISONED);
        let fresh = g.as_ref().is_some_and(|(at, _)| now() - at < 10.0);
        if !fresh {
            match (self.load_graph)() {
                Ok(graph) => *g = Some((now(), graph)),
                Err(e) => eprintln!("{} run: {e}", cmd()),
            }
        }
        g.as_ref().map(|(_, graph)| graph.clone()).unwrap_or_default()
    }

    /// Each queued binary job's freshness.
    pub fn decisions(&self, jobs: &[Job], graph: &Graph) -> BTreeMap<String, Decision> {
        let mut records = None;
        let mut checked = std::collections::BTreeSet::new();
        let mut current: BTreeMap<String, fingerprint::Snapshot> = BTreeMap::new();
        let mut out = BTreeMap::new();
        for j in jobs.iter().filter(|j| j.status == Status::Queued && !j.rebuilt) {
            let Some(kind) = self.rules.kinds.get(&j.kind).filter(|k| k.on_binary()) else {
                continue;
            };
            let Some(bin) = &kind.binary else { continue };
            let path = bin.path();
            let needs = Self::needs(j, kind);
            let (at, records) =
                records.get_or_insert_with(|| (self.store.builds_version(), fingerprint::records(&self.store)));
            let built = records.get(&path);
            let (exists, valid) = binary_state(&self.root.join(&path), built.map(|r| r.built_at));
            let empty = fingerprint::Snapshot::new();
            let snap = if matches!(needs, Needs::Any) || (!valid && !matches!(needs, Needs::Fingerprint(_))) {
                &empty
            } else {
                current.entry(path.clone()).or_insert_with(|| {
                    fingerprint::snapshot(&self.store, &self.root, &fingerprint::inputs(&self.root, bin, graph))
                })
            };
            let decision = fingerprint::decide(&needs, exists, built, valid, snap, graph);
            if needs == Needs::Built
                && matches!(decision, Decision::Build(_))
                && checked.insert(path.clone())
                && self.rules.held_lane(self.rules.build_lane())
                && !self.rules.held_lane(kind.lane())
                && self.store.hold(self.rules.hold.max_s, now()).is_some()
                && let (Some(at), Some(record)) = (at.as_ref(), built)
                && let Some(m) = held::Mismatch::find(self, &path, record, snap, at.clone())
            {
                self.mismatches.lock().expect(POISONED).insert(path, m);
            }
            out.insert(j.ticket.clone(), decision);
        }
        out
    }

    /// One look at the queue for `lane`; whether it did anything.
    pub fn tick(&self, lane: &str) -> bool {
        let Some((action, batch, _permit)) = self.take(lane) else {
            return false;
        };
        if self.held_by_check(&action, &batch) {
            return true;
        }
        match action {
            Action::Cargo { sub, tickets, packages, shape, exact, notes } => {
                let b = cargo::CargoBatch {
                    id: &batch,
                    sub: &sub,
                    tickets: &tickets,
                    packages: &packages,
                    shape: &shape,
                    exact,
                    notes: &notes,
                };
                cargo::run(self, &b)
            }
            Action::Build { binaries, release, tickets, notes } => {
                crate::runner::build::run(self, &batch, &binaries, release, &tickets, &notes)
            }
            Action::Run { ticket, notes } => crate::runner::job::run(self, &ticket, &notes),
            Action::RunBatch { tickets, notes } => crate::runner::batch::run(self, &batch, &tickets, &notes),
        }
        true
    }

    /// Tier 4 before a build: back to the queue when the check finds
    /// errors in others' changed files (never once a job waited its limit).
    fn held_by_check(&self, action: &Action, batch: &str) -> bool {
        let one;
        let tickets = match action {
            Action::Cargo { tickets, .. } | Action::Build { tickets, .. } => tickets,
            // A script that compiles and is not built by the queue first
            // (`prebuild` is the real build, and puts its errors itself).
            Action::Run { ticket, .. } if self.check_before_script(ticket) => {
                one = vec![ticket.clone()];
                &one
            }
            Action::Run { .. } | Action::RunBatch { .. } => return false,
        };
        let jobs: Vec<Job> = tickets.iter().filter_map(|t| self.store.job(t)).collect();
        let t = now();
        if jobs.iter().any(|j| t - j.submitted >= self.rules.runner.ready_wait_s as f64) {
            return false;
        }
        let graph = self.graph();
        let claims = Claims::load(&self.store);
        let decisions = BTreeMap::new();
        let ctx = Ctx {
            rules: &self.rules,
            jobs: &jobs,
            claims: &claims,
            graph: &graph,
            hold: None,
            now: t,
            decisions: &decisions,
            auto: &[],
            first: &Default::default(),
            exts: &self.exts,
        };
        let crates = jobs.iter().flat_map(|j| ctx.scope(j).crates).collect();
        let members = jobs.iter().map(|j| j.agent.clone()).collect();
        let (changed, _) = self.readiness();
        let blocks = crate::readiness::check::check(self, batch, tickets, &crates, &members, &changed);
        if blocks.is_empty() {
            return false;
        }
        crate::readiness::notify(&self.store, &blocks);
        *self.auto.lock().expect(POISONED) = None;
        let why: Vec<String> = blocks
            .iter()
            .map(|b| format!("{} ({}: {})", b.owner.as_deref().unwrap_or("unclaimed"), b.path, b.why))
            .collect();
        for tk in tickets {
            self.update(tk, |j| {
                j.requeue();
                j.waiting = Some(format!("waiting on {}", why.join(", ")));
                j.waiting_since = Some(t);
            });
        }
        true
    }

    /// A script job whose kind names the crates it compiles but has no `prebuild`.
    fn check_before_script(&self, ticket: &str) -> bool {
        let kind = self.store.job(ticket).and_then(|j| self.rules.kinds.get(&j.kind).cloned());
        kind.is_some_and(|k| k.compiles() && !k.prebuilds())
    }

    /// Ends a job: its exit, its notes, its time kept for estimates.
    pub fn finish(&self, ticket: &str, exit: &Exit, notes: Vec<String>) -> Option<Job> {
        let t = now();
        let job = self.update(ticket, |j| {
            j.notes.extend(notes);
            j.finish(exit, t);
            j.log = Some(self.store.results(ticket).join("log").to_string_lossy().into());
        })?;
        self.exec.completed(&job, &self.rules);
        // A stopped run's time is not how long the request takes.
        if matches!(job.status, Status::Passed | Status::Failed) && !matches!(exit, Exit::Stopped(_)) {
            let secs = t - job.started.unwrap_or(t);
            let key = crate::estimate::key(&job, &self.rules);
            let timing = Timing { kind: job.kind.clone(), key, secs, passed: exit.passed(), at: t };
            if let Err(e) = self.store.add_timing(&timing) {
                self.said(ticket, &e);
            }
        }
        Some(job)
    }

    pub fn cancel_file(&self, ticket: &str) -> PathBuf {
        self.store.results(ticket).join("cancel")
    }

    /// Written by the limits' watch to stop the job; its line is the exit.
    pub fn stop_file(&self, ticket: &str) -> PathBuf {
        self.store.results(ticket).join("stop")
    }
}

/// Whether the binary exists, and whether it is still the queue's build
/// (not rebuilt since by anyone else).
pub fn binary_state(path: &Path, built_at: Option<f64>) -> (bool, bool) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (false, false);
    };
    (true, built_at.is_some_and(|b| crate::store::mtime(&meta) <= b + 2.0))
}
