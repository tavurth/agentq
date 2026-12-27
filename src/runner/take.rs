//! A lane's look at the queue, under the state lock: the queued jobs
//! settled (those that cannot run failed, those freed from waiting on
//! others' files let go), each told why it waits, and the plan's next action
//! taken, its jobs marked started.

use std::collections::{BTreeMap, BTreeSet};

use crate::claims::Claims;
use crate::exec::Exit;
use crate::fingerprint::Decision;
use crate::job::{Job, Status};
use crate::plan::{self, Action, Ctx};
use crate::runner::{prebuild, Runner};
use crate::store::{now, warn_once};

impl Runner {
    /// The plan's next action for the lane and its batch, its jobs marked
    /// started. None when there is nothing to do, or when the lock cannot be
    /// taken or the action's jobs cannot be marked (said once): the lane
    /// looks again at its next turn.
    pub(super) fn take(&self, lane: &str) -> Option<(Action, String, crate::resources::Permit)> {
        // A negative poll may defer new work until the next tick. A positive
        // poll always rechecks the queue and hold under the state lock.
        let held = self.store.hold(self.rules.hold.max_s, now()).map(|h| format!("held: {}", h.reason));
        let build = self.rules.build_lane();
        // A binary can move between build and run as inputs change. Each
        // open lane checks its own candidates, even if the other is held.
        let candidate = |j: &Job| {
            if j.status != Status::Queued || j.cancel {
                return false;
            }
            let Some(kind) = self.rules.kinds.get(&j.kind) else { return true };
            if kind.mode == crate::config::Mode::Cargo {
                lane == build
            } else {
                lane == kind.lane() || (kind.on_binary() && !j.rebuilt && lane == build)
            }
        };
        let waiting = |j: &Job| {
            crate::workflow::unchanged_wait(j, &self.store)
                || (held.is_some()
                    && j.waiting == held
                    && (self.rules.held_lane(lane) || (self.rules.held_lane(build) && self.still_needs_build(j))))
        };
        let pending = self.store.pending();
        let mut potential = pending.iter().filter(|j| candidate(j) && !waiting(j)).peekable();
        potential.peek()?;
        let yielding = crate::resources::interactive(self);
        if held.is_none()
            && (yielding || crate::resources::manual_yield(&self.store))
            && potential.all(|j| crate::resources::still_yielding(j, &self.rules, yielding))
        {
            return None;
        }
        let graph = self.graph();
        let (_, auto) = self.readiness();
        let lock = self.store.lock();
        let g =
            lock.map_err(|e| warn_once(&format!("run: no job starts until the state lock can be taken: {e}"))).ok()?;
        if self.stop.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let t = now();
        let mut jobs: Vec<_> = self.store.pending().iter().filter(|j| candidate(j)).cloned().collect();
        crate::workflow::settle(&self.store, &mut jobs, t)?;
        if jobs.is_empty() {
            return None;
        }
        let decisions = self.decisions(&jobs, &graph);
        let claims = Claims::load(&self.store);
        self.settle(&mut jobs, &decisions, &claims, t);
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
        let (p, permit) = crate::resources::admit(lane, &ctx, &self.store, yielding);

        self.say_waiting(lane, &jobs, &p.waiting, &decisions, &first, t);
        let action = p.action?;
        let batch = self.store.next_batch(&g);
        let batch = batch
            .map_err(|e| warn_once(&format!("run: no job starts until the batch counter can be kept: {e}")))
            .ok()?;
        self.mark_started(&action, &batch, t).then_some((action, batch, permit))
    }

    /// Queued jobs that cannot run (their binary's decision is to fail)
    /// failed; those waiting on others' files that are now freed let go.
    fn settle(&self, jobs: &mut [Job], decisions: &BTreeMap<String, Decision>, claims: &Claims, t: f64) {
        for j in jobs.iter_mut().filter(|j| j.status == Status::Queued) {
            if let Some(Decision::Fail(why)) = decisions.get(&j.ticket) {
                j.notes.push(why.clone());
                j.finish(&Exit::NotRun(why.clone()), t);
                self.write_job(j);
            }
        }
        for j in jobs.iter_mut().filter(|j| j.status == Status::Queued) {
            let Some(why) = j.blocked.as_ref().and_then(|b| prebuild::freed(self, b, claims)) else { continue };
            j.blocked = None;
            j.waiting = None;
            j.waiting_since = None;
            j.notes.push(why);
            self.write_job(j);
        }
    }

    /// Each queued job of the lane told why it waits, or that it no longer
    /// does; only changed files are written.
    fn say_waiting(
        &self,
        lane: &str,
        jobs: &[Job],
        waiting: &[(String, String)],
        decisions: &BTreeMap<String, Decision>,
        first: &BTreeSet<String>,
        now: f64,
    ) {
        let waiting: BTreeMap<&str, &str> = waiting.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        for j in plan::order(jobs, &self.rules, first) {
            if plan::step(j, &self.rules, decisions).is_none_or(|(l, _)| l != lane) {
                continue;
            }
            let w = waiting.get(j.ticket.as_str()).map(|s| s.to_string());
            if j.waiting != w {
                let mut j = j.clone();
                // The wait's start is kept while the wait continues, so the
                // file is written only when the reason changes, not as the
                // seconds pass; the seconds are added where the line is shown.
                j.waiting_since = match (&j.waiting, &w) {
                    (None, Some(_)) => Some(now),
                    (_, None) => None,
                    (Some(_), Some(_)) => Some(j.waiting_since.unwrap_or(now)),
                };
                j.waiting = w;
                self.write_job(&j);
            }
        }
    }

    /// The action's jobs marked building or running in the batch; whether
    /// all were (one not marked would be started again at another look).
    fn mark_started(&self, action: &Action, batch: &str, t: f64) -> bool {
        let status = if action.builds() { Status::Building } else { Status::Running };
        for tk in &action.tickets() {
            let _ = std::fs::remove_file(self.stop_file(tk));
            let Some(mut j) = self.store.job(tk) else { continue };
            if status == Status::Running {
                j.running_since = Some(t);
            }
            j.status = status;
            j.started.get_or_insert(t);
            j.batch = Some(batch.to_string());
            j.waiting = None;
            j.waiting_since = None;
            if !self.write_job(&j) {
                return false;
            }
        }
        true
    }
}
