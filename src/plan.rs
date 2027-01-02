//! What a lane does next, decided from the queue as it is: pure, so the
//! tests can ask it anything. Cargo requests of one shape merge; binaries
//! whose sources have not moved run at once; a build waits on another
//! agent's unready claim in a crate it compiles, up to a limit.

use std::collections::{BTreeMap, BTreeSet};

use crate::cargo::args::{self as cargo_args, CargoRequest};
use crate::claims::{inside, rust_input, Claims};
use crate::config::{Binary, Mode, Rules};
use crate::extension::Extension;
use crate::fingerprint::Decision;
use crate::graph::Graph;
use crate::job::{Job, Status};
use crate::readiness::Block;

pub struct Ctx<'a> {
    pub rules: &'a Rules,
    pub jobs: &'a [Job],
    pub claims: &'a Claims,
    pub graph: &'a Graph,
    /// The hold's reason, while one is on.
    pub hold: Option<String>,
    pub now: f64,
    /// Each queued binary job's freshness, by ticket.
    pub decisions: &'a BTreeMap<String, Decision>,
    /// Changed files found not ready (tiers 1, 2 and 4).
    pub auto: &'a [Block],
    /// Agents the owner gave priority: their jobs go first.
    pub first: &'a BTreeSet<String>,
    /// The project's handlers of custom kinds.
    pub exts: &'a [Box<dyn Extension>],
}

/// What a job reads: workspace crates (with cargo) and paths from the root.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scope {
    pub crates: BTreeSet<String>,
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// One cargo invocation for every ticket. `exact`: built with
    /// `--message-format=json` and, for tests, `--no-run` and each
    /// requester's test binaries run apart; otherwise the request as typed.
    Cargo {
        sub: String,
        tickets: Vec<String>,
        packages: Vec<String>,
        shape: Vec<String>,
        exact: bool,
        notes: Vec<String>,
    },
    /// One `cargo build` of the binaries these tickets need.
    Build { binaries: Vec<Binary>, release: bool, tickets: Vec<String>, notes: Vec<String> },
    /// A ticket's own run: its binary (built) or its script.
    Run { ticket: String, notes: Vec<String> },
    /// Several tickets' asks of one binary in one process (`BatchRule`).
    RunBatch { tickets: Vec<String>, notes: Vec<String> },
}

impl Action {
    /// The tickets it is for.
    pub fn tickets(&self) -> Vec<String> {
        match self {
            Action::Cargo { tickets, .. } | Action::Build { tickets, .. } | Action::RunBatch { tickets, .. } => {
                tickets.clone()
            }
            Action::Run { ticket, .. } => vec![ticket.clone()],
        }
    }

    /// Whether it compiles (its jobs are building), not runs.
    pub fn builds(&self) -> bool {
        matches!(self, Action::Cargo { .. } | Action::Build { .. })
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub action: Option<Action>,
    /// Queued tickets of the lane that cannot start yet, and why.
    pub waiting: Vec<(String, String)>,
}

/// What a queued job does next and in which lane: (lane, builds first).
pub fn step<'r>(job: &Job, rules: &'r Rules, decisions: &BTreeMap<String, Decision>) -> Option<(&'r str, bool)> {
    let kind = rules.kinds.get(&job.kind)?;
    match kind.mode {
        Mode::Cargo => Some((rules.build_lane(), true)),
        _ if !kind.on_binary() || job.rebuilt => Some((kind.lane(), false)),
        _ => match decisions.get(&job.ticket)? {
            Decision::Run => Some((kind.lane(), false)),
            Decision::Build(_) => Some((rules.build_lane(), true)),
            Decision::Fail(_) => None,
        },
    }
}

/// Queued jobs, first to go first: the owner's priority agents, then the
/// kind's priority, then ticket.
pub fn order<'a>(jobs: &'a [Job], rules: &Rules, first: &BTreeSet<String>) -> Vec<&'a Job> {
    let mut q: Vec<&Job> = jobs.iter().filter(|j| j.status == Status::Queued && !j.cancel).collect();
    q.sort_by_key(|j| (!first.contains(&j.agent), -rules.kinds.get(&j.kind).map_or(0, |k| k.priority()), j.number()));
    q
}

