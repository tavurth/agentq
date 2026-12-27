//! Resource admission follows lane, hold, dependency and readiness checks.
//! Jobs declare costs per invocation. A shared coordinator is optional.
//! With no resource policy or yield in effect there is no machine probe.

mod activity;
mod config;
mod coordinator;
mod machine;
mod usage;
pub(crate) use usage::executor;

use crate::config::{Kind, Mode, Rules};
use crate::job::Job;
use crate::plan::{self, Ctx, Plan};
use crate::store::Store;
use coordinator::{Lease, Pool};
use machine::{machine, Machine};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) use activity::{interactive, Activity};
pub use activity::{manual_yield, set_yield};
pub use config::{validate, Budget, Disk, Gpu, Request};

/// Keep the cross-project reservation until the action returns or unwinds.
pub(crate) type Permit = Option<Lease>;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Reservation {
    project: String,
    tickets: Vec<String>,
    request: Request,
}

impl Reservation {
    fn new(store: &Store, rules: &Rules, jobs: &[Job], tickets: Vec<String>) -> Self {
        let request = jobs
            .iter()
            .filter(|j| tickets.contains(&j.ticket))
            .filter_map(|j| rules.kinds.get(&j.kind))
            .map(Request::from_kind)
            .fold(Request::default(), Request::merge);
        Self { project: store.root.display().to_string(), tickets, request }
    }
}

fn local(store: &Store, rules: &Rules) -> Vec<Reservation> {
    let mut groups = BTreeMap::<_, Vec<String>>::new();
    let pending = store.pending();
    for j in pending.iter().filter(|j| j.status.active()) {
        groups.entry(j.batch.as_ref().unwrap_or(&j.ticket)).or_default().push(j.ticket.clone());
    }
    groups.into_values().map(|tickets| Reservation::new(store, rules, &pending, tickets)).collect()
}

fn total(items: &[Reservation]) -> Request {
    items.iter().map(|i| i.request).fold(Request::default(), Request::add)
}

#[derive(Serialize)]
struct Capacity {
    cpu: usize,
    memory: Option<u64>,
    available_memory: Option<u64>,
}

impl Capacity {
    fn from_machine(machine: Machine, b: &Budget) -> Self {
        let memory = match (b.memory, machine.memory) {
            (0, n) => n,
            (cap, n) => Some(n.unwrap_or(cap).min(cap)),
        };
        Self {
            cpu: b.cpu.unwrap_or(machine.cpu).min(machine.cpu).saturating_sub(b.reserve_cpu),
            memory: memory.map(|m| m.saturating_sub(b.reserve_memory)),
            available_memory: machine.available_memory.map(|m| m.saturating_sub(b.reserve_memory)),
        }
    }

    /// Avoid charging allocated memory twice. Total reservations must fit
    /// the ceiling and the new request must fit current available memory.
    fn blocked(&self, used: Request, need: Request) -> Option<String> {
        if need.cpu > self.cpu.saturating_sub(used.cpu) {
            return Some(format!("needs {} CPUs, {} of {} reserved", need.cpu, used.cpu, self.cpu));
        }
        if self.memory.is_some_and(|m| need.memory > m.saturating_sub(used.memory)) {
            return Some(format!("needs {} bytes, {} bytes reserved", need.memory, used.memory));
        }
        if self.available_memory.is_some_and(|m| need.memory > m) {
            return Some(format!("needs {} bytes of available memory", need.memory));
        }
        if used.gpu != Gpu::None && need.gpu != Gpu::None && used.gpu.max(need.gpu) == Gpu::Exclusive {
            return Some("GPU reserved".into());
        }
        if need.disk == Disk::Heavy && used.disk == Disk::Heavy {
            return Some("heavy disk slot reserved".into());
        }
        None
    }
}

fn enabled(rules: &Rules) -> bool {
    rules.resources.is_some() || rules.kinds.values().any(|k| k.resources.is_some())
}

