//! The owner's grant of priority: while it lasts, the agent's queued jobs
//! start before other agents' in every lane. Running jobs are never
//! stopped; a hold still holds them and another agent's unready files still
//! hold their builds. Only the owner grants (the gate, `owner`); an agent
//! may ask. Every grant ends by itself. Kept in `priority.json`, read like
//! the hold: one small file.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::cli::{flag_words, take_flag};
use crate::config::Rules;
use crate::estimate::{brief, human, parse_duration};
use crate::names::cmd;
use crate::owner::{Ask, Gate};
use crate::store::{load_state, read_state, save_json, Store};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Grant {
    pub agent: String,
    pub since: f64,
    /// Unix seconds when it ends by itself.
    pub until: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Grants {
    pub grants: Vec<Grant>,
}

impl Grants {
    /// The grants to read; a file that cannot be read is warned of and read as none.
    pub fn load(store: &Store) -> Grants {
        load_state(&store.path("priority.json"), "the priority grants")
    }

    /// The grants to change, under the state lock: a file that cannot be
    /// read is an error, never written over.
    pub fn load_to_change(store: &Store) -> Result<Grants, String> {
        read_state(&store.path("priority.json"), "the priority grants")
    }

    pub fn save(&self, store: &Store) -> Result<(), String> {
        save_json(&store.path("priority.json"), self, "save the priority grants to")
    }

    /// The grants still running at `now`.
    pub fn live(&self, now: f64) -> impl Iterator<Item = &Grant> {
        self.grants.iter().filter(move |g| g.until > now)
    }

    /// The agents whose jobs go first at `now`.
    pub fn first(&self, now: f64) -> BTreeSet<String> {
        self.live(now).map(|g| g.agent.clone()).collect()
    }

    /// Grants (or renews) the agent's priority; ended grants are dropped.
    pub fn grant(&mut self, agent: &str, now: f64, secs: f64) {
        self.grants.retain(|g| g.until > now && g.agent != agent);
        self.grants.push(Grant { agent: agent.into(), since: now, until: now + secs });
    }

    /// Ends the agent's grant, or every grant; how many were live.
    pub fn revoke(&mut self, agent: Option<&str>, now: f64) -> usize {
        let before = self.live(now).count();
        self.grants.retain(|g| g.until > now && agent.is_some_and(|a| a != g.agent));
        before - self.live(now).count()
    }
}

/// The board's line, when any grant is live.
pub fn board_line(store: &Store, now: f64) -> Option<String> {
    let g = Grants::load(store);
    let live: Vec<String> = g.live(now).map(|g| format!("{} (ends in {})", g.agent, human(g.until - now))).collect();
    (!live.is_empty())
        .then(|| format!("priority: {}: their jobs start first in every lane (the owner's grant)", live.join(", ")))
}

/// `priority [AGENT] [--for 30m] [--why W] | priority off [AGENT]`.
/// Granting, and ending another's grant, are gated (`owner.gated` holds
/// `priority`): the owner is asked. An agent (`--agent NAME`, or the
/// environment, given here as `env_agent`) may ask for its own priority,
/// which puts the request to the owner, and may give up its own at once.
pub fn command(
    store: &Store,
    rules: &Rules,
    mut args: Vec<String>,
    gate: &Gate,
    env_agent: Option<String>,
    now: f64,
) -> Result<String, String> {
    let as_agent = match take_flag(&mut args, "--agent").or(env_agent).filter(|a| !a.trim().is_empty()) {
        Some(a) => Some(crate::owner::prompt::agent_name(&a)?),
        None => None,
    };
    let within = take_flag(&mut args, "--for");
    let why = take_flag(&mut args, "--why");
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    // The positional words are agent names or `off`; a name is checked like
    // `--agent`'s, as it is kept in `priority.json` and shown on the board.
    for w in words.iter().filter(|w| **w != "off") {
        crate::owner::prompt::agent_name(w)?;
    }
    let asking = within.is_some() || why.is_some();
    let c = cmd();
    match (words.as_slice(), as_agent) {
        ([], None) => Ok(board_line(store, now)
            .unwrap_or_else(|| format!("priority: nobody ({c} priority AGENT [--for 30m], the owner's)"))),
        ([], Some(me)) if !asking => Ok(board_line(store, now).unwrap_or_else(|| {
            format!("priority: nobody ({c} priority --agent {me} --for 30m --why WHY asks the owner)")
        })),
        (["off", rest @ ..], Some(me)) => {
            if rest.iter().any(|a| *a != me) {
                return Err(format!("{me} may give up only its own priority; the owner ends another's"));
            }
            revoke(store, Some(&me), now)
        }
        (["off"], None) => {
            gate.allow(&ask(None, "end every agent's priority", None, vec!["priority".into(), "off".into()]))?;
            revoke(store, None, now)
        }
        (["off", who], None) => {
            let replay = vec!["priority".into(), "off".into(), who.to_string()];
            gate.allow(&ask(None, &format!("end {who}'s priority"), None, replay))?;
            revoke(store, Some(who), now)
        }
        ([who], Some(me)) if *who != me => {
            Err(format!("{me}: an agent asks priority only for itself ({c} priority --agent {me} --for 30m --why WHY)"))
        }
        ([], Some(me)) => grant(store, rules, gate, Wish { who: &me.clone(), me: Some(me), within, why }, now),
        ([who], me) => grant(store, rules, gate, Wish { who, me, within, why }, now),
        _ => Err(format!(
            "{c} priority AGENT [--for 30m] | {c} priority --agent ME --for 30m --why WHY | {c} priority off [AGENT] | {c} priority"
        )),
    }
}

/// A grant as asked: for whom, by which agent (none: the owner), how long
/// and the asker's reason.
struct Wish<'a> {
    who: &'a str,
    me: Option<String>,
    within: Option<String>,
    why: Option<String>,
}

