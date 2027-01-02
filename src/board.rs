//! The board: the hold, the runner, the claims and their plans, what runs,
//! what waits and when it starts, and what finished.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use crate::claims::Claims;
use crate::config::Rules;
use crate::estimate::{self, human};
use crate::extension::Extension;
use crate::job::Job;
use crate::names::cmd;
use crate::plan;
use crate::store::{Store, Timing};

pub fn render(store: &Store, rules: &Rules, exts: &[Box<dyn Extension>], now: f64) -> String {
    let mut s = String::new();
    hold_line(&mut s, store, rules, now);
    let runner = crate::runner::running(store);
    runner_lines(&mut s, rules, runner);
    for line in exts.iter().flat_map(|e| e.board(store, now)) {
        let _ = writeln!(s, "{line}");
    }
    for line in crate::switch::board_lines(store, rules, now) {
        let _ = writeln!(s, "{line}");
    }
    if let Some(line) = crate::priority::board_line(store, now) {
        let _ = writeln!(s, "{line}");
    }
    claims_section(&mut s, &Claims::load(store), now);
    let jobs = store.jobs();
    breaking_section(&mut s, &jobs, now);
    crate::claims::stale::board_section(&mut s, store, now);
    crate::owner::board_section(&mut s, store, now);
    let timings = store.timings();
    running_section(&mut s, &jobs, &timings, rules, now);
    queued_section(&mut s, store, &jobs, &timings, rules, now);
    recent_section(&mut s, &jobs, rules, now);
    s
}

/// `board --json`: the board's state as JSON, for an agent to read rather
/// than parse the text.
pub fn render_json(store: &Store, rules: &Rules, now: f64) -> String {
    let body = serde_json::json!({
        "now": now,
        "hold": store.hold(rules.hold.max_s, now),
        "runner": crate::runner::running(store),
        "claims": Claims::load(store),
        "priority": crate::priority::Grants::load(store),
        "jobs": store.jobs(),
    });
    serde_json::to_string_pretty(&body).unwrap_or_else(|e| format!("could not write the board as JSON: {e}"))
}

/// One claimed file's error and the jobs it holds.
struct Breaking {
    message: String,
    held: Vec<String>,
    since: f64,
}

/// Claimed files whose compile errors hold other agents' jobs, by claimer.
pub fn breaking_section(s: &mut String, jobs: &[Job], now: f64) {
    let mut lines: BTreeMap<(String, String, u64), Breaking> = BTreeMap::new();
    for j in jobs.iter().filter(|j| j.status == crate::job::Status::Queued) {
        let Some(b) = &j.blocked else { continue };
        for o in &b.on {
            let e = lines.entry((o.owner.clone(), o.file.clone(), o.line)).or_insert_with(|| Breaking {
                message: o.message.clone(),
                held: Vec::new(),
                since: now,
            });
            e.held.push(format!("{} {}", j.ticket, j.agent));
            e.since = e.since.min(b.since);
        }
    }
    if lines.is_empty() {
        return;
    }
    let _ = writeln!(s, "\nbreaking others' jobs (they wait for a change there or `{} ready`):", cmd());
    for ((owner, file, line), Breaking { message, held, since }) in lines {
        let _ =
            writeln!(s, "  {owner:<6} {file}:{line} holds {} for {}: {message}", held.join(", "), human(now - since));
    }
}

fn hold_line(s: &mut String, store: &Store, rules: &Rules, now: f64) {
    let Some(h) = store.hold(rules.hold.max_s, now) else {
        s.push_str("hold: off\n");
        return;
    };
    let lanes = if rules.hold.lanes.is_empty() { "all".into() } else { rules.hold.lanes.join(", ") };
    let _ = writeln!(
        s,
        "HOLD on for {} by {}: {} (stops lanes {lanes}; `{} go` lifts it)",
        human(now - h.since),
        h.by,
        h.reason,
        cmd()
    );
}

fn runner_lines(s: &mut String, rules: &Rules, runner: Option<i32>) {
    match runner {
        Some(pid) => {
            let _ = writeln!(s, "runner: running (pid {pid})");
        }
        None => {
            let _ = writeln!(s, "runner: not running (the next `{} submit` starts it)", cmd());
        }
    }
    for (pid, line) in crate::outside::now_running(&rules.outside, runner) {
        let owners = rules.outside.owner_flags.iter().any(|f| line.split_whitespace().any(|w| w == f));
        let whose = if owners { " (the owner's)" } else { "" };
        let _ = writeln!(s, "outside the queue{whose}: pid {pid}: {line}");
    }
}

fn running_section(s: &mut String, jobs: &[Job], timings: &[Timing], rules: &Rules, now: f64) {
    let active: Vec<&Job> = jobs.iter().filter(|j| j.status.active()).collect();
    if active.is_empty() {
        return;
    }
    s.push_str("\nrunning:\n");
    for j in active {
        let est = estimate::of(j, timings, rules);
        let elapsed = now - crate::limits::began(j, rules).or(j.started).unwrap_or(now);
        let time = match &j.overdue {
            Some(o) => crate::limits::overdue_line(elapsed, o.estimate_s),
            None => format!("{} of ~{}", human(elapsed), human(j.expect_s.unwrap_or(est.secs))),
        };
        let _ = writeln!(s, "  {:<5} {:<6} {} [{}] {time}", j.ticket, j.agent, j.line(), j.status.word());
    }
}

