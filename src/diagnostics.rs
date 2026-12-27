//! Queue inspection. All snapshot commands are also usable by socket clients.
use crate::app::Env;
use crate::job::{Job, Status};
use crate::store::now;
use crate::workflow::{self, State};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{IsTerminal, Write};

type Reply = Result<(String, i32), String>;
pub fn usage() -> &'static str {
    "
  --config PATH | --project NAME   select a project before the command
  submit options before KIND       --after t1,t2 --after-success t3 --group NAME --replace-pending KEY
  where | doctor                   show queue location or diagnose its state
  why TICKET                       explain dependencies and scheduling
  group NAME | cancel-group NAME   show progress or cancel outstanding members
  cancel TICKET --cascade          include downstream dependencies
  history [--agent NAME] [--group NAME] [--limit N]
  stats [--today] [--agent NAME]   counts and mean elapsed times by kind
  events [--since ID] [--follow]   ticket transitions after an event cursor
  replay [--until ID]              ticket states at a recorded event cursor
  replay --simulate [--slots N] [--cpu N] [--memory-mib N] [--policy priority|fifo|shortest]
                                   compare historical schedules, N slots per lane
  watch [--once]                   current work, refreshed when it changes
  Add --json for structured diagnostics."
}

fn output(json_mode: bool, value: impl serde::Serialize, text: impl FnOnce() -> String) -> Reply {
    Ok((if json_mode { serde_json::to_string(&value).map_err(|e| e.to_string())? } else { text() }, 0))
}
fn option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    if !args.iter().any(|s| s == name) {
        return Ok(None);
    }
    crate::cli::take_flag(args, name)
        .filter(|v| !v.is_empty() && !v.starts_with("--"))
        .map(Some)
        .ok_or_else(|| format!("{name} needs a value"))
}
fn flag(args: &mut Vec<String>, name: &str) -> bool {
    if let Some(i) = args.iter().position(|v| v == name) {
        args.remove(i);
        true
    } else {
        false
    }
}
fn reject(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(format!("unexpected argument {:?}", args[0]))
    }
}
fn single(args: &[String]) -> Result<&str, String> {
    match args {
        [one] if !one.is_empty() => Ok(one),
        _ => Err("expected one ticket or group name".into()),
    }
}

