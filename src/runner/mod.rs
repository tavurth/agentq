//! The runner: one process, guarded by a lock file, a thread a lane. Each
//! lane takes the queue as it is, asks the plan what to do next, and does
//! it; it exits after a while with nothing to do (`submit` starts it).

pub mod batch;
pub mod build;
pub mod cargo;
pub mod env;
pub mod job;
mod keep;
pub mod prebuild;
pub mod serve;
pub mod slots;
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
use crate::plan::{self, Action, Ctx};
use crate::readiness::Block;
use crate::store::{now, warn_once, Store, Timing};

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
            exts: Vec::new(),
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
        let records = fingerprint::records(&self.store);
        let mut current: BTreeMap<String, fingerprint::Snapshot> = BTreeMap::new();
        let mut out = BTreeMap::new();
        for j in jobs.iter().filter(|j| j.status == Status::Queued && !j.rebuilt) {
            let Some(kind) = self.rules.kinds.get(&j.kind).filter(|k| k.on_binary()) else {
                continue;
            };
            let Some(bin) = &kind.binary else { continue };
            let path = bin.path();
            let snap = current.entry(path.clone()).or_insert_with(|| {
                fingerprint::snapshot(&self.store, &self.root, &fingerprint::inputs(&self.root, bin, graph))
            });
            let asked = kind.binary_needs.as_deref().or(j.needs.as_deref()).unwrap_or(&kind.default_needs);
            let needs = Needs::parse(asked).unwrap_or(Needs::Built);
            let (exists, valid) = binary_state(&self.root.join(&path), records.get(&path).map(|r| r.built_at));
            out.insert(j.ticket.clone(), fingerprint::decide(&needs, exists, records.get(&path), valid, snap, graph));
        }
        out
    }

    /// One look at the queue for `lane`; whether it did anything.
    pub fn tick(&self, lane: &str) -> bool {
        let Some((action, batch)) = self.take(lane) else {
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
        let blocks = crate::readiness::check::check(self, batch, &crates, &members, &changed);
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
            });
        }
        true
    }

    /// A script job whose kind names the crates it compiles but has no `prebuild`.
    fn check_before_script(&self, ticket: &str) -> bool {
        let kind = self.store.job(ticket).and_then(|j| self.rules.kinds.get(&j.kind).cloned());
        kind.is_some_and(|k| k.compiles() && !k.prebuilds())
    }

    /// Under the lock: the plan's next action for the lane, its jobs marked
    /// started. None when the lock cannot be taken or the action's jobs
    /// cannot be marked (said once): the lane looks again at its next turn.
    fn take(&self, lane: &str) -> Option<(Action, String)> {
        let graph = self.graph();
        let (_, auto) = self.readiness();
        let g = self
            .store
            .lock()
            .map_err(|e| warn_once(&format!("run: no job starts until the state lock can be taken: {e}")))
            .ok()?;
        let t = now();
        let mut jobs = self.store.jobs();
        let decisions = self.decisions(&jobs, &graph);
        for j in jobs.iter_mut().filter(|j| j.status == Status::Queued) {
            if let Some(Decision::Fail(why)) = decisions.get(&j.ticket) {
                j.notes.push(why.clone());
                j.finish(&Exit::NotRun(why.clone()), t);
                self.write_job(j);
            }
        }
        let claims = Claims::load(&self.store);
        for j in jobs.iter_mut().filter(|j| j.status == Status::Queued) {
            let Some(why) = j.blocked.as_ref().and_then(|b| prebuild::freed(self, b, &claims)) else { continue };
            j.blocked = None;
            j.waiting = None;
            j.notes.push(why);
            self.write_job(j);
        }
        let hold = self.store.hold(self.rules.hold.max_s, t).map(|h| h.reason);
        let first = crate::priority::Grants::load(&self.store).first(t);
        let ctx = Ctx {
            rules: &self.rules,
            jobs: &jobs,
            claims: &claims,
            graph: &graph,
            hold,
            now: t,
            decisions: &decisions,
            auto: &auto,
            first: &first,
            exts: &self.exts,
        };
        let p = plan::plan(lane, &ctx);
        let waiting: BTreeMap<&str, &str> = p.waiting.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        for j in plan::order(&jobs, &self.rules, &first) {
            if plan::step(j, &self.rules, &decisions).is_none_or(|(l, _)| l != lane) {
                continue;
            }
            let w = waiting.get(j.ticket.as_str()).map(|s| s.to_string());
            if j.waiting != w {
                let mut j = j.clone();
                j.waiting = w;
                self.write_job(&j);
            }
        }
        let action = p.action?;
        let batch = self
            .store
            .next_batch(&g)
            .map_err(|e| warn_once(&format!("run: no job starts until the batch counter can be kept: {e}")))
            .ok()?;
        let (tickets, status) = match &action {
            Action::Cargo { tickets, .. } | Action::Build { tickets, .. } => (tickets.clone(), Status::Building),
            Action::Run { ticket, .. } => (vec![ticket.clone()], Status::Running),
            Action::RunBatch { tickets, .. } => (tickets.clone(), Status::Running),
        };
        for tk in &tickets {
            let _ = std::fs::remove_file(self.stop_file(tk));
            if let Some(mut j) = self.store.job(tk) {
                if status == Status::Running {
                    j.running_since = Some(t);
                }
                j.status = status;
                j.started.get_or_insert(t);
                j.batch = Some(batch.clone());
                j.waiting = None;
                // Not run unless marked: another look would start it again.
                if !self.write_job(&j) {
                    return None;
                }
            }
        }
        Some((action, batch))
    }

    /// Ends a job: its exit, its notes, its time kept for estimates.
    pub fn finish(&self, ticket: &str, exit: &Exit, notes: Vec<String>) -> Option<Job> {
        let t = now();
        let job = self.update(ticket, |j| {
            j.notes.extend(notes);
            j.finish(exit, t);
            j.log = Some(self.store.results(ticket).join("log").to_string_lossy().into());
        })?;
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
