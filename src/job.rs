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
    /// Finished, one way or another: nothing more will happen to it.
    pub fn done(self) -> bool {
        matches!(self, Status::Passed | Status::Failed | Status::Cancelled)
    }

    /// Started and not finished: building or running.
    pub fn active(self) -> bool {
        matches!(self, Status::Building | Status::Running)
    }

    /// As the board and results say it.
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
    #[serde(default)]
    pub workflow: crate::workflow::Workflow,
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
    /// When the wait began: the seconds so far are added where the line is
    /// shown, not saved, so a waiting job's file is not rewritten as the
    /// seconds pass.
    #[serde(default)]
    pub waiting_since: Option<f64>,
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
    /// Seconds the requester said it takes (`--expect`): its limits follow it.
    #[serde(default)]
    pub expect_s: Option<f64>,
    /// When its own run began, after any build of its binary.
    #[serde(default)]
    pub running_since: Option<f64>,
    /// Found running past its limits' warning, and against what.
    #[serde(default)]
    pub overdue: Option<crate::limits::Overdue>,
    /// Queued again because its build failed only in files other agents
    /// claim: it waits for them (`runner::prebuild`).
    #[serde(default)]
    pub blocked: Option<Blocked>,
}

/// A build error in a file another agent claims, holding a job.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BlockedOn {
    pub file: String,
    pub line: u64,
    pub owner: String,
    pub message: String,
}

/// Why a queued job waits on other agents' files, and since when.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Blocked {
    /// When its build first failed on others' files (Unix seconds).
    pub since: f64,
    /// When its build last failed on them.
    pub at: f64,
    pub on: Vec<BlockedOn>,
    /// The files and their claimers as they were (`prebuild::stamp`): a change frees the job.
    pub stamp: String,
    /// The owner was told it has waited long.
    #[serde(default)]
    pub told: bool,
}

impl Blocked {
    /// `canopy: crates/x/src/y.rs:42` for each file, each once.
    pub fn whom(&self) -> String {
        let mut parts: Vec<String> = self.on.iter().map(|o| format!("{}: {}:{}", o.owner, o.file, o.line)).collect();
        parts.dedup();
        parts.join(", ")
    }

    /// The line a waiting job shows; the seconds so far are added where it
    /// is shown, from `since`, not saved here.
    pub fn waiting_line(&self) -> String {
        format!(
            "waiting on {} (its build fails there; retried when the file changes or its claimer says ready)",
            self.whom()
        )
    }
}

impl Job {
    pub fn new(ticket: &str, agent: &str, kind: &str, args: Vec<String>, needs: Option<String>, now: f64) -> Job {
        Job {
            ticket: ticket.into(),
            agent: agent.into(),
            kind: kind.into(),
            args,
            needs,
            workflow: Default::default(),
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
            waiting_since: None,
            solo: false,
            rebuilt: false,
            fingerprint: None,
            built_in: None,
            rechecked: false,
            expect_s: None,
            running_since: None,
            overdue: None,
            blocked: None,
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
        self.running_since = None;
        self.overdue = None;
        self.waiting = None;
        self.waiting_since = None;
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
        self.waiting_since = None;
        self.blocked = None;
    }
}

/// `t12` as 12, for ticket order; anything else last.
pub fn ticket_number(t: &str) -> u64 {
    t.trim_start_matches('t').parse().unwrap_or(u64::MAX)
}