enum Gate {
    Go(Option<String>),
    Wait(String),
}

/// What a job's next step reads: compile inputs, run-time files, or both.
#[derive(Clone, Copy)]
struct Reads {
    compiles: bool,
    runs: bool,
}

impl Ctx<'_> {
    /// What a job compiles (or, for a run, reads beside its binary): its
    /// crates, and the paths its kind says it reads. A script in a project
    /// with no cargo reads the whole tree unless its kind says otherwise.
    pub fn scope(&self, job: &Job) -> Scope {
        let Some(kind) = self.rules.kinds.get(&job.kind) else {
            return Scope::default();
        };
        let cargo = self.rules.cargo.is_some();
        let crates = match kind.mode {
            Mode::Cargo => {
                let req = cargo_args::parse(&job.args);
                match req.packages.is_empty() {
                    true => self.graph.packages.keys().cloned().collect(),
                    false => self.graph.closure(&req.packages, kind.cargo.as_deref() == Some("test")),
                }
            }
            Mode::Binary => {
                self.graph.closure(&[kind.binary.as_ref().map(|b| b.package.clone()).unwrap_or_default()], false)
            }
            Mode::Script => self.graph.closure(&kind.packages, true),
            Mode::Custom => BTreeSet::new(),
        };
        let everything = kind.mode == Mode::Script && !cargo;
        let paths = kind.reads.clone().unwrap_or_else(|| if everything { vec![String::new()] } else { Vec::new() });
        Scope { crates, paths }
    }

    /// Whether a claim touches what a job reads; with cargo, a build
    /// counts only compile inputs and a run only what is read at run time.
    fn touches(&self, path: &str, scope: &Scope, runtime: bool) -> bool {
        let dir_hit = |d: &str| inside(path, d) || inside(d, path);
        if scope.paths.iter().any(|d| dir_hit(d)) {
            return true;
        }
        let Some(cargo) = &self.rules.cargo else {
            return false;
        };
        if !runtime && !rust_input(path, &cargo.runtime_dirs) {
            return false;
        }
        if !runtime && (path == "Cargo.toml" || path == "Cargo.lock") {
            return true;
        }
        // A run reads data, never the sources its binary was built from.
        let compiled_file = path.ends_with(".rs") || path.ends_with("Cargo.toml") || path.ends_with("Cargo.lock");
        if runtime && compiled_file {
            return false;
        }
        scope.crates.iter().filter_map(|c| self.graph.packages.get(c)).any(|p| dir_hit(&p.dir))
            || (runtime && cargo.shared_runtime.iter().any(|d| dir_hit(d)))
    }

    /// Whether a path is read by a job that builds (`compiles`), runs
    /// (`runs`), or both (a script that compiles what it runs).
    fn reads(&self, path: &str, scope: &Scope, r: Reads) -> bool {
        (r.compiles && self.touches(path, scope, false)) || (r.runs && self.touches(path, scope, true))
    }

    fn gate(&self, scope: &Scope, members: &BTreeSet<&str>, oldest: f64, r: Reads) -> Gate {
        let blocking: Vec<String> = self
            .claims
            .unready()
            .filter(|c| !members.contains(c.agent.as_str()) && self.reads(&c.path, scope, r))
            .map(|c| format!("{} ({} unready)", c.agent, c.path))
            .chain(
                self.auto
                    .iter()
                    .filter(|b| {
                        b.owner.as_deref().is_none_or(|o| !members.contains(o)) && self.reads(&b.path, scope, r)
                    })
                    .map(|b| format!("{} ({}: {})", b.owner.as_deref().unwrap_or("unclaimed"), b.path, b.why)),
            )
            .collect();
        if blocking.is_empty() {
            return Gate::Go(None);
        }
        let waited = (self.now - oldest).max(0.0) as u64;
        let limit = self.rules.runner.ready_wait_s;
        if waited >= limit {
            return Gate::Go(Some(format!(
                "started after waiting {waited} s on unready claims: {}; errors there may not be yours",
                blocking.join(", ")
            )));
        }
        Gate::Wait(format!("waiting on {} (starts anyway after {limit} s)", blocking.join(", ")))
    }

    /// Neither agent has a file not ready (claimed unready, or found so) in
    /// what the other's run reads: their asks may share one process.
    fn compatible_at_run(&self, a: &Job, b: &Job) -> bool {
        let hits = |x: &Job, y: &Job| {
            let scope = self.scope(y);
            let own = |owner: &str| owner == x.agent;
            self.claims.unready().any(|c| own(&c.agent) && self.touches(&c.path, &scope, true))
                || self.auto.iter().any(|k| k.owner.as_deref().is_some_and(own) && self.touches(&k.path, &scope, true))
        };
        a.agent == b.agent || (!hits(a, b) && !hits(b, a))
    }

    /// No agent among `a` has an unready Rust claim in what `b` compiles, and back.
    fn compatible(&self, a: &Job, b: &Job) -> bool {
        let hits = |x: &Job, y: &Job| {
            let scope = self.scope(y);
            self.claims.unready().any(|c| c.agent == x.agent && self.touches(&c.path, &scope, false))
        };
        a.agent == b.agent || (!hits(a, b) && !hits(b, a))
    }
}

