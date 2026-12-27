//! Claims left behind, released by the runner. A claim is stale when its
//! agent's `--in` has passed (with none, `claims.no_plan_s` after it was
//! made), none of its paths has been touched for `claims.untouched_s` (the
//! claim's own making counts as a touch), and its agent has no job queued or
//! running. Releasing it ends an UNREADY too. Each release is kept in
//! `released.jsonl`, shown on the board and told to the agent at its next
//! `submit`, `claim` or `notices`. A plan with no claims left goes the
//! same way once it is `untouched_s` overdue.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::claims::Claims;
use crate::config::ClaimRules;
use crate::estimate::human;
use crate::job::{Job, Status};
use crate::store::{mtime, Store};

/// One claim as the sweep sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub agent: String,
    pub path: String,
    pub ready: bool,
    pub since: f64,
    pub deadline: f64,
    /// The latest touch found: the claim's making or a file's change.
    pub touched: f64,
    /// A job of its agent is queued or running.
    pub busy: bool,
}

impl Verdict {
    /// Released at the next sweep: no job of its agent queued or running,
    /// past its deadline, and untouched for `untouched_s`.
    pub fn stale(&self, rules: &ClaimRules, now: f64) -> bool {
        !self.busy && now > self.deadline && now - self.touched >= rules.untouched_s as f64
    }

    /// When it goes if nothing changes.
    pub fn due(&self, rules: &ClaimRules) -> f64 {
        self.deadline.max(self.touched + rules.untouched_s as f64)
    }
}

/// One release, a line of `released.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Released {
    pub agent: String,
    /// The path, or `next: WHAT` for a plan with no claims.
    pub path: String,
    pub at: f64,
    pub untouched_s: f64,
    pub past_deadline_s: f64,
    pub was_unready: bool,
}

impl Released {
    /// The release as the runner's log, the board and its agent are told it.
    pub fn line(&self) -> String {
        let unready = if self.was_unready { " (was UNREADY)" } else { "" };
        format!(
            "released {}'s claim on {}{unready}: untouched {}, {} past its deadline",
            self.agent,
            self.path,
            human(self.untouched_s),
            human(self.past_deadline_s)
        )
    }
}

/// The latest change under `path` (a file, or a folder walked without
/// following links), stopping at the first newer than `after`.
pub fn last_touch(root: &Path, path: &str, after: f64) -> Option<f64> {
    fn walk(p: &Path, after: f64, best: &mut Option<f64>) -> bool {
        let Ok(meta) = fs::symlink_metadata(p) else {
            return false;
        };
        let t = mtime(&meta);
        *best = Some(best.map_or(t, |b: f64| b.max(t)));
        if t > after {
            return true;
        }
        if !meta.is_dir() {
            return false;
        }
        let Ok(entries) = fs::read_dir(p) else {
            return false;
        };
        entries.flatten().any(|e| walk(&e.path(), after, best))
    }
    let mut best = None;
    walk(&root.join(path), after, &mut best);
    best
}

fn busy(jobs: &[Job], agent: &str) -> bool {
    jobs.iter().any(|j| j.agent == agent && ((j.status == Status::Queued && !j.cancel) || j.status.active()))
}

/// Every claim's verdict; `touch` finds a path's latest change (stopping
/// past the time given).
pub fn assess(
    claims: &Claims,
    jobs: &[Job],
    rules: &ClaimRules,
    now: f64,
    touch: &dyn Fn(&str, f64) -> Option<f64>,
) -> Vec<Verdict> {
    let after = now - rules.untouched_s as f64;
    claims
        .claims
        .iter()
        .map(|c| Verdict {
            agent: c.agent.clone(),
            path: c.path.clone(),
            ready: c.ready,
            since: c.since,
            deadline: claims.plans.get(&c.agent).map_or(c.since + rules.no_plan_s as f64, |p| p.at),
            touched: touch(&c.path, after).unwrap_or(0.0).max(c.since),
            busy: busy(jobs, &c.agent),
        })
        .collect()
}

