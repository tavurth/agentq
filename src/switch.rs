//! The owner's switches: on/off choices named in the config (`[switches]`)
//! that jobs read from their environment, `{PREFIX}_SWITCH_NAME=on`. Turning
//! one on or off goes through the gate as `switch NAME on` / `switch NAME
//! off`, so the config's `owner.gated` decides which need the owner.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cli::{asker, flag_words, take_flag};
use crate::config::Rules;
use crate::estimate::human;
use crate::names::{cmd, env_var};
use crate::owner::{Ask, Gate};
use crate::store::{load_state, read_state, save_json, Store};

/// One switch as last set.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct State {
    pub on: bool,
    pub by: String,
    pub since: f64,
}

/// Every switch ever set, by name, in `switches.json`.
/// A file that cannot be read is warned of and read as none set.
pub fn load(store: &Store) -> BTreeMap<String, State> {
    load_state(&store.path("switches.json"), "the switches")
}

fn save(store: &Store, all: &BTreeMap<String, State>) -> Result<(), String> {
    save_json(&store.path("switches.json"), all, "save the switches to")
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// `{PREFIX}_SWITCH_NAME` and `on` or `off`, for every configured switch.
pub fn env(store: &Store, rules: &Rules) -> Vec<(String, String)> {
    let all = load(store);
    rules
        .switches
        .keys()
        .map(|n| {
            let on = all.get(n).is_some_and(|s| s.on);
            (env_var(&format!("SWITCH_{}", n.to_uppercase())), if on { "on" } else { "off" }.to_string())
        })
        .collect()
}

/// The board's lines: the switches that are on.
pub fn board_lines(store: &Store, rules: &Rules, now: f64) -> Vec<String> {
    let all = load(store);
    rules
        .switches
        .iter()
        .filter_map(|(n, sw)| {
            let s = all.get(n).filter(|s| s.on)?;
            Some(format!("switch {n}: on since {} ago ({}): {}", human(now - s.since), s.by, sw.about))
        })
        .collect()
}

/// `switch [NAME [on|off]] [--why W]`: lists the switches, says one, or
/// sets it through the gate.
pub fn command(store: &Store, rules: &Rules, gate: &Gate, mut args: Vec<String>, now: f64) -> Result<String, String> {
    let who = asker(&mut args)?;
    let why = take_flag(&mut args, "--why");
    let all = load(store);
    let word = |n: &str| if all.get(n).is_some_and(|s| s.on) { "on" } else { "off" };
    let Some(name) = args.first() else {
        if rules.switches.is_empty() {
            return Ok("no switches in the config ([switches.NAME])".into());
        }
        let lines: Vec<String> =
            rules.switches.iter().map(|(n, s)| format!("{n:<12} {:<3} {}", word(n), s.about)).collect();
        return Ok(lines.join("\n"));
    };
    let Some(switch) = rules.switches.get(name) else {
        let names: Vec<&str> = rules.switches.keys().map(String::as_str).collect();
        return Err(format!("no switch {name:?}; switches: {}", names.join(", ")));
    };
    let on = match args.get(1).map(String::as_str) {
        Some("on") => true,
        Some("off") => false,
        None => return Ok(format!("{name} is {} ({} switch {name} on|off)", word(name), cmd())),
        Some(other) => return Err(format!("{other:?}: {} switch {name} on|off", cmd())),
    };
    let state = if on { "on" } else { "off" };
    let mut replay = vec!["switch".to_string(), name.clone(), state.into()];
    replay.extend(flag_words("--agent", who.as_ref()));
    replay.extend(flag_words("--why", why.as_ref()));
    let facts = format!("switch {name} {state}: {}", switch.about);
    gate.allow(&Ask { action: format!("switch {name} {state}"), agent: who.clone(), facts, words: why, replay })?;
    let _g = store.lock()?;
    let mut all: BTreeMap<String, State> = read_state(&store.path("switches.json"), "the switches")?;
    all.insert(name.clone(), State { on, by: who.unwrap_or_else(|| "owner".into()), since: now });
    save(store, &all)?;
    Ok(format!("switch {name} {state}: {}", switch.about))
}
