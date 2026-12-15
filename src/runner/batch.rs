//! Several tickets' asks of one binary in one process (a kind's `batch`
//! rule): one file of asks, one run, then the log split back by the asks'
//! markers so each requester gets its own section, exit and PNGs. An ask
//! the process never reached is queued again to run alone.

use std::fs;
use std::path::{Path, PathBuf};

use crate::cargo::attribute;
use crate::claims::Claims;
use crate::exec::{Exit, RunSpec};
use crate::fingerprint;
use crate::job::{Job, Status};
use crate::runner::job::{changed_since_built, link_pngs, run_args, send_back};
use crate::runner::{binary_state, Runner};
use crate::store::append;

/// One ask's part of the process's output.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Section {
    pub text: String,
    pub started: bool,
    /// The code its exit marker gave.
    pub exit: Option<i32>,
}

/// The file of asks: one a line, arguments split by tabs.
pub fn asks_file(asks: &[Vec<String>]) -> String {
    asks.iter().map(|a| a.join("\t") + "\n").collect()
}

/// The output before any ask's marker (said to every requester), and each
/// of `n` asks' sections by `== ask N: start` and `== ask N: exit CODE`.
pub fn split(log: &str, n: usize) -> (String, Vec<Section>) {
    let mut shared = String::new();
    let mut sections = vec![Section::default(); n];
    let mut at: Option<usize> = None;
    for line in log.lines() {
        if let Some((k, what)) = marker(line).filter(|(k, _)| (1..=n).contains(k)) {
            let s = &mut sections[k - 1];
            match what.strip_prefix("exit ") {
                None if what == "start" => {
                    s.started = true;
                    at = Some(k - 1);
                }
                Some(code) => {
                    s.exit = code.split_whitespace().next().and_then(|c| c.parse().ok()).or(Some(1));
                    at = None;
                }
                None => {}
            }
            s.text.push_str(line);
            s.text.push('\n');
            continue;
        }
        let into = match at {
            Some(k) => &mut sections[k].text,
            None => &mut shared,
        };
        into.push_str(line);
        into.push('\n');
    }
    (shared, sections)
}

/// `== ask N: WHAT` read apart.
fn marker(line: &str) -> Option<(usize, &str)> {
    let rest = line.trim().strip_prefix("== ask ")?;
    let (n, what) = rest.split_once(": ")?;
    Some((n.parse().ok()?, what.trim()))
}

/// The PNG paths an ask's section names (absolute, or from `root`), as
/// found on disk.
pub fn pngs_named(text: &str, root: &Path) -> Vec<PathBuf> {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out: Vec<PathBuf> = text
        .split_whitespace()
        .filter(|w| w.ends_with(".png"))
        .filter_map(|w| fs::canonicalize(root.join(w)).ok())
        .filter_map(|p| p.strip_prefix(&canon_root).ok().map(|rel| root.join(rel)))
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn run(r: &Runner, batch: &str, tickets: &[String], notes: &[String]) {
    let jobs: Vec<Job> = tickets.iter().filter_map(|t| r.store.job(t)).collect();
    let Some(kind) = jobs.first().and_then(|j| r.rules.kinds.get(&j.kind)) else {
        return;
    };
    let (Some(rule), Some(bin)) = (&kind.batch, &kind.binary) else {
        return;
    };
    let path = bin.path();
    let members: Vec<Job> = jobs
        .into_iter()
        .filter(|j| changed_since_built(r, j, &path).is_none_or(|why| !send_back(r, &j.ticket, &why)))
        .collect();
    if members.len() < 2 {
        if let Some(j) = members.first() {
            crate::runner::job::run(r, &j.ticket, notes);
        }
        return;
    }
    let dir = r.store.batch_dir(batch);
    let asks = dir.join("asks.tsv");
    let lines: Vec<Vec<String>> = members.iter().map(|j| run_args(kind, &j.args).0).collect();
    if let Err(e) = fs::write(&asks, asks_file(&lines)) {
        for j in &members {
            r.finish(&j.ticket, &Exit::NotRun(format!("{}: {e}", asks.display())), notes.to_vec());
        }
        return;
    }
    let record = fingerprint::records(&r.store).remove(&path);
    let (_, valid) = binary_state(&r.root.join(&path), record.as_ref().map(|x| x.built_at));
    let fp = record.filter(|_| valid).map_or_else(|| "unrecorded (built outside the queue)".into(), |x| x.fingerprint);
    let log = dir.join("run.log");
    let spec = RunSpec {
        program: r.root.join(&path).to_string_lossy().into(),
        args: vec![rule.flag.clone(), asks.to_string_lossy().into()],
        cwd: r.root.clone(),
        env: kind.env(),
        timeout_s: kind.timeout_s().saturating_mul(members.len() as u64),
        log: log.clone(),
        stdout: None,
        cancel_when: members.iter().map(|j| r.cancel_file(&j.ticket)).collect(),
    };
    let who: Vec<String> = members.iter().map(|j| format!("{} {}", j.ticket, j.agent)).collect();
    let _ = fs::write(&log, format!("== batch {batch}: {} (asks for {})\n", spec.line(), who.join(", ")));
    let exit = r.exec.run(&spec);
    let text = fs::read_to_string(&log).unwrap_or_default();
    append(&log, &format!("== process exit: {exit}\n"));
    let (shared, sections) = split(&text, members.len());
    let claims = Claims::load(&r.store);
    for (k, (job, section)) in members.iter().zip(sections).enumerate() {
        let mut own = notes.to_vec();
        own.push(format!(
            "ask {} of {} in one {path} process, batch {batch} ({})",
            k + 1,
            members.len(),
            who.join(", ")
        ));
        own.push(format!(
            "ran on {path}, fingerprint {fp}, {}",
            if job.rebuilt { "built for it" } else { "no rebuild needed" }
        ));
        let cancelled = r.store.job(&job.ticket).is_some_and(|j| j.cancel) || exit == Exit::Cancelled;
        if !section.started && !cancelled {
            r.store.update(&job.ticket, |j| {
                j.status = Status::Queued;
                j.solo = true;
                j.started = None;
                j.batch = None;
                j.notes
                    .push(format!("batch {batch}'s process ended ({exit}) before your ask: queued again to run alone"));
            });
            continue;
        }
        let own_exit = match (cancelled, section.exit) {
            (true, _) => Exit::Cancelled,
            (false, Some(c)) => Exit::Code(c),
            (false, None) if exit.passed() => Exit::NotRun("the process ended inside this ask without its exit".into()),
            (false, None) => exit.clone(),
        };
        let mine = r.store.results(&job.ticket);
        let (line, own_text) = (job.line(), &section.text);
        let body = format!(
            "== {} {}: {line}\n{shared}{own_text}== process exit: {exit}\n== exit: {own_exit}\n",
            job.ticket, job.agent
        );
        let _ = fs::write(mine.join("log"), body);
        let pngs = link_pngs(r, pngs_named(&section.text, &r.root), &mine.join("png"));
        if !own_exit.passed() && r.rules.cargo.is_some() {
            own.extend(attribute::from_log(&section.text, &r.root).iter().map(|d| attribute::describe(d, &claims)));
        }
        r.store.update(&job.ticket, |j| {
            j.fingerprint = Some(fp.clone());
            j.pngs = pngs.iter().map(|p| p.to_string_lossy().into()).collect();
        });
        r.finish(&job.ticket, &own_exit, own);
    }
}
