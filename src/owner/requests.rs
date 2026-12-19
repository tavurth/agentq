//! Agents' requests of gated commands, kept in `requests.json`: those
//! waiting for the owner at their terminal (`approve` / `refuse`), those
//! being asked right now, and the recent outcomes the rate limit reads.

use serde::{Deserialize, Serialize};

use crate::store::{load_state, read_state, save_json, Store};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Waiting for the owner at their terminal.
    Pending,
    /// A presence approver is asking the owner now.
    Prompting,
    Approved,
    Refused,
    /// Nobody answered the prompt in time.
    TimedOut,
    Expired,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub id: String,
    pub agent: String,
    /// The gated action (`priority`, `hold`).
    pub action: String,
    /// What approving does, said by the queue.
    pub facts: String,
    /// The agent's words, sanitized.
    #[serde(default)]
    pub words: Option<String>,
    /// The command line run when approved, after the command name.
    pub replay: Vec<String>,
    pub at: f64,
    /// Expires then, unless decided.
    pub until: f64,
    pub state: State,
    #[serde(default)]
    pub decided: Option<f64>,
    /// What the decision said (the replay's output, or why refused).
    #[serde(default)]
    pub outcome: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Requests {
    pub next: u64,
    pub requests: Vec<Request>,
}

/// Outcomes are kept a day, for the rate limit and the board.
const KEEP_S: f64 = 86400.0;

impl Requests {
    /// The requests to show; a file that cannot be read is warned of and read as none.
    pub fn load(store: &Store) -> Requests {
        load_state(&store.path("requests.json"), "the owner's requests")
    }

    /// The requests to change, under the state lock: a file that cannot be
    /// read is an error, never written over.
    pub fn load_to_change(store: &Store) -> Result<Requests, String> {
        read_state(&store.path("requests.json"), "the owner's requests")
    }

    /// Written whole, under the state lock the caller holds.
    pub fn save(&self, store: &Store) -> Result<(), String> {
        save_json(&store.path("requests.json"), self, "save the owner's requests to")
    }

    /// Marks open requests past their time expired and forgets old outcomes.
    pub fn tidy(&mut self, now: f64) {
        for r in self.requests.iter_mut().filter(|r| r.open() && r.until <= now) {
            r.state = State::Expired;
            r.decided = Some(r.until);
        }
        self.requests.retain(|r| r.open() || r.decided.is_none_or(|d| now - d < KEEP_S));
    }

    /// Files the request under the next id (`r1`, `r2`, ...); the id.
    pub fn add(&mut self, mut r: Request) -> String {
        self.next += 1;
        r.id = format!("r{}", self.next);
        let id = r.id.clone();
        self.requests.push(r);
        id
    }

    /// Changes one request under the state lock and saves them all.
    pub fn update(store: &Store, id: &str, f: impl FnOnce(&mut Request)) -> Result<(), String> {
        let _g = store.lock()?;
        let mut all = Requests::load_to_change(store)?;
        if let Some(r) = all.get_mut(id) {
            f(r);
        }
        all.save(store)
    }

    /// The request by id, to change.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Request> {
        self.requests.iter_mut().find(|r| r.id == id)
    }

    /// Requests waiting for the owner at their terminal or the runner's dialog.
    pub fn pending(&self) -> impl Iterator<Item = &Request> {
        self.requests.iter().filter(|r| r.state == State::Pending)
    }

    /// Why the agent may not ask now: a request still open, or a refusal
    /// within the cooldown.
    pub fn limit(&self, agent: &str, cooldown_s: u64, now: f64) -> Option<String> {
        let mine = || self.requests.iter().filter(|r| r.agent == agent);
        if let Some(r) = mine().find(|r| r.open()) {
            return Some(format!("{agent} already has request {} open ({}): one at a time", r.id, r.facts));
        }
        let last = mine().filter(|r| r.state == State::Refused).filter_map(|r| r.decided).fold(f64::MIN, f64::max);
        let left = last + cooldown_s as f64 - now;
        (left > 0.0)
            .then(|| format!("{agent}'s last request was refused: ask again in {}", crate::estimate::human(left)))
    }
}

impl Request {
    /// Not yet decided: waiting, or being asked now.
    pub fn open(&self) -> bool {
        matches!(self.state, State::Pending | State::Prompting)
    }
}