pub fn plan(lane: &str, ctx: &Ctx) -> Plan {
    ranked(lane, ctx, &Default::default())
}

pub(crate) fn ranked(lane: &str, ctx: &Ctx, history: &crate::resources::profile::History) -> Plan {
    let mut out = Plan::default();
    let mut queued: Vec<&Job> = order(ctx.jobs, ctx.rules, ctx.first)
        .into_iter()
        .filter(|j| step(j, ctx.rules, ctx.decisions).is_some_and(|(l, _)| l == lane))
        .collect();
    history.sort(&mut queued, ctx.rules, ctx.first, ctx.now);
    if let Some(reason) = ctx.hold.as_ref().filter(|_| ctx.rules.held_lane(lane)) {
        out.waiting = queued.iter().map(|j| (j.ticket.clone(), format!("held: {reason}"))).collect();
        return out;
    }
    let mut ready: Vec<(&Job, Option<String>)> = Vec::new();
    for j in &queued {
        if let Some((reason, why)) = ctx.hold.as_ref().zip(held_anyway(j, ctx.rules, ctx.exts)) {
            out.waiting.push((j.ticket.clone(), format!("held: {reason} ({why})")));
            continue;
        }
        if let Some(b) = &j.blocked {
            out.waiting.push((j.ticket.clone(), b.waiting_line()));
            continue;
        }
        let builds = step(j, ctx.rules, ctx.decisions).is_some_and(|(_, b)| b);
        let members = BTreeSet::from([j.agent.as_str()]);
        let compiles = builds || ctx.rules.kinds.get(&j.kind).is_some_and(|k| k.compiles());
        match ctx.gate(&ctx.scope(j), &members, j.submitted, Reads { compiles, runs: !builds }) {
            Gate::Go(note) => ready.push((j, note)),
            Gate::Wait(why) => out.waiting.push((j.ticket.clone(), why)),
        }
    }
    let Some((first, note)) = ready.first().cloned() else {
        return out;
    };
    let kind = &ctx.rules.kinds[&first.kind];
    let builds = step(first, ctx.rules, ctx.decisions).is_some_and(|(_, b)| b);
    out.action = Some(match (kind.mode, builds) {
        (Mode::Cargo, _) => cargo_action(first, &ready, ctx),
        (_, true) => build_action(first, &ready, ctx),
        _ => run_batch_action(first, &ready, ctx)
            .unwrap_or_else(|| Action::Run { ticket: first.ticket.clone(), notes: note.into_iter().collect() }),
    });
    out
}

/// A job its kind (`hold_unless`) or its handler keeps waiting under a hold in any lane: why.
pub(crate) fn held_anyway(job: &Job, rules: &Rules, exts: &[Box<dyn Extension>]) -> Option<String> {
    let kind = rules.kinds.get(&job.kind)?;
    kind.held_anyway(&job.args).or_else(|| crate::extension::of(exts, kind)?.held(job, kind))
}

