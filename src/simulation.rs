//! Read-only counterfactual scheduling. Inputs are recorded service times,
//! arrival times, workflow edges and current declarations. No clock, system
//! probe, command execution, queue updates or language-specific build model.
mod schedule;

use crate::config::Rules;
use crate::job::{Job, Status};
use crate::resources::Request;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    #[default]
    Priority,
    Fifo,
    Shortest,
}

/// Slots per lane, global CPU and memory (bytes). None leaves that dimension
/// uncapped. Explicit caps are the usable budget, after any owner reserve.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Scenario {
    /// None preserves each configured lane width.
    pub slots: Option<usize>,
    pub cpu: Option<usize>,
    pub memory: Option<u64>,
    pub policy: Policy,
}

impl Scenario {
    pub fn configured(rules: &Rules) -> Self {
        let b = rules.resources.clone().unwrap_or_default();
        Self {
            slots: None,
            cpu: b.cpu.map(|n| n.saturating_sub(b.reserve_cpu)),
            memory: (b.memory > 0).then(|| b.memory.saturating_sub(b.reserve_memory)),
            policy: Policy::Priority,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Metrics {
    pub elapsed_s: f64,
    pub mean_wait_s: f64,
    pub p95_wait_s: f64,
    pub peak_actions: usize,
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    pub tickets: usize,
    pub actions: usize,
    pub skipped: usize,
    pub fixed_dependencies: usize,
    pub observed: Metrics,
    pub baseline: Scenario,
    pub modeled: Option<Metrics>,
    pub baseline_error: Option<String>,
    pub scenario: Scenario,
    pub projected: Metrics,
}

impl Comparison {
    pub(crate) fn text(&self) -> String {
        let line = |m: &Metrics| {
            format!(
                "elapsed {:.3}s   mean wait {:.3}s   p95 wait {:.3}s   peak actions {}",
                m.elapsed_s, m.mean_wait_s, m.p95_wait_s, m.peak_actions
            )
        };
        let baseline = self.modeled.as_ref().map(line).or_else(|| self.baseline_error.clone()).unwrap_or_default();
        let delta = self
            .modeled
            .as_ref()
            .map(|m| {
                format!(
                    "\nChange from modeled baseline   elapsed {:+.3}s   p95 wait {:+.3}s",
                    self.projected.elapsed_s - m.elapsed_s,
                    self.projected.p95_wait_s - m.p95_wait_s
                )
            })
            .unwrap_or_default();
        format!(
            "{} timed tickets in {} actions, {} skipped, {} dependency times fixed\nObserved    {}\nModeled     {}\nProjected   {}{}\nFixed durations and batches. Current declarations only. No jobs executed.",
            self.tickets, self.actions, self.skipped, self.fixed_dependencies, line(&self.observed), baseline, line(&self.projected), delta
        )
    }
}

struct Action<'a> {
    first: &'a Job,
    lanes: BTreeMap<&'a str, usize>,
    priority: i32,
    need: Request,
    release: u64,
    start: u64,
    finish: u64,
    // Per-ticket arrivals and observed starts keep merged waits weighted.
    members: Vec<(u64, u64)>,
    parents: BTreeSet<usize>,
}

fn micros(s: f64) -> Option<u64> {
    Duration::try_from_secs_f64(s).ok()?.as_micros().try_into().ok()
}

fn timing(j: &Job) -> Option<(u64, u64, u64)> {
    if !j.status.done() || j.workflow.shared.is_some() {
        return None;
    }
    let (a, s, f) = (micros(j.submitted)?, micros(j.started?)?, micros(j.finished?)?);
    (a <= s && s <= f).then_some((a, s, f))
}

/// Keep completed, timed work. Preserve the original membership of each
/// merged action. Use the recorded completion for prerequisites outside the
/// modeled set (for example a cancellation before its first start).
pub fn compare(jobs: &[Job], rules: &Rules, scenario: Scenario) -> Result<Comparison, String> {
    let mut groups = BTreeMap::new();
    let mut indices = BTreeMap::new();
    let mut actions = Vec::<Action>::new();
    let mut by_ticket = BTreeMap::new();
    for j in jobs {
        by_ticket.insert(&j.ticket, j);
        let Some((a, s, f)) = timing(j) else { continue };
        let Some(k) = rules.kinds.get(&j.kind) else { continue };
        let need = Request::from_kind(k);
        let id = *groups.entry(j.batch.as_ref().unwrap_or(&j.ticket)).or_insert_with(|| {
            actions.push(Action {
                first: j,
                lanes: BTreeMap::new(),
                priority: k.priority(),
                need,
                release: a,
                start: s,
                finish: f,
                members: Vec::new(),
                parents: BTreeSet::new(),
            });
            actions.len() - 1
        });
        let action = &mut actions[id];
        // A merged action can span kinds or a later lane reconfiguration.
        // Reserve one slot on each affected lane for the full interval.
        action.lanes.insert(k.lane(), rules.lanes.get(k.lane()).map_or(1, |l| l.slots));
        action.members.push((a, s));
        action.need = action.need.merge(need);
        action.release = action.release.max(a);
        action.start = action.start.min(s);
        action.finish = action.finish.max(f);
        action.priority = action.priority.max(k.priority());
        if j.number() < action.first.number() {
            action.first = j;
        }
        indices.insert(&j.ticket, id);
    }
    if actions.is_empty() {
        return Err("no finished tickets with usable timings and current kinds".into());
    }
    let mut fixed_dependencies = 0;
    for j in jobs {
        let Some(&id) = indices.get(&j.ticket) else { continue };
        let action = &mut actions[id];
        for ticket in j.workflow.parents() {
            let parent =
                by_ticket.get(ticket).ok_or_else(|| format!("{} lacks recorded dependency {ticket}", j.ticket))?;
            let source =
                parent.workflow.shared.as_ref().filter(|_| parent.status != Status::Cancelled).unwrap_or(ticket);
            if let Some(&other) = indices.get(source) {
                if other == id {
                    return Err(format!("{} depends on its own batch", j.ticket));
                }
                action.parents.insert(other);
            } else {
                let at = parent.finished.and_then(micros).ok_or_else(|| format!("missing finish for {ticket}"))?;
                action.release = action.release.max(at);
                fixed_dependencies += 1;
            }
        }
    }
    let observed = schedule::metrics(&actions, None);
    let baseline = Scenario::configured(rules);
    let projected = schedule::run(&actions, scenario)?;
    let (modeled, baseline_error) = match schedule::run(&actions, baseline) {
        Ok(m) => (Some(m), None),
        Err(e) => (None, Some(e)),
    };
    Ok(Comparison {
        tickets: indices.len(),
        actions: actions.len(),
        skipped: jobs.len() - indices.len(),
        fixed_dependencies,
        observed,
        baseline,
        modeled,
        baseline_error,
        scenario,
        projected,
    })
}
