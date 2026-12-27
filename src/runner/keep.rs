//! The runner keeping its state: it lives long and runs many jobs, so one
//! job's file that cannot be written does not end it. The failure is said
//! once in the runner's log with the ticket and the path's own diagnosis,
//! and the runner carries on; a state lock it cannot take holds back new
//! work until it can (nothing is changed without it).

use crate::job::Job;
use crate::runner::Runner;
use crate::store::warn_once;

impl Runner {
    /// Changes one job under the lock ([`crate::store::Store::update`]); a
    /// lock or file that fails is said once, and the job is none.
    pub(crate) fn update(&self, ticket: &str, f: impl FnOnce(&mut Job)) -> Option<Job> {
        self.store
            .update(ticket, |j| {
                f(j);
                // A cancellation can race a retry or the end of a command.
                if j.cancel && !j.status.active() {
                    j.finish(&crate::exec::Exit::Cancelled, crate::store::now());
                }
            })
            .unwrap_or_else(|e| {
                self.said(ticket, &e);
                None
            })
    }

    /// Writes the job's file; whether it was written (a failure said once).
    pub(crate) fn write_job(&self, job: &Job) -> bool {
        self.store.write_job(job).map_err(|e| self.said(&job.ticket, &e)).is_ok()
    }

    /// One job's failure in the runner's log, once for each message.
    pub(crate) fn said(&self, ticket: &str, e: &str) {
        warn_once(&format!("run: job {ticket} (the runner carries on): {e}"));
    }
}
