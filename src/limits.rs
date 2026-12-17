//! Limits that follow each job's own estimate. Past `warn_after` times it
//! a running job is overdue: marked on the board and in its result, and
//! told to its requester and the owner. Past `stop_after` times it (and
//! `stop_floor_s`) it is stopped, but only when the estimate is strong:
//! declared with `--expect`, or the mean of at least `strong_runs` passed
//! runs of the same request (kind and arguments). A weak estimate (another
//! request's runs, the kind's, the config's guess) only warns. The kind's
//! `timeout_s` stays the ceiling for every job.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::Rules;
use crate::estimate::{self, human};
use crate::job::{Job, Status};
use crate::store::Timing;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct LimitRules {
    /// Overdue past this many times the estimate; 0: never.
    pub warn_after: f64,
    /// Never overdue before this many seconds, however small the estimate.
    pub warn_floor_s: u64,
    /// Stopped past this many times a strong estimate; 0: never.
    pub stop_after: f64,
    /// Never stopped on the multiple before this many seconds.
    pub stop_floor_s: u64,
    /// Passed runs of the same request that make its estimate strong.
    pub strong_runs: usize,
    /// Who is told besides the requester (`notices --agent NAME`); empty: no one.
    pub tell: String,
    /// A job waiting on another agent's broken file this long, in seconds:
    /// `tell` and the file's claimer are told again.
    pub blocked_tell_s: u64,
    /// ... and this long: it fails with the errors put to their files; 0: never.
    pub blocked_max_s: u64,
}

impl Default for LimitRules {
    fn default() -> Self {
        LimitRules {
            warn_after: 3.0,
            warn_floor_s: 120,
            stop_after: 0.0,
            stop_floor_s: 300,
            strong_runs: 2,
            tell: "owner".into(),
            blocked_tell_s: 900,
            blocked_max_s: 3600,
        }
    }
}

/// A kind's own values (`[kinds.NAME.limits]`), each over `[limits]`'.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KindLimits {
    pub warn_after: Option<f64>,
    pub warn_floor_s: Option<u64>,
    pub stop_after: Option<f64>,
    pub stop_floor_s: Option<u64>,
    pub strong_runs: Option<usize>,
}

impl LimitRules {
    /// These rules with a kind's own values over them.
    pub fn with(&self, k: Option<&KindLimits>) -> LimitRules {
        let Some(k) = k else { return self.clone() };
        LimitRules {
            warn_after: k.warn_after.unwrap_or(self.warn_after),
            warn_floor_s: k.warn_floor_s.unwrap_or(self.warn_floor_s),
            stop_after: k.stop_after.unwrap_or(self.stop_after),
            stop_floor_s: k.stop_floor_s.unwrap_or(self.stop_floor_s),
            strong_runs: k.strong_runs.unwrap_or(self.strong_runs),
            ..self.clone()
        }
    }

    pub fn validate(&self, at: &str) -> Result<(), String> {
        if self.warn_after < 0.0 || self.stop_after < 0.0 {
            return Err(format!("{at}: warn_after and stop_after are multiples, 0 or more"));
        }
        Ok(())
    }
}

/// What a running job was found overdue against, kept in its file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Overdue {
    /// When it was found overdue (Unix seconds).
    pub since: f64,
    pub estimate_s: f64,
    pub from: String,
}

/// The estimate a job's limits follow.
#[derive(Clone, Debug, PartialEq)]
pub struct Judged {
    pub secs: f64,
    pub from: String,
    /// Declared, or from enough passed runs of the same request: it may stop the job.
    pub strong: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Fine,
    Overdue,
    /// Stopped, with the line its record says.
    Stop(String),
}

/// When a job's own part began: for a job on a built binary its run (its
/// binary's build is the build's), else its start. None while unknown.
pub fn began(job: &Job, rules: &Rules) -> Option<f64> {
    let on_binary = rules.kinds.get(&job.kind).is_some_and(|k| k.on_binary());
    match on_binary {
        true => job.running_since.or(job.started.filter(|_| !job.rebuilt && job.status != Status::Building)),
        false => job.started,
    }
}