fn pool(rules: &Rules) -> Result<Option<Pool>, String> {
    rules
        .resources
        .as_ref()
        .and_then(|b| b.coordinator.as_deref())
        .map(Pool::open)
        .transpose()
        .map_err(|e| format!("shared resource coordinator: {e}"))
}

fn reservations(store: &Store, rules: &Rules, pool: Option<&Pool>) -> Vec<Reservation> {
    pool.map_or_else(|| local(store, rules), |p| p.reservations.clone())
}

fn heavy(kind: &Kind, need: Request) -> bool {
    kind.compiles()
        || matches!(kind.mode, Mode::Binary | Mode::Cargo)
        || need.cpu > 1
        || need.disk == Disk::Heavy
        || need.gpu != Gpu::None
}

fn yield_reason(interactive: bool) -> &'static str {
    if interactive {
        "yielding to interactive work"
    } else {
        "manual yield"
    }
}

/// Avoid repeating source checks for a request that always yields. Jobs
/// waiting solely on contention still re-evaluate their reservations.
pub(crate) fn still_yielding(job: &Job, rules: &Rules, interactive: bool) -> bool {
    job.waiting.as_deref().and_then(|s| s.strip_prefix("resources: ")) == Some(yield_reason(interactive))
        && rules.kinds.get(&job.kind).is_some_and(|k| heavy(k, Request::from_kind(k)))
}

/// The planner merges compatible actions using the largest reservation
/// per dimension. Each member must fit, so filtering once before replanning
/// also covers every combination it could choose from the remaining jobs.
pub(crate) fn admit(lane: &str, ctx: &Ctx, store: &Store, interactive: bool) -> (Plan, Permit) {
    let mut plan = plan::plan(lane, ctx);
    let yielding = interactive || manual_yield(store);
    if plan.action.is_none() || (!yielding && !enabled(ctx.rules)) {
        return (plan, None);
    }
    let pool = match pool(ctx.rules) {
        Ok(p) => p,
        Err(e) => {
            if let Some(action) = plan.action.take() {
                plan.waiting.extend(action.tickets().into_iter().map(|tk| (tk, e.clone())));
            }
            return (plan, None);
        }
    };
    let used = total(&reservations(store, ctx.rules, pool.as_ref()));
    let cap = Capacity::from_machine(machine(), &ctx.rules.resources.clone().unwrap_or_default());
    let waiting: BTreeSet<_> = plan.waiting.iter().map(|(ticket, _)| ticket).collect();
    let mut blocked = BTreeMap::new();
    for job in
        ctx.jobs.iter().filter(|j| j.status == crate::job::Status::Queued && !j.cancel && !waiting.contains(&j.ticket))
    {
        let Some((next, builds)) = plan::step(job, ctx.rules, ctx.decisions) else { continue };
        if next != lane {
            continue;
        }
        let kind = &ctx.rules.kinds[&job.kind];
        let need = Request::from_kind(kind);
        let reason = if yielding && (builds || heavy(kind, need) || used.cpu > 0) {
            Some(yield_reason(interactive).into())
        } else {
            cap.blocked(used, need)
        };
        if let Some(reason) = reason {
            blocked.insert(job.ticket.clone(), format!("resources: {reason}"));
        }
    }
    if !blocked.is_empty() {
        let remaining: Vec<_> = ctx.jobs.iter().filter(|j| !blocked.contains_key(&j.ticket)).cloned().collect();
        let next = Ctx { jobs: &remaining, hold: ctx.hold.clone(), ..*ctx };
        plan = plan::plan(lane, &next);
        plan.waiting.extend(blocked);
    }
    let (Some(pool), Some(action)) = (pool, &plan.action) else { return (plan, None) };
    let item = Reservation::new(store, ctx.rules, ctx.jobs, action.tickets());
    match pool.reserve(&item) {
        Ok(lease) => (plan, Some(lease)),
        Err(e) => {
            plan.waiting.extend(item.tickets.into_iter().map(|tk| (tk, format!("resource reservation: {e}"))));
            plan.action = None;
            (plan, None)
        }
    }
}

