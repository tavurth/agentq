//! The owner's gate. A gated command (the config's `owner.gated`) runs only
//! once the owner approves it. The owner's own request is approved by the
//! configured approver (Touch ID, polkit, sudo or a code at the terminal).
//! An agent may ask too: its request is put to the owner through an
//! approver that needs the owner's body (a finger, a password in the
//! system's dialog), never through the terminal code, and the agent waits
//! a bounded time. Where no such approver can ask (no session, SSH), the
//! request waits for the owner's `approve` or `refuse` at their terminal,
//! and expires. One open request an agent, and a cooldown after a refusal.

pub mod approver;
pub mod prompt;
pub mod requests;
#[cfg(target_os = "macos")]
pub mod touch_id;

use std::fmt::Write as _;
use std::time::Duration;

use serde::Deserialize;

use crate::estimate::human;
use crate::names::cmd;
use crate::store::{now, Store};
use approver::{Approver, Tty, Verdict};
use prompt::{agent_name, sanitize, Prompt};
use requests::{Request, Requests, State};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OwnerRules {
    /// `auto`, `touch-id`, `polkit`, `sudo`, `tty` or `none`.
    pub approver: String,
    /// Actions that need the owner: `priority`, `hold`, `go`,
    /// and any a project's extension names.
    pub gated: Vec<String>,
    /// Longest an agent waits on the owner's answer at a prompt.
    pub prompt_timeout_s: u64,
    /// A request waiting for the owner's terminal expires after this.
    pub request_ttl_s: u64,
    /// After a refusal the agent may not ask again for this long.
    pub refusal_cooldown_s: u64,
    /// An agent's words are cut to this many characters.
    pub words_max: usize,
}

impl Default for OwnerRules {
    fn default() -> Self {
        OwnerRules {
            approver: "auto".into(),
            gated: vec!["priority".into()],
            prompt_timeout_s: 60,
            request_ttl_s: 1800,
            refusal_cooldown_s: 600,
            words_max: 200,
        }
    }
}

impl OwnerRules {
    pub fn validate(&self) -> Result<(), String> {
        approver::named(&self.approver).map(|_| ())
    }
}

/// A gated command as asked: the facts are the queue's, the words the asker's.
#[derive(Clone, Debug, PartialEq)]
pub struct Ask {
    pub action: String,
    /// The asking agent (`--agent` or the environment); none for the owner.
    pub agent: Option<String>,
    pub facts: String,
    pub words: Option<String>,
    /// The command line, after the command name, that does it once approved.
    pub replay: Vec<String>,
}

/// What putting a waiting request to the owner came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    /// The owner answered, or did not in time: what was said.
    Decided(Result<String, String>),
    /// The dialog could not be shown here: why. The request waits again.
    Unavailable(String),
}

pub struct Gate<'a> {
    pub rules: &'a OwnerRules,
    pub store: &'a Store,
    pub approver: Box<dyn Approver>,
    /// While an approved request runs: that request, and only it passes.
    pub replaying: Option<Request>,
}

/// Where a request came from, as far as the queue can tell.
fn origin() -> String {
    match Tty.available() {
        true => "at a terminal".into(),
        false => "with no terminal".into(),
    }
}

