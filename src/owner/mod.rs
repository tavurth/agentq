//! The owner's gate. A gated command (the config's `owner.gated`) runs only
//! once the owner approves it. The owner's own request is approved by the
//! configured approver (Touch ID, polkit, sudo or a code at the terminal).
//! An agent may ask too: its request is put to the owner through an
//! approver that needs the owner's body (a finger, a password in the
//! system's dialog), never through the terminal code, and the agent waits
//! a bounded time. Where no such approver can ask (no session, SSH), the
//! request waits for the owner's `approve` or `refuse` at their terminal,
//! and expires. One open request an agent, and a cooldown after a refusal.

mod agent;
pub mod approver;
mod board;
mod decide;
pub mod prompt;
pub mod requests;
pub mod session;
#[cfg(target_os = "macos")]
pub mod touch_id;

use std::time::Duration;

use serde::Deserialize;

use crate::estimate::human;
use crate::names::cmd;
use crate::store::Store;
use approver::{Approver, Tty, Verdict};
use prompt::{agent_name, sanitize, Prompt};
use requests::Request;

pub use board::{board_section, list, set_dialog};
pub use decide::{decide, notices_for};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OwnerRules {
    /// Yield while an outside program carries an owner flag.
    pub yield_on_interactive: bool,
    pub resume_after_s: u64,
    /// `auto`, `touch-id`, `polkit`, `sudo`, `tty` or `none`.
    pub approver: String,
    pub session: Option<session::Session>,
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
            yield_on_interactive: false,
            resume_after_s: 15,
            approver: "auto".into(),
            session: None,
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
        self.backend().map(|_| ())
    }

    fn backend(&self) -> Result<Box<dyn Approver>, String> {
        if let Some(session) = &self.session {
            if self.approver != "auto" || !session.socket.is_absolute() {
                return Err("owner.session requires an absolute socket and owner.approver = auto".into());
            }
            return Ok(Box::new(session.clone()));
        }
        approver::named(&self.approver)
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
        Ok(Gate { rules, store, approver: rules.backend()?, replaying: None })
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
        if self.rules.session.is_none() && matches!(v, Verdict::Unavailable(_)) && self.approver.name() != Tty.name() {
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

    fn pending_text(&self, id: &str) -> String {
        format!(
            "asked the owner: request {id} waits for them (`{c} approve {id}` or `{c} refuse {id}` at their terminal), expires in {}; you are told in `{c} notices`",
            human(self.rules.request_ttl_s as f64),
            c = cmd()
        )
    }
}
