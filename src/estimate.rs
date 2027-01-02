//! How long a job takes and when it starts, from the runs timed before:
//! estimates, and said to be.

use std::collections::BTreeMap;

use crate::cargo::args as cargo_args;
use crate::config::{Mode, Rules};
use crate::job::Job;
use crate::store::Timing;

#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub secs: f64,
    /// Where it came from: `5 runs of test on planner`, `the kind's guess`.
    pub from: String,
}

/// What a job's time is kept under: its packages, or its binary.
pub fn key(job: &Job, rules: &Rules) -> String {
    let Some(kind) = rules.kinds.get(&job.kind) else {
        return String::new();
    };
    match kind.mode {
        Mode::Cargo => cargo_args::parse(&job.args).key(),
        Mode::Binary => kind.binary.as_ref().map(|b| b.bin.clone()).unwrap_or_default(),
        Mode::Script | Mode::Custom => String::new(),
    }
}

/// The middle value of a list (of two middles, their mean): one slow run
/// on a busy machine does not move it the way it moves a mean.
pub fn median(secs: &mut [f64]) -> f64 {
    secs.sort_by(|a, b| a.total_cmp(b));
    let mid = secs.len() / 2;
    match secs.len() % 2 {
        1 => secs[mid],
        _ => (secs[mid - 1] + secs[mid]) / 2.0,
    }
}

/// The median of the last runs of the kind on the same key, else of the
/// kind, else the kind's guess.
pub fn estimate(kind: &str, key: &str, timings: &[Timing], rules: &Rules) -> Estimate {
    let n = rules.runner.estimate_history.max(1);
    let median_of = |pick: &dyn Fn(&Timing) -> bool| {
        let mut last: Vec<f64> = timings.iter().rev().filter(|t| pick(t)).take(n).map(|t| t.secs).collect();
        (!last.is_empty()).then(|| (median(&mut last), last.len()))
    };
    if let Some((s, c)) = median_of(&|t| t.kind == kind && t.key == key && !key.is_empty()) {
        return Estimate { secs: s, from: format!("median of {c} past runs of {kind} on {key}") };
    }
    if let Some((s, c)) = median_of(&|t| t.kind == kind) {
        return Estimate { secs: s, from: format!("median of {c} past runs of {kind}") };
    }
    let guess = rules.kinds.get(kind).map_or(60, |k| k.estimate_s()) as f64;
    Estimate { secs: guess, from: format!("the guess for {kind} in the config, never timed") }
}

pub fn of(job: &Job, timings: &[Timing], rules: &Rules) -> Estimate {
    estimate(&job.kind, &key(job, rules), timings, rules)
}

/// For each queued job of `lane_jobs` (in the order they will go), the
/// seconds until it starts in a lane of `slots`: each takes the slot free
/// soonest, after what the running jobs have left; requests of one cargo
/// shape count once, at the first of them.
pub fn waits(
    running: &[&Job],
    lane_jobs: &[&Job],
    timings: &[Timing],
    rules: &Rules,
    slots: usize,
    now: f64,
) -> BTreeMap<String, f64> {
    ranked_waits(running, lane_jobs, timings, rules, slots, now, &Default::default())
}
pub(crate) fn ranked_waits(
    running: &[&Job],
    lane_jobs: &[&Job],
    timings: &[Timing],
    rules: &Rules,
    slots: usize,
    now: f64,
    history: &crate::resources::profile::History,
) -> BTreeMap<String, f64> {
    let duration = |j: &Job| history.predict(j, rules).map_or_else(|| of(j, timings, rules).secs, |p| p.secs);
    let mut free: Vec<f64> = vec![0.0; slots.max(1)];
    let mut left: Vec<f64> =
        running.iter().map(|j| (duration(j) - (now - j.started.unwrap_or(now))).max(0.0)).collect();
    left.sort_by(|a, b| b.total_cmp(a));
    for (slot, l) in free.iter_mut().zip(left) {
        *slot = l;
    }
    let mut out = BTreeMap::new();
    let mut batches: BTreeMap<String, f64> = BTreeMap::new();
    for j in lane_jobs {
        let est = duration(j);
        let group = merge_group(j, rules);
        if let Some(start) = group.as_ref().and_then(|g| batches.get(g)) {
            out.insert(j.ticket.clone(), *start);
            continue;
        }
        let (i, t) = free.iter().copied().enumerate().min_by(|a, b| a.1.total_cmp(&b.1)).unwrap_or((0, 0.0));
        if let Some(g) = group {
            batches.insert(g, t);
        }
        out.insert(j.ticket.clone(), t);
        free[i] = t + est;
    }
    out
}

/// Requests that will share one invocation share this.
fn merge_group(job: &Job, rules: &Rules) -> Option<String> {
    let kind = rules.kinds.get(&job.kind)?;
    let req = cargo_args::parse(&job.args);
    (kind.mode == Mode::Cargo && kind.batchable && req.mergeable && !job.solo)
        .then(|| format!("{} {}", job.kind, req.shape_key()))
}

/// `1m20s`, `45s`, `2h05m`.
pub fn human(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// A duration as typed: `30m`, `2h`, `90s`; `human`'s form when not whole.
pub fn brief(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s {
        0..=59 => format!("{s}s"),
        _ if s.is_multiple_of(3600) => format!("{}h", s / 3600),
        _ if s.is_multiple_of(60) => format!("{}m", s / 60),
        _ => human(secs),
    }
}

/// `15m`, `90s`, `2h`, `30` (seconds) into seconds.
pub fn parse_duration(s: &str) -> Result<f64, String> {
    let (num, mul) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1.0),
        Some('m') => (&s[..s.len() - 1], 60.0),
        Some('h') => (&s[..s.len() - 1], 3600.0),
        _ => (s, 1.0),
    };
    num.parse::<f64>().map(|n| n * mul).map_err(|_| format!("not a duration: {s:?} (15m, 90s, 2h)"))
}
