//! A bounded, per-kind estimate from the queue's own recent observations.
//! Admission consumes an immutable snapshot. Updating history cannot change
//! what an already running action reserved.

use super::{usage, Capacity, Request, Rules, Store};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const MIN: usize = 3;
const WINDOW: usize = 20;

#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct Estimate {
    pub tickets: usize,
    pub cpu: usize,
    pub memory: u64,
}

pub(super) type Estimates = BTreeMap<String, Estimate>;

/// Input comes newest first. Collapse separate processes and retries of
/// one ticket so a long pipeline cannot provide its own entire history.
pub(super) fn estimates(peaks: &[usage::Peak]) -> Estimates {
    let mut samples = BTreeMap::<&str, BTreeMap<&str, (usize, u64)>>::new();
    for p in peaks {
        let (Some(kind), [ticket]) = (&p.kind, p.tickets.as_slice()) else { continue };
        if p.samples == 0 || !p.cpu_percent.is_finite() || p.cpu_percent < 0.0 {
            continue;
        }
        let recent = samples.entry(kind).or_default();
        if recent.len() == WINDOW && !recent.contains_key(ticket.as_str()) {
            continue;
        }
        let (cpu, memory) = recent.entry(ticket).or_default();
        *cpu = (*cpu).max((p.cpu_percent / 100.0).ceil() as usize);
        *memory = (*memory).max(p.rss_bytes);
    }
    samples
        .into_iter()
        .map(|(kind, recent)| {
            let tickets = recent.len();
            let (mut cpu, mut memory): (Vec<_>, Vec<_>) = recent.into_values().unzip();
            let i = (9 * tickets).div_ceil(10) - 1;
            let cpu = *cpu.select_nth_unstable(i).1;
            let memory = *memory.select_nth_unstable(i).1;
            (kind.to_owned(), Estimate { tickets, cpu, memory })
        })
        .collect()
}

#[derive(Serialize)]
pub(super) struct Cost {
    pub declared: Request,
    pub observed_p90: Option<Estimate>,
    pub recommended: Request,
    pub effective: Request,
}

impl Cost {
    /// RSS can double-count shared pages. When idle, enforce live memory
    /// headroom for the declared floor, but retain the full reservation
    /// against later admissions. A prediction alone cannot starve work.
    pub fn blocked(&self, cap: &Capacity, used: Request) -> Option<String> {
        let mut need = self.effective;
        if used.cpu == 0 {
            need.memory = self.declared.memory;
        }
        cap.blocked(used, need)
    }

    pub fn new(declared: Request, estimate: Option<Estimate>, cap: &Capacity, learn: bool) -> Self {
        let mut recommended = declared;
        if let Some(p) = estimate.filter(|p| p.tickets >= MIN) {
            // A single large observation must never make the job impossible.
            // Always keep project minima, even a deliberate oversize request.
            recommended.cpu = declared.cpu.max(p.cpu.min(cap.cpu));
            recommended.memory = declared.memory.max(p.memory.min(cap.memory.unwrap_or(u64::MAX)));
        }
        Self { declared, observed_p90: estimate, recommended, effective: if learn { recommended } else { declared } }
    }
}

pub(super) fn costs(rules: &Rules, cap: &Capacity, estimates: &Estimates) -> BTreeMap<String, Cost> {
    let learn = rules.resources.as_ref().is_some_and(|b| b.learn);
    rules
        .kinds
        .iter()
        .map(|(name, kind)| {
            let cost = Cost::new(cap.declared(kind), estimates.get(name).copied(), cap, learn);
            (name.clone(), cost)
        })
        .collect()
}

// A process normally serves one queue. Cache one compact summary across
// lanes and contention retries. History is atomically replaced at completion.
struct Snapshot {
    key: (PathBuf, SystemTime, u64),
    estimates: Arc<Estimates>,
}

pub(super) fn current(store: &Store) -> Arc<Estimates> {
    static CACHE: Mutex<Option<Snapshot>> = Mutex::new(None);
    let path = store.path(usage::FILE);
    let stamp = path.metadata().and_then(|m| Ok((path, m.modified()?, m.len()))).ok();
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let (Some(old), Some(key)) = (cache.as_ref(), &stamp)
        && old.key == *key
    {
        return old.estimates.clone();
    }
    let estimates = match usage::history(store) {
        Ok(history) => Arc::new(estimates(&history)),
        Err(e) => {
            crate::store::warn_once(&e);
            Arc::default()
        }
    };
    *cache = stamp.map(|key| Snapshot { key, estimates: estimates.clone() });
    estimates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::{Disk, Gpu};

    fn sample(id: usize, cpu: f64, rss_bytes: u64) -> usage::Peak {
        usage::Peak {
            kind: Some("encode".into()),
            tickets: vec![format!("t{id}")],
            cpu_percent: cpu,
            rss_bytes,
            samples: 1,
            ..Default::default()
        }
    }

    #[test]
    fn latest_distinct_tickets_have_independent_cpu_and_memory_quantiles() {
        let mut history: Vec<_> = (1..=20).map(|id| sample(id, id as f64 * 100.0, 21 - id as u64)).collect();
        history.push(sample(21, 9000.0, 1000)); // outside window
        history.push(sample(1, 1800.1, 1)); // second phase on the first ticket
        history.push(usage::Peak { tickets: vec!["t1".into(), "t2".into()], ..sample(1, 4000.0, 4000) });
        history.push(usage::Peak { kind: None, ..sample(2, 4000.0, 4000) });
        history.push(usage::Peak { samples: 0, ..sample(3, 4000.0, 4000) });
        let est = estimates(&history)["encode"];
        assert_eq!((est.tickets, est.cpu, est.memory), (20, 19, 18));
    }

    #[test]
    fn idle_admission_checks_memory_floor_even_when_estimate_exceeds_headroom() {
        let cap = Capacity { cpu: 4, memory: Some(1024), available_memory: Some(256) };
        let sample = Estimate { tickets: 3, cpu: 1, memory: 512 };
        let cost = |memory| Cost::new(Request { cpu: 1, memory, ..Request::default() }, Some(sample), &cap, true);
        assert_eq!(cost(128).blocked(&cap, Request::default()), None);
        assert!(cost(257).blocked(&cap, Request::default()).is_some());
        let active = Request { cpu: 1, ..Request::default() };
        assert!(cost(128).blocked(&cap, active).is_some());
    }

    #[test]
    fn preserve_declared_minima_and_limit_inferred_increases() {
        let cap = Capacity { cpu: 8, memory: Some(1024), available_memory: Some(256) };
        let declared = Request { cpu: 2, memory: 128, gpu: Gpu::Exclusive, disk: Disk::Heavy };
        let high = Estimate { tickets: 3, cpu: 90, memory: 4096 };
        let low = Estimate { tickets: 3, cpu: 1, memory: 1 };
        let learned = |p| Cost::new(declared, Some(p), &cap, true).effective;
        let r = learned(high);
        assert_eq!((r.cpu, r.memory, r.gpu, r.disk), (8, 1024, Gpu::Exclusive, Disk::Heavy));
        for unchanged in [
            learned(low),
            learned(Estimate { tickets: 2, ..high }),
            Cost::new(declared, Some(high), &cap, false).effective,
        ] {
            assert_eq!((unchanged.cpu, unchanged.memory), (2, 128));
        }
        let too_large = Request { cpu: 11, memory: 9000, ..declared };
        let unchanged = Cost::new(too_large, Some(high), &cap, true).effective;
        assert_eq!((unchanged.cpu, unchanged.memory), (11, 9000));
    }
}
