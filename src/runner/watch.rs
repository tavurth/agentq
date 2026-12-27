//! The runner's watch on running jobs against their limits (`limits`):
//! each second, every job or shared process is judged by its estimate,
//! marked overdue once (a note, its file, notices), or stopped by its stop
//! file, which the process's exec reads as its exit.

use std::collections::BTreeMap;

use crate::config::Mode;
use crate::estimate::human;
use crate::job::{Job, Status};
use crate::limits::{self, Judged, Overdue, Verdict};
use crate::names::cmd;
use crate::runner::Runner;
use crate::store::Timing;

/// What is judged as one: a job, or the jobs sharing one process.
struct Unit<'a> {
    jobs: Vec<&'a Job>,
    /// A merged cargo build waits for its longest request; asks in one
    /// process run one after another.
    summed: bool,
}

impl Runner {
    /// Every running job judged against its limits, as of `now`.
    pub fn watch_limits(&self, now: f64) {
        self.exec.observe();
        let jobs = self.store.pending();
        let mut history = None;
        let mut timings: Option<Vec<Timing>> = None;
        for unit in units(self, &jobs) {
            let Some(start) = unit.jobs.iter().filter_map(|j| limits::began(j, &self.rules)).reduce(f64::min) else {
                continue;
            };
            let first = unit.jobs[0];
            let lim = self.rules.limits_for(&first.kind);
            if lim.warn_after <= 0.0 && lim.stop_after <= 0.0 {
                continue;
            }
            let est = if unit.jobs.iter().all(|j| j.expect_s.is_some()) {
                unit_estimate(&unit, &[], &[], self)
            } else {
                let t = timings.get_or_insert_with(|| self.store.timings());
                let all = history.get_or_insert_with(|| self.store.past_runs(&jobs));
                unit_estimate(&unit, all, t, self)
            };
            let ceiling = self.rules.kinds.get(&first.kind).map_or(0, |k| k.timeout_s());
            let ceiling = if unit.summed { ceiling.saturating_mul(unit.jobs.len() as u64) } else { ceiling };
            let elapsed = now - start;
            match limits::judge(elapsed, &est, &lim, ceiling) {
                Verdict::Fine => {}
                Verdict::Overdue => self.mark_overdue(&unit, &est, elapsed, now, &lim.tell),
                Verdict::Stop(line) => {
                    self.mark_overdue(&unit, &est, elapsed, now, &lim.tell);
                    self.stop(&unit, &line, &est, &lim.tell);
                }
            }
        }
    }

    fn mark_overdue(&self, unit: &Unit, est: &Judged, elapsed: f64, now: f64, tell: &str) {
        for j in unit.jobs.iter().filter(|j| j.overdue.is_none()) {
            let line = format!("{}: {} ({})", j.ticket, limits::overdue_line(elapsed, est.secs), est.from);
            let mark = Overdue { since: now, estimate_s: est.secs, from: est.from.clone() };
            self.update(&j.ticket, |j| {
                j.overdue = Some(mark);
                j.notes.push(line.clone());
            });
            let whose = format!("{line}; {} {} {}", j.agent, j.line(), cancel_hint(&j.ticket));
            limits::tell(&self.store, &j.agent, &whose);
            limits::tell(&self.store, tell, &whose);
            eprintln!("{} run: {whose}", cmd());
        }
    }

    fn stop(&self, unit: &Unit, line: &str, est: &Judged, tell: &str) {
        for j in &unit.jobs {
            let path = self.stop_file(&j.ticket);
            if path.exists() {
                continue;
            }
            if let Err(e) = crate::store::write_atomic(&path, line.as_bytes()) {
                self.said(&j.ticket, &format!("it was not stopped: {e}"));
                continue;
            }
            let why = format!("{}: {line}; the estimate: {}", j.ticket, est.from);
            self.update(&j.ticket, |j| j.notes.push(why.clone()));
            let whose = format!("{why}; {} {}", j.agent, j.line());
            limits::tell(&self.store, &j.agent, &whose);
            limits::tell(&self.store, tell, &whose);
            eprintln!("{} run: {whose}", cmd());
        }
    }
}

fn cancel_hint(ticket: &str) -> String {
    format!("(`{} cancel {ticket}` if it is stuck)", cmd())
}

/// The running jobs as judged: a merged cargo build or a process of asks
/// by its batch, everything else (each requester's test binaries, a run)
/// alone. A job on a built binary is judged once its own run starts.
fn units<'a>(r: &Runner, jobs: &'a [Job]) -> Vec<Unit<'a>> {
    let mut by: BTreeMap<String, Unit<'a>> = BTreeMap::new();
    for j in jobs.iter().filter(|j| j.status.active() && !j.cancel) {
        let Some(kind) = r.rules.kinds.get(&j.kind) else { continue };
        if kind.on_binary() && j.status == Status::Building {
            continue;
        }
        let apart = kind.mode == Mode::Cargo && j.status == Status::Running;
        let key = match (&j.batch, apart) {
            (Some(b), false) => format!("batch {b}"),
            _ => format!("ticket {}", j.ticket),
        };
        let summed = kind.mode != Mode::Cargo;
        by.entry(key).or_insert(Unit { jobs: Vec::new(), summed }).jobs.push(j);
    }
    by.into_values().collect()
}

/// One job's estimate, or a shared process's: the longest request of a
/// merged build, the sum of the asks in one process; strong when all are.
fn unit_estimate(unit: &Unit, jobs: &[Job], timings: &[Timing], r: &Runner) -> Judged {
    let each: Vec<Judged> = unit.jobs.iter().map(|j| limits::estimate(j, jobs, timings, &r.rules)).collect();
    if each.len() == 1 {
        return each.into_iter().next().expect("the one estimate just counted");
    }
    let strong = each.iter().all(|e| e.strong);
    let n = each.len();
    let secs = match unit.summed {
        true => each.iter().map(|e| e.secs).sum(),
        false => each.iter().map(|e| e.secs).fold(0.0, f64::max),
    };
    let how = if unit.summed { "the sum of its" } else { "the longest of its" };
    let weak = if strong { "" } else { "; weak, since one of them is: it warns, never stops" };
    Judged { secs, from: format!("the batch's estimate, {how} {n} requests' (~{}){weak}", human(secs)), strong }
}