pub fn command(env: &Env, cmd: &str, mut args: Vec<String>) -> Reply {
    let json_mode = flag(&mut args, "--json");
    match cmd {
        "where" | "doctor" => {
            reject(&args)?;
            doctor(env, json_mode)
        }
        "why" => why(env, single(&args)?, json_mode),
        "cancel-group" => {
            let cascade = flag(&mut args, "--cascade");
            let result = workflow::cancel_many(env.store, Some(single(&args)?), None, cascade)?;
            output(json_mode, json!({"message":result}), || result)
        }
        "group" => {
            let name = single(&args)?;
            let jobs = env.store.jobs_by_group(name);
            if jobs.is_empty() {
                return Err(format!("unknown group {name:?}"));
            }
            let done = jobs.iter().filter(|j| j.status.done()).count();
            output(json_mode, json!({"group":name,"done":done,"total":jobs.len(),"jobs":jobs}), || {
                format!("{name}  {done}/{} finished\n{}", jobs.len(), rows(&jobs))
            })
        }
        "watch" => {
            flag(&mut args, "--once");
            reject(&args)?;
            let jobs = env.store.pending();
            let hold = env.store.hold(env.rules.hold.max_s, now());
            let runner = crate::runner::running(env.store);
            let yielding = crate::resources::manual_yield(env.store);
            output(json_mode, json!({"hold":hold,"runner":runner,"jobs":&*jobs,"yield":yielding}), || {
                format!(
                    "runner {}  hold {}  yield {}  {} unfinished\n{}",
                    runner.map_or("offline".into(), |p| p.to_string()),
                    hold.map_or("off".into(), |h| h.reason),
                    yielding,
                    jobs.len(),
                    rows(&jobs)
                )
            })
        }
        "replay" if flag(&mut args, "--simulate") => simulate(env, args, json_mode),
        "replay" => {
            let until = option(&mut args, "--until")?
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|e| e.to_string())?
                .unwrap_or(u64::MAX);
            reject(&args)?;
            let mut last = BTreeMap::new();
            let mut cursor = 0;
            for (id, v) in env.store.events(0)?.into_iter().take_while(|(id, _)| *id <= until) {
                let ticket = v["ticket"].as_str().ok_or_else(|| format!("missing ticket in event {id}"))?;
                last.insert(crate::job::ticket_number(ticket), (id, v));
                cursor = id;
            }
            let jobs: Vec<_> = last.into_values().collect();
            output(json_mode, json!({"cursor":cursor,"tickets":jobs}), || {
                format!(
                    "{} recorded tickets through cursor {cursor}\n{}",
                    jobs.len(),
                    jobs.iter().map(|(id, v)| event(*id, v)).collect::<Vec<_>>().join("\n")
                )
            })
        }
        "events" => {
            let cursor = option(&mut args, "--since")?
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|e| e.to_string())?
                .unwrap_or(0);
            reject(&args)?;
            let events = env.store.events(cursor)?;
            output(json_mode, &events, || events.iter().map(|(id, v)| event(*id, v)).collect::<Vec<_>>().join("\n"))
        }
        "history" | "stats" => {
            let agent = option(&mut args, "--agent")?;
            let group = option(&mut args, "--group")?;
            let today = flag(&mut args, "--today");
            let limit =
                option(&mut args, "--limit")?.map(|s| s.parse::<usize>()).transpose().map_err(|e| e.to_string())?;
            reject(&args)?;
            let mut jobs = match (&agent, &group) {
                (_, Some(g)) => env.store.jobs_by_group(g),
                (Some(a), _) => env.store.jobs_by_agent(a),
                _ => env.store.jobs(),
            };
            let day = if today { midnight()? } else { 0.0 };
            jobs.retain(|j| j.submitted >= day && agent.as_ref().is_none_or(|a| &j.agent == a));
            jobs.reverse();
            if let Some(n) = limit {
                jobs.truncate(n);
            }
            if cmd == "stats" {
                return stats(&jobs, json_mode);
            }
            output(json_mode, &jobs, || rows(&jobs))
        }
        _ => Err(format!("unknown diagnostic {cmd}")),
    }
}
fn simulate(env: &Env, mut args: Vec<String>, json_mode: bool) -> Reply {
    use crate::simulation::{compare, Policy, Scenario};
    let mut scenario = Scenario::configured(env.rules);
    let positive = |name: &str, s: &str| {
        s.parse::<u64>().ok().filter(|&n| n > 0).ok_or_else(|| format!("{name} needs a positive integer"))
    };
    if let Some(s) = option(&mut args, "--slots")? {
        scenario.slots = Some(positive("--slots", &s)?.try_into().map_err(|_| "--slots too large")?);
    }
    if let Some(s) = option(&mut args, "--cpu")? {
        scenario.cpu = Some(positive("--cpu", &s)?.try_into().map_err(|_| "--cpu too large")?);
    }
    if let Some(s) = option(&mut args, "--memory-mib")? {
        scenario.memory = Some(positive("--memory-mib", &s)?.checked_mul(1 << 20).ok_or("--memory-mib too large")?);
    }
    if let Some(s) = option(&mut args, "--policy")? {
        scenario.policy = match s.as_str() {
            "priority" => Policy::Priority,
            "fifo" => Policy::Fifo,
            "shortest" => Policy::Shortest,
            _ => return Err("--policy expects priority, fifo or shortest".into()),
        };
    }
    reject(&args)?;
    let report = compare(&env.store.jobs(), env.rules, scenario)?;
    output(json_mode, &report, || report.text())
}

