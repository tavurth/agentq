//! A request and everything known of it, one JSON file a ticket.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    /// Its build (a cargo batch or its binary's) is running.
    Building,
    /// Its own run is going (a test binary, a binary, a script).
    Running,
    Passed,
    Failed,
    Cancelled,
}

impl Status {
    pub fn done(self) -> bool {
        matches!(self, Status::Passed | Status::Failed | Status::Cancelled)
    }

    pub fn active(self) -> bool {
        matches!(self, Status::Building | Status::Running)
    }

    pub fn word(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Building => "building",
            Status::Running => "running",
            Status::Passed => "passed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Job {
    pub ticket: String,
    pub agent: String,
    pub kind: String,
    pub args: Vec<String>,
    /// Freshness asked of the binary (mode binary), as `Needs` writes it.
    #[serde(default)]
    pub needs: Option<String>,
    pub status: Status,
    /// Unix seconds.
    pub submitted: f64,
    #[serde(default)]
    pub started: Option<f64>,
    #[serde(default)]
    pub finished: Option<f64>,
    /// How it ended, as said: `0`, `101`, `signal 9`, `timeout after 600 s`,
    /// `cancelled`, `not run: ...`. Never left out.
    #[serde(default)]
    pub exit: Option<String>,
    #[serde(default)]
    pub code: Option<i32>,
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub pngs: Vec<String>,
    /// What the runner says of it: attribution, readiness waits, merges.
    #[serde(default)]
    pub notes: Vec<String>,
    /// The batch it was built or run in.
    #[serde(default)]
    pub batch: Option<String>,
    #[serde(default)]
    pub attempts: u32,
    /// `agentq cancel` asked for it.
    #[serde(default)]
    pub cancel: bool,
    /// Why it has not started, while queued.
    #[serde(default)]
    pub waiting: Option<String>,
    /// Run alone: a merged build it was in failed elsewhere.
    #[serde(default)]
    pub solo: bool,
    /// Its binary was built for it; it runs on that build without asking again.
    #[serde(default)]
    pub rebuilt: bool,
    /// The fingerprint of the binary it ran on.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// The batch that built its binary for it, while `rebuilt`.
    #[serde(default)]
    pub built_in: Option<String>,
    /// Sent back once already because its binary changed before it ran.
    #[serde(default)]
    pub rechecked: bool,
}

impl Job {
    pub fn new(ticket: &str, agent: &str, kind: &str, args: Vec<String>, needs: Option<String>, now: f64) -> Job {
        Job {
            ticket: ticket.into(),
            agent: agent.into(),
            kind: kind.into(),
            args,
            needs,
            status: Status::Queued,
            submitted: now,
            started: None,
            finished: None,
            exit: None,
            code: None,
            log: None,
            pngs: Vec::new(),
            notes: Vec::new(),
            batch: None,
            attempts: 0,
            cancel: false,
            waiting: None,
            solo: false,
            rebuilt: false,
            fingerprint: None,
            built_in: None,
            rechecked: false,
        }
    }

    /// The ticket's number, for ordering.
    pub fn number(&self) -> u64 {
        ticket_number(&self.ticket)
    }

    /// The request as typed after the kind.
    pub fn line(&self) -> String {
        std::iter::once(self.kind.clone()).chain(self.args.iter().cloned()).collect::<Vec<_>>().join(" ")
    }

    /// Back to the queue as if never started.
    pub fn requeue(&mut self) {
        self.status = Status::Queued;
        self.started = None;
        self.batch = None;
    }

    /// Ends the job with an exit as said and the code if there was one.
    pub fn finish(&mut self, exit: &crate::exec::Exit, now: f64) {
        self.code = exit.code();
        self.exit = Some(exit.to_string());
        self.status = if exit.passed() { Status::Passed } else { Status::Failed };
        if matches!(exit, crate::exec::Exit::Cancelled) {
            self.status = Status::Cancelled;
        }
        self.finished = Some(now);
        self.waiting = None;
    }
}

pub fn ticket_number(t: &str) -> u64 {
    t.trim_start_matches('t').parse().unwrap_or(u64::MAX)
}