impl<'a> Gate<'a> {
    pub fn new(rules: &'a OwnerRules, store: &'a Store) -> Result<Gate<'a>, String> {
        Ok(Gate { rules, store, approver: approver::named(&rules.approver)?, replaying: None })
    }

    pub fn gated(&self, action: &str) -> bool {
        self.rules.gated.iter().any(|g| g == action)
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.rules.prompt_timeout_s.max(1))
    }

    fn prompt(&self, ask: &Ask) -> Prompt {
        let words = ask.words.as_deref().map(|w| sanitize(w, self.rules.words_max)).filter(|w| !w.is_empty());
        Prompt { command: cmd().into(), agent: ask.agent.clone(), facts: ask.facts.clone(), words, origin: origin() }
    }

    /// Whether the command may go ahead now; when not, why (refused, or
    /// waiting for the owner as a request).
    pub fn allow(&self, ask: &Ask) -> Result<(), String> {
        if !self.gated(&ask.action) {
            return Ok(());
        }
        if let Some(r) = &self.replaying {
            let same = r.action == ask.action && Some(&r.agent) == ask.agent.as_ref() && r.replay == ask.replay;
            return if same { Ok(()) } else { Err("an approved request runs only as it was asked".into()) };
        }
        match &ask.agent {
            None => self.owner(&self.prompt(ask)),
            Some(a) => self.agent(&agent_name(a)?, ask),
        }
    }

    /// The owner's own request: the configured approver, the terminal code
    /// where that cannot ask.
    fn owner(&self, prompt: &Prompt) -> Result<(), String> {
        let mut v = self.approver.approve(prompt, self.timeout());
        if matches!(v, Verdict::Unavailable(_)) && self.approver.name() != Tty.name() {
            v = Tty.approve(prompt, self.timeout());
        }
        match v {
            Verdict::Approved => Ok(()),
            Verdict::Refused(why) => Err(why),
            Verdict::TimedOut => Err("no answer in time: not approved".into()),
            Verdict::Unavailable(why) => {
                Err(format!("only the owner may do this, and could not be asked here ({why})"))
            }
        }
    }

    fn agent(&self, agent: &str, ask: &Ask) -> Result<(), String> {
        let prompt = self.prompt(ask);
        let t = now();
        let presence = self.approver.presence() && self.approver.available();
        let id = {
            let _g = self.store.lock();
            let mut all = Requests::load(self.store);
            all.tidy(t);
            if let Some(why) = all.limit(agent, self.rules.refusal_cooldown_s, t) {
                return Err(why);
            }
            let (state, until) = match presence {
                true => (State::Prompting, t + self.timeout().as_secs_f64() + 5.0),
                false => (State::Pending, t + self.rules.request_ttl_s as f64),
            };
            let r = Request {
                id: String::new(),
                agent: agent.into(),
                action: ask.action.clone(),
                facts: ask.facts.clone(),
                words: prompt.words.clone(),
                replay: ask.replay.clone(),
                at: t,
                until,
                state,
                decided: None,
                outcome: None,
            };
            let id = all.add(r);
            all.save(self.store);
            id
        };
        if !presence {
            return Err(self.pending_text(&id));
        }
        let v = self.approver.approve(&prompt, self.timeout());
        let (state, out) = match &v {
            Verdict::Approved => (State::Approved, Ok(())),
            Verdict::Refused(why) => (State::Refused, Err(format!("the owner refused ({why})"))),
            Verdict::TimedOut => (
                State::TimedOut,
                Err(format!(
                    "the owner did not answer within {}: not granted; ask again later",
                    human(self.timeout().as_secs_f64())
                )),
            ),
            Verdict::Unavailable(_) => (State::Pending, Err(self.pending_text(&id))),
        };
        let _g = self.store.lock();
        let mut all = Requests::load(self.store);
        if let Some(r) = all.get_mut(&id) {
            r.state = state;
            if state == State::Pending {
                r.until = now() + self.rules.request_ttl_s as f64;
            } else {
                r.decided = Some(now());
                r.outcome = out.as_ref().err().cloned();
            }
        }
        all.save(self.store);
        out
    }

    /// The oldest request waiting for the owner put to this approver, by a
    /// process that can show its dialog (the runner, in the owner's
    /// session): approved, it runs (`replay`); refused or unanswered, it
    /// ends; the agent is told. Unavailable here, it waits again. What
    /// happened, or none with nothing waiting or no presence approver.
    pub fn ask_next(&self, replay: &dyn Fn(&Request) -> Result<String, String>) -> Option<Asked> {
        if !self.approver.presence() {
            return None;
        }
        let req = {
            let _g = self.store.lock();
            let mut all = Requests::load(self.store);
            all.tidy(now());
            let r = all.requests.iter_mut().find(|r| r.state == State::Pending)?;
            r.state = State::Prompting;
            let req = r.clone();
            all.save(self.store);
            req
        };
        let ask = Ask {
            action: req.action.clone(),
            agent: Some(req.agent.clone()),
            facts: req.facts.clone(),
            words: req.words.clone(),
            replay: req.replay.clone(),
        };
        let (state, said) = match self.approver.approve(&self.prompt(&ask), self.timeout()) {
            Verdict::Unavailable(why) => {
                let _g = self.store.lock();
                let mut all = Requests::load(self.store);
                if let Some(r) = all.get_mut(&req.id).filter(|r| r.state == State::Prompting) {
                    r.state = State::Pending;
                }
                all.save(self.store);
                return Some(Asked::Unavailable(why));
            }
            Verdict::Approved => (State::Approved, None),
            Verdict::Refused(why) => (State::Refused, Some(format!("the owner refused ({why})"))),
            Verdict::TimedOut => (
                State::TimedOut,
                Some(format!(
                    "the owner did not answer within {}: ask again later",
                    human(self.timeout().as_secs_f64())
                )),
            ),
        };
        {
            let _g = self.store.lock();
            let mut all = Requests::load(self.store);
            if let Some(r) = all.get_mut(&req.id) {
                r.state = state;
                r.decided = Some(now());
            }
            all.save(self.store);
        }
        let outcome = match said {
            Some(s) => Err(s),
            None => replay(&req).map_err(|e| format!("approved, but it failed: {e}")),
        };
        let text = match &outcome {
            Ok(s) | Err(s) => s.clone(),
        };
        let _g = self.store.lock();
        let mut all = Requests::load(self.store);
        if let Some(r) = all.get_mut(&req.id) {
            r.outcome = Some(text.clone());
        }
        all.save(self.store);
        let verdict = if state == State::Approved { "approved" } else { "not approved" };
        notify(self.store, &req.agent, &format!("your request {} ({}) was {verdict}: {text}", req.id, req.facts));
        Some(Asked::Decided(outcome.map(|s| format!("request {} approved: {s}", req.id))))
    }

    fn pending_text(&self, id: &str) -> String {
        format!(
            "asked the owner: request {id} waits for them (`{c} approve {id}` or `{c} refuse {id}` at their terminal), expires in {}; you are told in `{c} notices`",
            human(self.rules.request_ttl_s as f64),
            c = cmd()
        )
    }
}

