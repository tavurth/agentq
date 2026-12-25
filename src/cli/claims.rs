//! Claims, readiness and fingerprints from the command line.

use std::path::Path;

use crate::board::overlap_warning;
use crate::claims::{normalize, Claims, Plan};
use crate::cli::{agent, take_flag};
use crate::config::Rules;
use crate::estimate::{human, parse_duration};
use crate::fingerprint;
use crate::graph::Graph;
use crate::names::cmd;
use crate::store::{now, Store};

fn paths(args: &[String], root: &Path) -> Vec<String> {
    args.iter().map(|p| normalize(p, root)).filter(|p| !p.is_empty()).collect()
}

/// `claim --agent NAME PATHS... [--next WHAT --in 15m]`: the paths claimed
/// (ready), the plan kept, overlaps with others' claims said.
pub fn claim(store: &Store, root: &Path, mut args: Vec<String>) -> Result<String, String> {
    let who = agent(&mut args)?;
    let next = take_flag(&mut args, "--next");
    let within = take_flag(&mut args, "--in");
    let ps = paths(&args, root);
    if ps.is_empty() && next.is_none() {
        return Err(format!("{} claim --agent NAME PATHS... [--next WHAT --in 15m]", cmd()));
    }
    let t = now();
    let _g = store.lock()?;
    let mut c = Claims::load_to_change(store)?;
    c.claim(&who, &ps, t);
    if let Some(what) = next {
        let at = t + within.as_deref().map(parse_duration).transpose()?.unwrap_or(0.0);
        c.plans.insert(who.clone(), Plan { what, at });
    }
    c.save(store)?;
    let mut out =
        format!("{who} claims {} (`{} unready --agent {who}` while a change spans files)", ps.join(", "), cmd());
    out.push_str(&crate::claims::stale::notices_for(store, &who));
    out.push_str(&crate::owner::notices_for(store, &who));
    for (a, b) in c.conflicts().iter().filter(|(a, b)| a.agent == who || b.agent == who) {
        out.push_str(&format!("\n{}", overlap_warning(a, b)));
    }
    Ok(out)
}

/// `release --agent NAME [PATHS]`: those claims dropped, or all and the plan.
pub fn release(store: &Store, root: &Path, mut args: Vec<String>) -> Result<String, String> {
    let who = agent(&mut args)?;
    let ps = paths(&args, root);
    let _g = store.lock()?;
    let mut c = Claims::load_to_change(store)?;
    let before = c.claims.len();
    c.release(&who, &ps);
    c.save(store)?;
    Ok(format!("{who} released {} claims", before - c.claims.len()))
}

/// `ready` / `unready --agent NAME [PATHS]`: the agent's claims (under
/// the paths, or all) marked whole or not; an error when none matched.
pub fn ready(store: &Store, root: &Path, mut args: Vec<String>, ready: bool) -> Result<String, String> {
    let who = agent(&mut args)?;
    let ps = paths(&args, root);
    let _g = store.lock()?;
    let mut c = Claims::load_to_change(store)?;
    let n = c.set_ready(&who, &ps, ready);
    if ready {
        c.said_ready.insert(who.clone(), now());
    }
    c.save(store)?;
    if n == 0 {
        return Err(format!("{who} has no claims there: `{} claim --agent {who} PATHS` first", cmd()));
    }
    Ok(format!("{who}: {n} claims {}", if ready { "ready" } else { "unready" }))
}

/// `claims`: who claims what and since when, plans, and overlaps.
pub fn list(store: &Store) -> String {
    let c = Claims::load(store);
    let t = now();
    let mut s = String::new();
    for x in &c.claims {
        s.push_str(&format!(
            "{:<6} {:<48} {}, {} ago\n",
            x.agent,
            x.path,
            if x.ready { "ready" } else { "UNREADY" },
            human(t - x.since)
        ));
    }
    for (a, p) in &c.plans {
        s.push_str(&format!(
            "{a:<6} next: {} at ~{}\n",
            p.what,
            if p.at >= t { format!("in {}", human(p.at - t)) } else { format!("{} overdue", human(t - p.at)) }
        ));
    }
    for (a, b) in c.conflicts() {
        s.push_str(&format!("{}\n", overlap_warning(a, b)));
    }
    if s.is_empty() {
        s.push_str("no claims\n");
    }
    s
}

/// `claims --json`: the claims as JSON, for an agent to read rather than
/// parse the text.
pub fn list_json(store: &Store) -> String {
    let c = Claims::load(store);
    serde_json::to_string_pretty(&c).unwrap_or_else(|e| format!("could not write the claims as JSON: {e}"))
}

/// `fingerprint KIND|BINARY`: the binary's sources now, and its last build.
pub fn show_fingerprint(store: &Store, rules: &Rules, root: &Path, name: &str) -> Result<String, String> {
    if rules.cargo.is_none() {
        return Err("fingerprints are of cargo binaries: the config has no [cargo] section".into());
    }
    let bin = rules
        .binaries()
        .find(|b| b.bin == name || b.path() == name)
        .cloned()
        .or_else(|| rules.kinds.get(name).and_then(|k| k.binary.clone()))
        .ok_or_else(|| format!("no binary {name:?} in the config (a kind or a binary name)"))?;
    let graph = Graph::load(root)?;
    let now_files = fingerprint::snapshot(store, root, &fingerprint::inputs(root, &bin, &graph));
    let fp = fingerprint::fingerprint(&now_files);
    let mut s = format!("{}\nsources now: {fp} ({} files)", bin.path(), now_files.len());
    let records = fingerprint::records(store);
    let (exists, valid) =
        crate::runner::binary_state(&root.join(bin.path()), records.get(&bin.path()).map(|r| r.built_at));
    match (records.get(&bin.path()), exists, valid) {
        (_, false, _) => s.push_str("\nbuilt: not built"),
        (Some(r), true, true) => {
            s.push_str(&format!("\nbuilt: {} ({} ago, batch {})", r.fingerprint, human(now() - r.built_at), r.ticket));
            let current = fingerprint::crate_hashes(&now_files, &graph);
            let moved: Vec<&String> =
                r.crates.iter().filter(|(c, h)| current.get(*c) != Some(*h)).map(|(c, _)| c).collect();
            if !moved.is_empty() {
                s.push_str(&format!(
                    "\nmoved since: {}",
                    moved.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        _ => s.push_str("\nbuilt: outside the queue, sources unknown (the next `built` request builds it)"),
    }
    s.push_str(&format!("\npin this state: --needs fingerprint={fp}"));
    Ok(s)
}
