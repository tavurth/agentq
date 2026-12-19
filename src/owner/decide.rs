//! The owner's decision at their terminal on a waiting request, and what
//! its agent is told.

use super::prompt::sanitize;
use super::requests::{Request, Requests, State};
use super::{Ask, Gate};
use crate::store::{now, Store};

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
        let _g = gate.store.lock()?;
        let mut all = Requests::load_to_change(gate.store)?;
        all.tidy(t);
        all.save(gate.store)?;
        all.requests.iter().find(|r| r.id == id).cloned().ok_or_else(|| format!("no request {id}"))?
    };
    if req.state != State::Pending {
        return Err(format!("request {id} is {:?}, not pending", req.state));
    }
    let verb = if approve { "approve" } else { "refuse" };
    let facts = format!("{verb} agent {}'s request {id}: {}", req.agent, req.facts);
    let ask = Ask { action: String::new(), agent: None, facts, words: req.words.clone(), replay: Vec::new() };
    gate.owner(&gate.prompt(&ask))?;
    {
        let _g = gate.store.lock()?;
        let mut all = Requests::load_to_change(gate.store)?;
        let Some(r) = all.get_mut(id).filter(|r| r.state == State::Pending) else {
            return Err(format!("request {id} is no longer pending"));
        };
        r.state = if approve { State::Approved } else { State::Refused };
        r.decided = Some(now());
        all.save(gate.store)?;
    }
    let outcome = match approve {
        true => replay(&req),
        false => {
            Ok(why.map_or("refused by the owner".into(), |w| format!("refused by the owner: {}", sanitize(&w, 200))))
        }
    };
    let said = match &outcome {
        Ok(s) => s.clone(),
        Err(e) => format!("approved, but it failed: {e}"),
    };
    // The decision is made and acted on: an outcome that cannot be kept is
    // warned of, not made the command's failure.
    crate::store::warned(Requests::update(gate.store, id, |r| r.outcome = Some(said.clone())));
    notify(gate.store, &req.agent, &format!("your request {id} ({}) was {verb}d: {said}", req.facts));
    outcome.map(|s| format!("request {id} {verb}d: {s}"))
}

pub(super) fn notify(store: &Store, agent: &str, line: &str) {
    crate::store::notices_dir(store);
    crate::store::append(&store.path(&format!("notices/{agent}.owner")), &format!("{line}\n"));
}

/// The agent's decided requests not yet told, as lines to append; cleared as read.
pub fn notices_for(store: &Store, agent: &str) -> String {
    let text = crate::store::take_file(&store.path(&format!("notices/{agent}.owner")));
    crate::claims::stale::notice_lines(&text)
}