fn cargo_action(first: &Job, ready: &[(&Job, Option<String>)], ctx: &Ctx) -> Action {
    let kind = &ctx.rules.kinds[&first.kind];
    let req = cargo_args::parse(&first.args);
    let mut batch: Vec<(&Job, CargoRequest)> = vec![(first, req.clone())];
    let mut notes: Vec<String> = Vec::new();
    if req.mergeable && kind.batchable && !first.solo {
        for (j, _) in ready.iter().skip(1) {
            let r = cargo_args::parse(&j.args);
            let same = j.kind == first.kind && r.mergeable && !j.solo && r.shape_key() == req.shape_key();
            if same && batch.iter().all(|(b, _)| ctx.compatible(b, j)) {
                batch.push((j, r));
            }
        }
    }
    if let Some(why) = &req.alone_because {
        notes.push(format!("run as typed, not merged: {why}"));
    }
    notes.extend(
        ready.iter().filter(|(j, _)| batch.iter().any(|(b, _)| b.ticket == j.ticket)).filter_map(|(_, n)| n.clone()),
    );
    let mut packages: Vec<String> = batch.iter().flat_map(|(_, r)| r.packages.clone()).collect();
    packages.sort();
    packages.dedup();
    Action::Cargo {
        sub: kind.cargo.clone().unwrap_or_default(),
        tickets: batch.iter().map(|(j, _)| j.ticket.clone()).collect(),
        packages,
        shape: req.shape.clone(),
        exact: req.mergeable,
        notes,
    }
}

fn build_action(first: &Job, ready: &[(&Job, Option<String>)], ctx: &Ctx) -> Action {
    let bin_of = |j: &Job| ctx.rules.kinds[&j.kind].binary.clone();
    let release = bin_of(first).is_some_and(|b| b.release);
    let mut batch: Vec<&Job> = vec![first];
    for (j, _) in ready.iter().skip(1) {
        let needs_build = step(j, ctx.rules, ctx.decisions).is_some_and(|(_, b)| b);
        let same = ctx.rules.kinds[&j.kind].on_binary() && bin_of(j).is_some_and(|b| b.release == release);
        if needs_build && same && batch.iter().all(|b| ctx.compatible(b, j)) {
            batch.push(j);
        }
    }
    let mut binaries: Vec<Binary> = batch.iter().filter_map(|j| bin_of(j)).collect();
    binaries.sort();
    binaries.dedup();
    let notes = ready
        .iter()
        .filter(|(j, _)| batch.iter().any(|b| b.ticket == j.ticket))
        .filter_map(|(_, n)| n.clone())
        .collect();
    Action::Build { binaries, release, tickets: batch.iter().map(|j| j.ticket.clone()).collect(), notes }
}

/// The first ready run and the ready runs of its kind that may share its
/// process, in queue order up to the kind's `batch.max`; none when it runs alone.
fn run_batch_action(first: &Job, ready: &[(&Job, Option<String>)], ctx: &Ctx) -> Option<Action> {
    let kind = &ctx.rules.kinds[&first.kind];
    let rule = kind.batch.as_ref()?;
    let runs_now = |j: &Job| step(j, ctx.rules, ctx.decisions).is_some_and(|(_, builds)| !builds);
    let fits = |j: &Job| j.kind == first.kind && !j.solo && runs_now(j) && rule.takes(&j.args);
    if !fits(first) {
        return None;
    }
    let mut batch: Vec<&Job> = vec![first];
    for (j, _) in ready.iter().skip(1) {
        if batch.len() >= rule.max {
            break;
        }
        if fits(j) && batch.iter().all(|b| ctx.compatible_at_run(b, j)) {
            batch.push(j);
        }
    }
    if batch.len() < 2 {
        return None;
    }
    let notes = ready
        .iter()
        .filter(|(j, _)| batch.iter().any(|b| b.ticket == j.ticket))
        .filter_map(|(_, n)| n.clone())
        .collect();
    Some(Action::RunBatch { tickets: batch.iter().map(|j| j.ticket.clone()).collect(), notes })
}