fn ask(agent: Option<String>, facts: &str, words: Option<String>, replay: Vec<String>) -> Ask {
    Ask { action: "priority".into(), agent, facts: facts.into(), words, replay }
}

fn grant(store: &Store, rules: &Rules, gate: &Gate, wish: Wish, now: f64) -> Result<String, String> {
    let Wish { who, me, within, why } = wish;
    let secs = match within.as_deref() {
        Some(w) => parse_duration(w)?,
        None => rules.priority.default_s as f64,
    };
    if secs <= 0.0 || secs > rules.priority.max_s as f64 {
        return Err(format!("--for runs from 1s to {} (priority.max_s)", human(rules.priority.max_s as f64)));
    }
    let mut replay = vec!["priority".to_string(), who.to_string(), "--for".into(), format!("{}s", secs.round())];
    replay.extend(flag_words("--agent", me.as_ref()));
    replay.extend(flag_words("--why", why.as_ref()));
    let facts = match me.as_deref() == Some(who) {
        true => format!("priority for {}", brief(secs)),
        false => format!("give {who} priority for {}", brief(secs)),
    };
    gate.allow(&ask(me, &facts, why, replay))?;
    let _g = store.lock()?;
    let mut g = Grants::load_to_change(store)?;
    g.grant(who, now, secs);
    g.save(store)?;
    Ok(format!(
        "{who} has priority for {}: its queued jobs start first in each lane; running jobs finish; holds and unready files still hold it",
        human(secs)
    ))
}

fn revoke(store: &Store, agent: Option<&str>, now: f64) -> Result<String, String> {
    let _g = store.lock()?;
    let mut g = Grants::load_to_change(store)?;
    let n = g.revoke(agent, now);
    g.save(store)?;
    Ok(match (agent, n) {
        (Some(a), 0) => format!("{a} had no priority"),
        (Some(a), _) => format!("{a}'s priority ended"),
        (None, n) => format!("{n} grants of priority ended"),
    })
}