/// `approve ID` / `refuse ID [--why W]`, the owner's at their terminal:
/// confirmed by the owner's approver, then the request is run (`replay`)
/// or refused, and its agent told.
pub fn decide(
    gate: &Gate,
    id: &str,
    approve: bool,
    why: Option<String>,
    caller: Option<String>,
    replay: &dyn Fn(&Request) -> Result<String, String>,
) -> Result<String, String> {
    if caller.is_some() {
        return Err("agents neither approve nor refuse requests: the owner does, at their terminal".into());
    }
    let t = now();
    let req = {
        let _g = gate.store.lock();
        let mut all = Requests::load(gate.store);
        all.tidy(t);
        all.save(gate.store);
        all.requests.iter().find(|r| r.id == id).cloned().ok_or_else(|| format!("no request {id}"))?
    };
    if req.state != State::Pending {
        return Err(format!("request {id} is {:?}, not pending", req.state));
    }
    let verb = if approve { "approve" } else { "refuse" };
    let facts = format!("{verb} agent {}'s request {id}: {}", req.agent, req.facts);
    let ask = Ask { action: String::new(), agent: None, facts, words: req.words.clone(), replay: Vec::new() };
    gate.owner(&gate.prompt(&ask))?;
    let (state, text) =
        {
            let _g = gate.store.lock();
            let mut all = Requests::load(gate.store);
            let Some(r) = all.get_mut(id).filter(|r| r.state == State::Pending) else {
                return Err(format!("request {id} is no longer pending"));
            };
            r.state = if approve { State::Approved } else { State::Refused };
            r.decided = Some(now());
            let state = r.state;
            all.save(gate.store);
            (
                state,
                if approve {
                    None
                } else {
                    Some(why.clone().map_or("refused by the owner".into(), |w| {
                        format!("refused by the owner: {}", sanitize(&w, 200))
                    }))
                },
            )
        };
    let outcome = match (state, text) {
        (_, Some(t)) => Ok(t),
        _ => replay(&req),
    };
    let said = match &outcome {
        Ok(s) => s.clone(),
        Err(e) => format!("approved, but it failed: {e}"),
    };
    let _g = gate.store.lock();
    let mut all = Requests::load(gate.store);
    if let Some(r) = all.get_mut(id) {
        r.outcome = Some(said.clone());
    }
    all.save(gate.store);
    notify(gate.store, &req.agent, &format!("your request {id} ({}) was {verb}d: {said}", req.facts));
    outcome.map(|s| format!("request {id} {verb}d: {s}"))
}