/// The seconds a finished job's own part took, when known.
fn took(job: &Job, rules: &Rules) -> Option<f64> {
    Some(job.finished? - began(job, rules)?)
}

/// The estimate a job's limits follow: declared, else the mean of the
/// last passed runs of the same request, else the queue's estimate (weak).
pub fn estimate(job: &Job, jobs: &[Job], timings: &[Timing], rules: &Rules) -> Judged {
    if let Some(s) = job.expect_s {
        return Judged { secs: s, from: "declared with --expect".into(), strong: true };
    }
    let want = rules.limits_for(&job.kind).strong_runs.max(1);
    let mut same: Vec<(f64, f64)> = jobs
        .iter()
        .filter(|p| p.ticket != job.ticket && p.kind == job.kind && p.args == job.args)
        .filter(|p| p.status == Status::Passed)
        .filter_map(|p| Some((p.finished?, took(p, rules)?)))
        .collect();
    same.sort_by(|a, b| b.0.total_cmp(&a.0));
    same.truncate(rules.runner.estimate_history.max(1));
    if same.len() >= want {
        let mean = same.iter().map(|x| x.1).sum::<f64>() / same.len() as f64;
        return Judged { secs: mean, from: format!("{} passed runs of this same request", same.len()), strong: true };
    }
    let e = estimate::of(job, timings, rules);
    let from =
        format!("{}; weak, {} of {want} passed runs of this same request: it warns, never stops", e.from, same.len());
    Judged { secs: e.secs, from, strong: false }
}

/// A job (or a batch sharing one process) `elapsed` seconds into its own
/// part, against its estimate and its ceiling (`limit_s`, 0: none).
pub fn judge(elapsed: f64, est: &Judged, lim: &LimitRules, limit_s: u64) -> Verdict {
    let secs = est.secs.max(1.0);
    if lim.stop_after > 0.0 && est.strong && elapsed > (lim.stop_after * secs).max(lim.stop_floor_s as f64) {
        return Verdict::Stop(stopped_line(elapsed, secs, limit_s));
    }
    if lim.warn_after > 0.0 && elapsed > (lim.warn_after * secs).max(lim.warn_floor_s as f64) {
        return Verdict::Overdue;
    }
    Verdict::Fine
}

/// The stopped job's exit, as recorded.
pub fn stopped_line(elapsed: f64, est: f64, limit_s: u64) -> String {
    let ratio = elapsed / est.max(1.0);
    let times = if ratio >= 10.0 { format!("{ratio:.0}") } else { format!("{ratio:.1}") };
    let ceiling = match limit_s {
        0 => "the kind has no limit".into(),
        t => format!("the kind's limit is {t} s"),
    };
    format!("stopped: {times} times its estimate of {:.0} s ({ceiling})", est.max(1.0))
}

/// `overdue 6m00s of ~37s`.
pub fn overdue_line(elapsed: f64, est: f64) -> String {
    format!("overdue {} of ~{}", human(elapsed), human(est))
}

/// Appended to `who`'s limit notices.
pub fn tell(store: &crate::store::Store, who: &str, line: &str) {
    if who.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(store.path("notices"));
    crate::store::append(&store.path(&format!("notices/{who}.limits")), &format!("{line}\n"));
}

/// The agent's limit notices not yet told, as lines to append; cleared as read.
pub fn notices_for(store: &crate::store::Store, agent: &str) -> String {
    crate::claims::stale::notice_lines(&crate::store::take_file(&store.path(&format!("notices/{agent}.limits"))))
}

/// The stop file's line, when the runner asked to stop the job.
pub fn stop_asked(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(if text.trim().is_empty() { "stopped".into() } else { text.trim().to_string() })
}