/// Releases the stale claims and plans; what it released. The files are
/// looked at outside the state lock; under it, each release is checked
/// again against the claims and jobs as they are then. The lock or the
/// claims failing is an error, and nothing is released.
pub fn sweep(store: &Store, root: &Path, rules: &ClaimRules, now: f64) -> Result<Vec<Released>, String> {
    let claims = Claims::load(store);
    if claims.claims.is_empty() && claims.plans.is_empty() {
        return Ok(Vec::new());
    }
    let touch = |p: &str, after: f64| last_touch(root, p, after);
    let stale: Vec<Verdict> =
        assess(&claims, &store.pending(), rules, now, &touch).into_iter().filter(|v| v.stale(rules, now)).collect();
    let _g = store.lock()?;
    let mut claims = Claims::load_to_change(store)?;
    let jobs = store.pending();
    let mut out = Vec::new();
    for v in stale.iter().filter(|v| !busy(&jobs, &v.agent)) {
        let before = claims.claims.len();
        claims.claims.retain(|c| !(c.agent == v.agent && c.path == v.path && c.since == v.since));
        if claims.claims.len() < before {
            let (untouched_s, past_deadline_s) = (now - v.touched, now - v.deadline);
            out.push(Released {
                agent: v.agent.clone(),
                path: v.path.clone(),
                at: now,
                untouched_s,
                past_deadline_s,
                was_unready: !v.ready,
            });
        }
    }
    let idle_plans: Vec<String> = claims
        .plans
        .iter()
        .filter(|(a, p)| {
            !claims.claims.iter().any(|c| &c.agent == *a) && !busy(&jobs, a) && now - p.at >= rules.untouched_s as f64
        })
        .map(|(a, _)| a.clone())
        .collect();
    for a in idle_plans {
        let p = claims.plans.remove(&a).expect("the idle plans were listed from these claims");
        out.push(Released {
            agent: a,
            path: format!("next: {}", p.what),
            at: now,
            untouched_s: now - p.at,
            past_deadline_s: now - p.at,
            was_unready: false,
        });
    }
    if out.is_empty() {
        return Ok(out);
    }
    claims.save(store)?;
    record(store, &out);
    Ok(out)
}

/// The releases kept for `claims --stale` and told to their agents; a
/// failure is warned once with the path.
fn record(store: &Store, released: &[Released]) {
    // A struct of strings, numbers and a bool always serializes.
    let lines: String =
        released.iter().map(|r| serde_json::to_string(r).expect("a release serializes") + "\n").collect();
    crate::store::append(&store.path("released.jsonl"), &lines);
    for r in released {
        let line = format!("{} (`{} claim` again if you still work there)", r.line(), crate::names::cmd());
        crate::notices::tell(store, &r.agent, crate::notices::Channel::Released, &line);
    }
}

/// The releases since `after`, oldest first.
pub fn released_since(store: &Store, after: f64) -> Vec<Released> {
    fs::read_to_string(store.path("released.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Released>(l).ok())
        .filter(|r| r.at >= after)
        .collect()
}

/// The agent's releases not yet told, as lines to append; cleared as read.
pub fn notices_for(store: &Store, agent: &str) -> String {
    crate::notices::take_lines(store, agent, crate::notices::Channel::Released)
}

/// The path of [`crate::notices::lines`] before it moved, kept for existing users.
pub use crate::notices::lines as notice_lines;

/// The board's lines: the last day's releases.
pub fn board_section(s: &mut String, store: &Store, now: f64) {
    let recent = released_since(store, now - 86400.0);
    if recent.is_empty() {
        return;
    }
    s.push_str("\nreleased claims (stale, last day):\n");
    for r in recent.iter().rev().take(8) {
        let _ = writeln!(s, "  {}, {} ago", r.line(), human(now - r.at));
    }
}

/// `claims --stale`: each claim, when it would go and what keeps it.
pub fn report(store: &Store, root: &Path, rules: &ClaimRules, now: f64) -> String {
    let claims = Claims::load(store);
    let touch = |p: &str, after: f64| last_touch(root, p, after);
    let mut verdicts = assess(&claims, &store.pending(), rules, now, &touch);
    verdicts.sort_by(|a, b| a.due(rules).total_cmp(&b.due(rules)));
    let mut s = String::new();
    for v in &verdicts {
        let state = if v.ready { "ready" } else { "UNREADY" };
        let why = if v.stale(rules, now) {
            "stale: released at the runner's next look".to_string()
        } else if v.busy {
            "kept: a job of its agent is queued or running".to_string()
        } else {
            format!("goes in ~{} if untouched", human(v.due(rules) - now))
        };
        let _ = writeln!(s, "{:<6} {:<48} {state}, touched {} ago: {why}", v.agent, v.path, human(now - v.touched));
    }
    for (a, p) in claims.plans.iter().filter(|(a, _)| !claims.claims.iter().any(|c| &c.agent == *a)) {
        let due = p.at + rules.untouched_s as f64;
        let when = if due <= now {
            "stale: dropped at the runner's next look".to_string()
        } else {
            format!("dropped in ~{}", human(due - now))
        };
        let _ = writeln!(s, "{a:<6} next: {} (no claims): {when}", p.what);
    }
    if s.is_empty() {
        s.push_str("no claims\n");
    }
    let _ =
        write!(s, "(stale: past its --in, untouched {}, no job queued or running)", human(rules.untouched_s as f64));
    s
}
