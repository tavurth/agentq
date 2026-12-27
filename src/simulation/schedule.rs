use super::{Action, Metrics, Policy, Scenario};
use crate::resources::{Disk, Gpu, Request};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

type Cost<'a> = (&'a BTreeMap<&'a str, usize>, usize, u64, Gpu, Disk);
type Rank = (Reverse<i32>, u64, u64, usize);

fn rank(policy: Policy, action: &Action, id: usize) -> Rank {
    let (priority, duration) = match policy {
        Policy::Priority => (action.priority, 0),
        Policy::Fifo => (0, 0),
        Policy::Shortest => (0, action.finish - action.start),
    };
    (Reverse(priority), duration, action.first.number(), id)
}

#[derive(Default)]
struct Active<'a> {
    lanes: BTreeMap<&'a str, usize>,
    cpu: u128,
    memory: u128,
    shared: usize,
    exclusive: bool,
    heavy: bool,
}

impl<'a> Active<'a> {
    fn fits(&self, a: &Action, cap: Scenario) -> bool {
        let r = a.need;
        a.lanes.iter().all(|(lane, &width)| self.lanes.get(lane).copied().unwrap_or(0) < cap.slots.unwrap_or(width))
            && cap.cpu.is_none_or(|n| self.cpu + r.cpu as u128 <= n as u128)
            && cap.memory.is_none_or(|n| self.memory + r.memory as u128 <= n as u128)
            && (r.disk != Disk::Heavy || !self.heavy)
            && (r.gpu == Gpu::None || !self.exclusive)
            && (r.gpu != Gpu::Exclusive || self.shared == 0)
    }

    fn update(&mut self, a: &Action<'a>, start: bool) {
        let Request { cpu, memory, gpu, disk } = a.need;
        for &name in a.lanes.keys() {
            let lane = self.lanes.entry(name).or_default();
            if start {
                *lane += 1;
            } else {
                *lane -= 1;
            }
        }
        if start {
            self.cpu += cpu as u128;
            self.memory += memory as u128;
            self.shared += usize::from(gpu == Gpu::Shared);
        } else {
            self.cpu -= cpu as u128;
            self.memory -= memory as u128;
            self.shared -= usize::from(gpu == Gpu::Shared);
        }
        if gpu == Gpu::Exclusive {
            self.exclusive = start;
        }
        if disk == Disk::Heavy {
            self.heavy = start;
        }
    }
}

/// Only one candidate per distinct lane/cost needs a fit check. The next
/// decision occurs on an arrival or completion, never on a polling tick.
pub(super) fn run(actions: &[Action], cap: Scenario) -> Result<Metrics, String> {
    if cap.slots == Some(0) {
        return Err("slots must be positive".into());
    }
    let mut arrivals = BinaryHeap::new();
    let mut ends = BinaryHeap::new();
    let mut ready = BTreeMap::<Cost<'_>, BTreeSet<Rank>>::new();
    let mut running = Active::default();
    let mut children = vec![Vec::new(); actions.len()];
    let mut remaining = Vec::new();
    let mut starts = vec![0; actions.len()];
    for (id, a) in actions.iter().enumerate() {
        if !running.fits(a, cap) {
            return Err(format!(
                "{} exceeds the budget ({} CPUs, {} bytes required)",
                a.first.ticket, a.need.cpu, a.need.memory
            ));
        }
        if a.parents.is_empty() {
            arrivals.push(Reverse((a.release, id)));
        }
        remaining.push(a.parents.len());
        for &p in &a.parents {
            children[p].push(id);
        }
    }
    let mut done = 0;
    while done < actions.len() {
        let next = arrivals.peek().into_iter().chain(ends.peek()).map(|Reverse((at, _))| *at).min();
        let now = next.ok_or("cycle in historical dependencies")?;
        while let Some(Reverse((at, id))) = ends.peek().copied() {
            if at > now {
                break;
            }
            ends.pop();
            running.update(&actions[id], false);
            done += 1;
            for &child in &children[id] {
                remaining[child] -= 1;
                if remaining[child] == 0 {
                    arrivals.push(Reverse((now.max(actions[child].release), child)));
                }
            }
        }
        while let Some(Reverse((at, id))) = arrivals.peek().copied() {
            if at > now {
                break;
            }
            arrivals.pop();
            let a = &actions[id];
            let r = a.need;
            let cost = (&a.lanes, r.cpu, r.memory, r.gpu, r.disk);
            ready.entry(cost).or_default().insert(rank(cap.policy, a, id));
        }
        while let Some((_, _, _, id)) = ready
            .values_mut()
            .filter(|set| set.first().is_some_and(|key| running.fits(&actions[key.3], cap)))
            .min_by_key(|set| set.first().copied())
            .and_then(BTreeSet::pop_first)
        {
            let a = &actions[id];
            running.update(a, true);
            starts[id] = now;
            let end = now.checked_add(a.finish - a.start).ok_or("projected time overflow")?;
            ends.push(Reverse((end, id)));
            if end == now {
                break;
            }
        }
    }
    Ok(metrics(actions, Some(&starts)))
}

pub(super) fn metrics(actions: &[Action], starts: Option<&[u64]>) -> Metrics {
    let mut waits = Vec::new();
    let mut change = Vec::new();
    let mut origin = u64::MAX;
    let mut last = 0;
    for (id, a) in actions.iter().enumerate() {
        let start = starts.map_or(a.start, |s| s[id]);
        let end = start + (a.finish - a.start);
        last = last.max(end);
        if end > start {
            change.extend([(start, 1i64), (end, -1)]);
        }
        for &(arrival, actual) in &a.members {
            origin = origin.min(arrival);
            waits.push(starts.map_or(actual, |_| start) - arrival);
        }
    }
    // At the same instant, departures free their slots before arrivals.
    change.sort_unstable();
    let (mut peak, mut used) = (0, 0);
    for (_, delta) in change {
        used += delta;
        peak = peak.max(used);
    }
    waits.sort_unstable();
    let seconds = |us: u64| us as f64 / 1e6;
    Metrics {
        elapsed_s: seconds(last - origin),
        mean_wait_s: waits.iter().map(|&w| w as u128).sum::<u128>() as f64 / waits.len() as f64 / 1e6,
        p95_wait_s: seconds(waits[(waits.len() * 95).div_ceil(100) - 1]),
        peak_actions: peak as usize,
    }
}