fn notify(store: &Store, agent: &str, line: &str) {
    let _ = std::fs::create_dir_all(store.path("notices"));
    crate::store::append(&store.path(&format!("notices/{agent}.owner")), &format!("{line}\n"));
}

/// The agent's decided requests not yet told, as lines to append; cleared as read.
pub fn notices_for(store: &Store, agent: &str) -> String {
    let path = store.path(&format!("notices/{agent}.owner"));
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    text.lines().map(|l| format!("\nnotice: {l}")).collect()
}

/// Whether the runner can show the owner's dialog, as it last found:
/// `ok`, or why not. Absent: no runner, or an approver that needs no dialog.
const DIALOG: &str = "owner_dialog.txt";

pub fn set_dialog(store: &Store, state: Option<&str>) {
    let path = store.path(DIALOG);
    match state {
        Some(s) => {
            if std::fs::read_to_string(&path).ok().as_deref() != Some(s) {
                let _ = crate::store::write_atomic(&path, s.as_bytes());
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The line under waiting requests saying who will ask the owner.
fn dialog_line(store: &Store) -> Option<String> {
    let state = std::fs::read_to_string(store.path(DIALOG)).ok()?;
    crate::runner::serve::running(store)?;
    Some(match state.as_str() {
        "ok" => "  the runner puts each to the owner's dialog in turn".into(),
        why => format!(
            "  the runner cannot show the owner's dialog ({why}): approve at the terminal, or run the runner in the owner's session (README, \"The runner in the owner's session\")"
        ),
    })
}

/// The board's lines: requests waiting for the owner.
pub fn board_section(s: &mut String, store: &Store, t: f64) {
    let mut all = Requests::load(store);
    all.tidy(t);
    let open: Vec<&Request> = all.requests.iter().filter(|r| r.open()).collect();
    if open.is_empty() {
        return;
    }
    s.push_str("\nrequests for the owner:\n");
    for r in open {
        let words = r.words.as_deref().map_or(String::new(), |w| format!("; its words: \"{w}\""));
        let how = match r.state {
            State::Prompting => "being asked now".to_string(),
            _ => format!("`{c} approve {id}` / `{c} refuse {id}`", c = cmd(), id = r.id),
        };
        let _ = writeln!(s, "  {} {}: {}{words} ({how}, expires in {})", r.id, r.agent, r.facts, human(r.until - t));
    }
    if all.pending().next().is_some() {
        if let Some(line) = dialog_line(store) {
            let _ = writeln!(s, "{line}");
        }
    }
}

/// `requests`: every request of the last day.
pub fn list(store: &Store, t: f64) -> String {
    let mut all = Requests::load(store);
    all.tidy(t);
    let mut s = String::new();
    for r in &all.requests {
        let words = r.words.as_deref().map_or(String::new(), |w| format!(" \"{w}\""));
        let out = r.outcome.as_deref().map_or(String::new(), |o| format!(": {o}"));
        let _ = writeln!(s, "{} {:<8} {:?} {}{words}, {} ago{out}", r.id, r.agent, r.state, r.facts, human(t - r.at));
    }
    if s.is_empty() {
        s.push_str("no requests\n");
    }
    s
}