fn rows(jobs: &[Job]) -> String {
    let mut out = String::new();
    for j in jobs {
        let _ = writeln!(
            out,
            "{}  {:<10} {}  {}  {}",
            j.ticket,
            j.status.word(),
            j.agent,
            j.line(),
            j.waiting.as_deref().unwrap_or("")
        );
    }
    out.trim_end().into()
}
fn why(env: &Env, t: &str, json_mode: bool) -> Reply {
    if !workflow::valid_ticket(t) {
        return Err("expected tNUMBER".into());
    }
    let j = env.store.job(t).ok_or_else(|| format!("unknown ticket {t}"))?;
    let kind = env.rules.kinds.get(&j.kind);
    let held_build = kind.is_some_and(|k| k.on_binary() && !env.rules.held_lane(k.lane()))
        && j.waiting.as_deref().is_some_and(|w| w.starts_with("held: "))
        && env.rules.held_lane(env.rules.build_lane())
        && crate::plan::held_anyway(&j, env.rules, env.exts).is_none();
    let lane =
        if held_build || j.status == Status::Building || kind.is_some_and(|k| k.mode == crate::config::Mode::Cargo) {
            env.rules.build_lane()
        } else {
            kind.map_or("unknown", |k| k.lane())
        };
    let mut reasons = Vec::new();
    if j.status == Status::Queued {
        match workflow::evaluate(&j, |id| env.store.job(id)) {
            State::Wait(w) | State::Skip(w) => reasons.push(w),
            State::Shared(p) => reasons.push(format!("collecting result from {}", p.ticket)),
            State::Ready => {}
        }
        if let Some(h) = env.store.hold(env.rules.hold.max_s, now())
            && (env.rules.held_lane(lane) || crate::plan::held_anyway(&j, env.rules, env.exts).is_some())
        {
            reasons.push(format!("held by {} ({}) until go or expiry", h.by, h.reason));
        }
        if let Some(w) = &j.waiting {
            reasons.push(format!("last runner check: {w}"));
        }
        if crate::runner::running(env.store).is_none() {
            reasons.push("runner offline, start with run".into());
        }
        if reasons.is_empty() {
            let others: Vec<_> = env
                .store
                .pending()
                .iter()
                .filter(|p| {
                    p.status.active()
                        && (if p.status == Status::Building {
                            env.rules.build_lane()
                        } else {
                            env.rules.kinds.get(&p.kind).map_or("", |k| k.lane())
                        }) == lane
                })
                .map(|p| p.ticket.clone())
                .collect();
            reasons.push(if others.is_empty() {
                "awaiting scheduling".into()
            } else {
                format!("active in lane: {}", others.join(", "))
            });
        }
    } else {
        reasons.extend(j.notes.iter().cloned());
        if let Some(s) = &j.exit {
            reasons.push(format!("exit {s}"));
        }
    }
    let elapsed = j.finished.unwrap_or_else(now) - j.waiting_since.unwrap_or(j.submitted);
    output(json_mode, json!({"job":j,"lane":lane,"reasons":reasons,"elapsed_s":elapsed}), || {
        format!(
            "{t}  {}  {}  lane {lane}  {}\n{}",
            j.line(),
            j.status.word(),
            crate::estimate::human(elapsed),
            reasons.join("\n")
        )
    })
}

fn doctor(env: &Env, json_mode: bool) -> Reply {
    let store = env.store;
    let runner = crate::runner::running(store);
    let pending = store.pending();
    let mut issues = Vec::new();
    if runner.is_none() && !pending.is_empty() {
        issues.push("unfinished tickets without a runner".into());
    }
    if let Some(pid) = runner
        && !crate::exec::alive(pid)
    {
        issues.push(format!("runner pid {pid} is missing or inaccessible"));
    }
    let pid_path = store.path("runner.pid");
    if runner.is_none() && pid_path.exists() {
        issues.push("stale runner PID file".into());
    }
    if runner.is_some()
        && let Ok(start) = pid_path.metadata().and_then(|m| m.modified())
    {
        for path in std::env::current_exe().ok().iter().chain(crate::app::RUNNER_CONFIG.get()) {
            if path.metadata().and_then(|m| m.modified()).is_ok_and(|at| at > start) {
                issues.push(format!("{} changed since runner startup", path.display()));
            }
        }
    }
    for j in pending.iter() {
        if !env.rules.kinds.contains_key(&j.kind) {
            issues.push(format!("{} has unknown kind {}", j.ticket, j.kind));
        }
        if j.cancel && j.status == Status::Queued {
            issues.push(format!("{} cancelled but still queued", j.ticket));
        }
        for t in j.workflow.parents().chain(&j.workflow.shared) {
            if !workflow::valid_ticket(t) || store.job(t).is_none_or(|p| p.number() >= j.number()) {
                issues.push(format!("{} invalid dependency {t}", j.ticket));
            }
        }
    }
    if store.root.metadata().is_err() || store.root.metadata().is_ok_and(|m| m.permissions().readonly()) {
        issues.push("state directory missing or read-only".into());
    }
    let control = crate::socket::status(&store.root);
    if runner.is_some() && !control.contains("socket present") {
        issues.push("runner has no reachable control endpoint, check its build and account".into());
    }
    let state_lock = store.path("state.lock");
    if state_lock.exists()
        && let Err(e) = std::fs::OpenOptions::new().write(true).open(&state_lock)
    {
        issues.push(format!("cannot open {} for updates: {e}", state_lock.display()));
    }
    let backend = if store.is_redb() { "redb" } else { "json" };
    let healthy = issues.is_empty();
    let (text, _) = output(
        json_mode,
        json!({"state":store.root,"backend":backend,"runner":runner,"issues":issues,"control":control}),
        || {
            format!(
                "{}  {backend}  {} unfinished\n{control}\n{}",
                store.root.display(),
                pending.len(),
                if healthy { "no issues detected".into() } else { issues.join("\n") }
            )
        },
    )?;
    Ok((text, i32::from(!healthy)))
}