fn queued_section(s: &mut String, store: &Store, jobs: &[Job], timings: &[Timing], rules: &Rules, now: f64) {
    let first = crate::priority::Grants::load(store).first(now);
    let history = crate::resources::profile::History::load(store, rules);
    let mut queued = plan::order(jobs, rules, &first);
    history.sort(&mut queued, rules, &first, now);
    if queued.is_empty() {
        return;
    }
    let waits = ranked_waits(jobs, rules, timings, &first, now, &history);
    s.push_str("\nqueued:\n");
    for j in queued {
        let est = history.predict(j, rules).map_or_else(|| estimate::of(j, timings, rules), |p| p.estimate());
        let start = waits.get(&j.ticket).map_or("?".into(), |w| format!("~{}", human(*w)));
        let star = if first.contains(&j.agent) { " (priority)" } else { "" };
        let _ = writeln!(
            s,
            "  {:<5} {:<6} {}  starts in {start}, takes ~{}{star}",
            j.ticket,
            j.agent,
            j.line(),
            human(est.secs)
        );
        if let Some(w) = &j.waiting {
            let so_far = j.waiting_since.map(|s| format!(" ({} so far)", human(now - s))).unwrap_or_default();
            let _ = writeln!(s, "        {w}{so_far}");
        }
    }
}

fn recent_section(s: &mut String, jobs: &[Job], rules: &Rules, now: f64) {
    let mut done: Vec<&Job> = jobs.iter().filter(|j| j.status.done()).collect();
    if done.is_empty() {
        return;
    }
    done.sort_by(|a, b| b.finished.partial_cmp(&a.finished).unwrap_or(std::cmp::Ordering::Equal));
    s.push_str("\nrecent:\n");
    for j in done.iter().take(rules.runner.board_recent) {
        let took = j.finished.zip(j.started).map_or("-".into(), |(f, st)| human(f - st));
        let png = if j.pngs.is_empty() { String::new() } else { format!(", {} png", j.pngs.len()) };
        let _ = writeln!(
            s,
            "  {:<5} {:<6} {}  {} (exit {}) {took}{png}, {} ago",
            j.ticket,
            j.agent,
            j.line(),
            j.status.word(),
            j.exit.as_deref().unwrap_or("-"),
            human(now - j.finished.unwrap_or(now))
        );
    }
}

fn claims_section(s: &mut String, claims: &Claims, now: f64) {
    if claims.claims.is_empty() && claims.plans.is_empty() {
        s.push_str("claims: none\n");
        return;
    }
    s.push_str("\nclaims:\n");
    for c in &claims.claims {
        let state = if c.ready { "ready" } else { "UNREADY" };
        let _ = writeln!(s, "  {:<6} {:<48} {state}, {} ago", c.agent, c.path, human(now - c.since));
    }
    for (agent, p) in &claims.plans {
        let when =
            if p.at >= now { format!("in ~{}", human(p.at - now)) } else { format!("{} overdue", human(now - p.at)) };
        let _ = writeln!(s, "  {agent:<6} next: {} {when}", p.what);
    }
    for (a, b) in claims.conflicts() {
        let _ = writeln!(s, "  {}", overlap_warning(a, b));
    }
}

/// Seconds until each queued job starts, lane by lane. A binary job is
/// placed in the lane it runs in (its build, if any, is not counted apart).
pub fn all_waits(
    jobs: &[Job],
    rules: &Rules,
    timings: &[Timing],
    first: &BTreeSet<String>,
    now: f64,
) -> BTreeMap<String, f64> {
    ranked_waits(jobs, rules, timings, first, now, &Default::default())
}
pub(crate) fn ranked_waits(
    jobs: &[Job],
    rules: &Rules,
    timings: &[Timing],
    first: &BTreeSet<String>,
    now: f64,
    history: &crate::resources::profile::History,
) -> BTreeMap<String, f64> {
    let lane_of = |j: &Job| -> &str { rules.kinds.get(&j.kind).map_or(rules.build_lane(), |k| k.lane()) };
    let mut out = BTreeMap::new();
    let mut ordered = plan::order(jobs, rules, first);
    history.sort(&mut ordered, rules, first, now);
    for (lane, l) in &rules.lanes {
        let running: Vec<&Job> = jobs.iter().filter(|j| j.status.active() && lane_of(j) == lane).collect();
        let queued: Vec<&Job> = ordered.iter().copied().filter(|j| lane_of(j) == lane).collect();
        out.extend(estimate::ranked_waits(&running, &queued, timings, rules, l.slots, now, history));
    }
    out
}

/// The warning for two agents' claims on overlapping paths.
pub fn overlap_warning(a: &crate::claims::Claim, b: &crate::claims::Claim) -> String {
    format!("WARNING: {} claims {} and {} claims {}: they overlap", a.agent, a.path, b.agent, b.path)
}