/// Show the capacity assumptions as well as what is actually reserved.
pub fn report(store: &Store, rules: &Rules, json: bool) -> Result<String, String> {
    let machine = machine();
    let cap = Capacity::from_machine(machine, &rules.resources.clone().unwrap_or_default());
    let items = reservations(store, rules, pool(rules)?.as_ref());
    let used = total(&items);
    let manual = manual_yield(store);
    let runner = crate::runner::running(store);
    let interactive = activity::detect(rules, runner);
    let live = usage::live(runner);
    let peaks = usage::history(store)?;
    let measure = rules.resources.as_ref().is_some_and(|b| b.measure);
    if json {
        return Ok(serde_json::json!({"enabled":enabled(rules),"machine":machine,"capacity":cap,"reserved":used,
            "reservations":items,"manual_yield":manual,"interactive":interactive,
            "runner":live.as_ref().map(|(r,_)|r),"children":live.as_ref().map(|(_,j)|j),"measure":measure,"sampled_peaks":peaks})
        .to_string());
    }
    let show = |n: Option<u64>| n.map_or("unknown".to_string(), |m| format!("{:.1} GiB", m as f64 / 1073741824.0));
    let mut s = format!("resource limits: {}; manual yield: {manual}; interactive: {interactive}\nCPU: {} reserved, {} budget, {} logical\nmemory: {} reserved, {} budget, {} available\nGPU: {:?}; disk: {:?}",
        if enabled(rules) {"on"} else {"off"},used.cpu,cap.cpu,machine.cpu,show(Some(used.memory)),show(cap.memory),show(machine.available_memory),used.gpu,used.disk);
    if let Some((r, j)) = live {
        s.push_str(&format!(
            "\nrunner: {:.1}% CPU, {} MiB RSS\nchildren: {} processes, {:.1}% CPU, {} MiB RSS",
            r.cpu_percent,
            r.rss_bytes >> 20,
            j.processes,
            j.cpu_percent,
            j.rss_bytes >> 20
        ));
    }
    if !peaks.is_empty() {
        s.push_str("\nrecent sampled peaks:");
        for peak in peaks.iter().take(5) {
            s.push_str(&format!(
                "\n  {} {}: {:.1}% CPU, {} MiB RSS ({} samples)",
                peak.tickets.join(","),
                peak.program,
                peak.cpu_percent,
                peak.rss_bytes >> 20,
                peak.samples
            ));
        }
    }
    if !items.is_empty() {
        s.push_str("\nreservations:");
    }
    for i in items {
        s.push_str(&format!(
            "\n  {} {}: {} CPUs, {}, GPU {:?}, disk {:?}",
            i.project,
            i.tickets.join(","),
            i.request.cpu,
            show(Some(i.request.memory)),
            i.request.gpu,
            i.request.disk
        ));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclusive_gpu_heavy_disk_and_headroom_are_independent() {
        let b = Budget { reserve_cpu: 2, reserve_memory: 128, ..Budget::default() };
        let m = Machine { cpu: 8, memory: Some(1024), available_memory: Some(512), load_1m: None };
        let cap = Capacity::from_machine(m, &b);
        let used = Request { cpu: 4, memory: 400, gpu: Gpu::Shared, disk: Disk::Heavy };
        let need = Request { cpu: 2, memory: 384, gpu: Gpu::Shared, disk: Disk::Normal };
        assert_eq!(cap.blocked(used, need), None);
        for over in [
            Request { cpu: 3, ..need },
            Request { memory: 385, ..need },
            Request { gpu: Gpu::Exclusive, ..need },
            Request { disk: Disk::Heavy, ..need },
        ] {
            assert!(cap.blocked(used, over).is_some());
        }
        assert!(cap.blocked(Request { memory: 513, ..used }, need).is_some());
    }
}
