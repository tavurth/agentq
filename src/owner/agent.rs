//! An agent's request of a gated command: put to the owner's dialog at
//! once where a presence approver can show it, else left waiting for the
//! runner's dialog or the owner's terminal.

use super::approver::Verdict;
use super::decide::notify;
use super::requests::{Request, Requests, State};
use super::{Ask, Asked, Gate};
use crate::estimate::human;
use crate::store::{now, warned};

impl Gate<'_> {
    pub(super) fn agent(&self, agent: &str, ask: &Ask) -> Result<(), String> {
        let prompt = self.prompt(ask);
        let t = now();
        let presence = self.approver.presence() && self.approver.available();
        let id = {
            let _g = self.store.lock()?;
            let mut all = Requests::load_to_change(self.store)?;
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
            all.save(self.store)?;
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
        Requests::update(self.store, &id, |r| {
            r.state = state;
            if state == State::Pending {
                r.until = now() + self.rules.request_ttl_s as f64;
            } else {
                r.decided = Some(now());
                r.outcome = out.as_ref().err().cloned();
            }
        })?;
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
        // The runner asks again at its next look: a state it cannot keep is warned of once.
        let req = warned(self.take_pending()).flatten()?;
        let ask = Ask {
            action: req.action.clone(),
            agent: Some(req.agent.clone()),
            facts: req.facts.clone(),
            words: req.words.clone(),
            replay: req.replay.clone(),
        };
        let (state, said) = match self.approver.approve(&self.prompt(&ask), self.timeout()) {
            Verdict::Unavailable(why) => {
                warned(Requests::update(self.store, &req.id, |r| {
                    if r.state == State::Prompting {
                        r.state = State::Pending;
                    }
                }));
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
        // The owner's decision is acted on even if it cannot be kept: warned of.
        warned(Requests::update(self.store, &req.id, |r| {
            r.state = state;
            r.decided = Some(now());
        }));
        let outcome = match said {
            Some(s) => Err(s),
            None => replay(&req).map_err(|e| format!("approved, but it failed: {e}")),
        };
        let text = match &outcome {
            Ok(s) | Err(s) => s.clone(),
        };
        warned(Requests::update(self.store, &req.id, |r| r.outcome = Some(text.clone())));
        let verdict = if state == State::Approved { "approved" } else { "not approved" };
        notify(self.store, &req.agent, &format!("your request {} ({}) was {verdict}: {text}", req.id, req.facts));
        Some(Asked::Decided(outcome.map(|s| format!("request {} approved: {s}", req.id))))
    }

    /// The oldest request waiting for the owner, marked as being asked now.
    fn take_pending(&self) -> Result<Option<Request>, String> {
        let _g = self.store.lock()?;
        let mut all = Requests::load_to_change(self.store)?;
        all.tidy(now());
        let Some(r) = all.requests.iter_mut().find(|r| r.state == State::Pending) else { return Ok(None) };
        r.state = State::Prompting;
        let req = r.clone();
        all.save(self.store)?;
        Ok(Some(req))
    }
}