fn midnight() -> Result<f64, String> {
    let time = now() as libc::time_t;
    let mut tm = std::mem::MaybeUninit::uninit();
    // SAFETY: localtime_r initializes tm on success, and mktime receives
    // this same valid structure with the time fields reset to midnight.
    unsafe {
        if libc::localtime_r(&time, tm.as_mut_ptr()).is_null() {
            return Err("local time unavailable".into());
        }
        let mut tm = tm.assume_init();
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        Ok(libc::mktime(&mut tm) as f64)
    }
}
fn stats(jobs: &[Job], json_mode: bool) -> Reply {
    let mut kinds = BTreeMap::new();
    for j in jobs {
        let (counts, secs, n) = kinds.entry(j.kind.as_str()).or_insert((BTreeMap::new(), 0.0, 0usize));
        *counts.entry(j.status.word()).or_insert(0usize) += 1;
        if let (Some(a), Some(b)) = (j.started, j.finished) {
            *secs += b - a;
            *n += 1;
        }
    }
    let data: BTreeMap<_, _> = kinds
        .into_iter()
        .map(|(k, (counts, secs, n))| (k, json!({"counts":counts,"mean_s":(n>0).then(||secs/n as f64)})))
        .collect();
    output(json_mode, json!({"total":jobs.len(),"kinds":data}), || {
        let mut out = format!("{} tickets", jobs.len());
        for (k, v) in data {
            let _ = write!(
                out,
                "\n{k}  {}  mean {}",
                v["counts"],
                v["mean_s"].as_f64().map_or("-".into(), crate::estimate::human)
            );
        }
        out
    })
}
fn event(id: u64, v: &Value) -> String {
    let field = |k: &str| v[k].as_str().unwrap_or("");
    format!(
        "{id}  {}  {}  {}  {}  {}",
        field("ticket"),
        field("agent"),
        field("kind"),
        field("status"),
        field("waiting")
    )
}

pub fn follow(cmd: &str, args: &[String], mut fetch: impl FnMut(&str, Vec<String>) -> Reply) -> Reply {
    let mut options = args.to_vec();
    flag(&mut options, "--follow");
    let json_mode = flag(&mut options, "--json");
    let mut cursor =
        option(&mut options, "--since")?.map(|s| s.parse::<u64>()).transpose().map_err(|e| e.to_string())?.unwrap_or(0);
    reject(&options)?;
    let mut last = String::new();
    let terminal = std::io::stdout().is_terminal() && !json_mode;
    loop {
        let mut request = Vec::new();
        if cmd == "events" {
            request.extend(["--since".into(), cursor.to_string(), "--json".into()]);
        } else if json_mode {
            request.push("--json".into());
        }
        let (text, code) = fetch(cmd, request)?;
        if code != 0 {
            return Ok((text, code));
        }
        let mut stdout = std::io::stdout().lock();
        if cmd == "events" {
            let events: Vec<(u64, Value)> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            for (id, v) in events {
                let line = if json_mode { json!([id, v]).to_string() } else { event(id, &v) };
                if writeln!(stdout, "{line}").is_err() {
                    return Ok((String::new(), 0));
                }
                cursor = id;
            }
        } else if text != last {
            if writeln!(stdout, "{}{text}", if terminal { "\x1b[2J\x1b[H" } else { "" }).is_err() {
                return Ok((String::new(), 0));
            }
            last = text;
        }
        drop(stdout);
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}
