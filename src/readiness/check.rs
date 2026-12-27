//! Readiness, tier 4: before a batch builds over other agents' changed
//! Rust files that parse and are quiet, one `cargo check` of the crates
//! holding them, under `nice` with a low `-j`, once for each state of the
//! changed files. Errors in those files hold the batch as an unready claim
//! would, and their owners are told.

use std::collections::BTreeSet;
use std::fs;

use serde::{Deserialize, Serialize};

use crate::cargo::json as cargo_json;
use crate::claims::Claims;
use crate::exec::RunSpec;
use crate::fingerprint;
use crate::readiness::Block;
use crate::runner::Runner;
use crate::store::{read_json, write_json};

#[derive(Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct CheckState {
    /// The changed Rust files' fingerprint the check ran on.
    pub key: String,
    pub blocks: Vec<Block>,
}

/// The changed Rust files' state, as a key.
pub fn state_key(r: &Runner, changed: &[String]) -> String {
    let rs: Vec<String> = changed.iter().filter(|f| f.ends_with(".rs")).cloned().collect();
    fingerprint::fingerprint(&fingerprint::snapshot(&r.store, &r.root, &rs))
}

/// The last check's blocks while the changed files are as they were.
pub fn standing(r: &Runner, changed: &[String]) -> Vec<Block> {
    if r.rules.cargo.as_ref().is_none_or(|c| !c.check_before_build) {
        return Vec::new();
    }
    let state: CheckState = read_json(&r.store.path("check_state.json")).unwrap_or_default();
    if state.blocks.is_empty() {
        return Vec::new();
    }
    match state.key == state_key(r, changed) {
        true => state.blocks,
        false => Vec::new(),
    }
}

/// Runs the check when the batch compiles others' changed files; the
/// blocks it found (none: build).
pub fn check(
    r: &Runner,
    batch: &str,
    tickets: &[String],
    crates: &BTreeSet<String>,
    members: &BTreeSet<String>,
    changed: &[String],
) -> Vec<Block> {
    let Some(rules) = r.rules.cargo.as_ref().filter(|c| c.check_before_build) else {
        return Vec::new();
    };
    let graph = r.graph();
    let claims = Claims::load(&r.store);
    let others: Vec<&String> = changed
        .iter()
        .filter(|f| f.ends_with(".rs"))
        .filter(|f| graph.crate_of(f).is_some_and(|c| crates.contains(c)))
        .filter(|f| claims.owner(f).is_none_or(|o| !members.contains(o)))
        .collect();
    if others.is_empty() {
        return Vec::new();
    }
    let key = state_key(r, changed);
    let state: CheckState = read_json(&r.store.path("check_state.json")).unwrap_or_default();
    if state.key == key {
        return state.blocks;
    }
    let mut holding: Vec<String> = others.iter().filter_map(|f| graph.crate_of(f).map(String::from)).collect();
    holding.sort();
    holding.dedup();
    let dir = r.store.batch_dir(batch);
    let mut args = vec!["-n".to_string(), rules.check_nice.to_string(), "cargo".into(), "check".into()];
    args.extend(["--keep-going".into(), "--message-format=json".into()]);
    for c in &holding {
        args.extend(["-p".into(), c.clone()]);
    }
    let spec = RunSpec {
        program: "nice".into(),
        args,
        cwd: r.root.clone(),
        env: vec![("CARGO_BUILD_JOBS".into(), rules.check_jobs.to_string())],
        timeout_s: 1800,
        log: dir.join("ready_check.log"),
        stdout: Some(dir.join("ready_check.json")),
        cancel_when: tickets.iter().map(|t| r.cancel_file(t)).collect(),
        stop_when: Vec::new(),
    };
    crate::store::or_warn(
        fs::write(&spec.log, format!("== readiness check before batch {batch}: {}\n", spec.line())),
        "write the log",
        &spec.log,
    );
    let exit = r.exec.run(&spec);
    if exit == crate::exec::Exit::Cancelled {
        return Vec::new();
    }
    let out = cargo_json::parse(&fs::read_to_string(dir.join("ready_check.json")).unwrap_or_default(), &r.root, &graph);
    crate::store::append(&spec.log, &format!("{}== exit: {exit}\n", out.diagnostics_section()));
    let blocks: Vec<Block> = out
        .errors
        .iter()
        .filter(|d| others.contains(&&d.file))
        .map(|d| Block {
            path: d.file.clone(),
            owner: claims.owner(&d.file).map(String::from),
            why: format!("cargo check: {} at line {}", d.message, d.line),
        })
        .collect();
    crate::store::warned(write_json(&r.store.path("check_state.json"), &CheckState { key, blocks: blocks.clone() }));
    blocks
}
