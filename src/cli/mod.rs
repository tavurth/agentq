//! The commands agents type: submit, wait, result, log, cancel, hold, go.
//! Claims and readiness are in `cli_claims`.

pub mod claims;
pub(crate) mod multi;

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::time::Duration;

use crate::config::{Mode, Rules};
use crate::estimate::{self, human};
use crate::extension::Extension;
use crate::job::{Job, Status};
use crate::names::{cmd, env, env_var};
use crate::needs::Needs;
use crate::owner::{Ask, Gate};
use crate::store::{describe, now, warn_once, Hold, Store};

/// A flag's value taken out of `args` (`--agent NAME`).
pub fn take_flag(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = args.iter().position(|a| a == flag)?;
    if i + 1 >= args.len() {
        args.remove(i);
        return None;
    }
    let v = args.remove(i + 1);
    args.remove(i);
    Some(v)
}

/// `--agent NAME`, else the environment's `{PREFIX}_AGENT`.
pub fn agent(args: &mut Vec<String>) -> Result<String, String> {
    asker(args)?.ok_or_else(|| format!("say who you are: --agent NAME (or {})", env_var("AGENT")))
}

/// The agent a command comes from, if it says (`--agent`, or the
/// environment), its name checked by `agent_name`: a name is also a file
/// name (notices/), so one that could point outside the state folder is
/// refused here, for every command.
pub fn asker(args: &mut Vec<String>) -> Result<Option<String>, String> {
    match take_flag(args, "--agent").or_else(|| env("AGENT")).filter(|a| !a.trim().is_empty()) {
        Some(a) => Ok(Some(crate::owner::prompt::agent_name(&a)?)),
        None => Ok(None),
    }
}

/// `flag VALUE` when there is a value, for a command line replayed later.
pub fn flag_words(flag: &str, value: Option<&String>) -> Vec<String> {
    value.map(|v| vec![flag.to_string(), v.clone()]).unwrap_or_default()
}

/// Checks a request against its kind's rules; the job to queue.
pub fn request(
    rules: &Rules,
    agent: &str,
    kind_name: &str,
    args: Vec<String>,
    needs: Option<String>,
    ticket: &str,
    t: f64,
) -> Result<Job, String> {
    let kind = rules.kind(kind_name)?;
    for f in &kind.require_flags {
        if !args.contains(f) {
            return Err(format!("{kind_name} wants {f} (the config's kinds.{kind_name}.require_flags)"));
        }
    }
    for f in &kind.forbid_flags {
        if args.contains(f) {
            return Err(format!("{kind_name} may not take {f} (the config's kinds.{kind_name}.forbid_flags)"));
        }
    }
    if kind.mode == Mode::Script && args.is_empty() && kind.command.iter().all(|w| w == "{args}") {
        return Err(format!("{kind_name} runs its arguments: give a command line"));
    }
    let needs = match (kind.on_binary(), needs) {
        (true, Some(n)) => Some(Needs::parse(&n)?.to_string()),
        (true, None) => Some(kind.default_needs.clone()),
        (_, Some(_)) => return Err(format!("--needs is for jobs on a built binary; {kind_name} is not one")),
        (_, None) => None,
    };
    Ok(Job::new(ticket, agent, kind_name, args, needs, t))
}

/// `submit --agent NAME [--needs N] [--expect D] KIND [ARGS]`: the job
/// queued under the lock; its ticket first, then its ETA and the agent's news.
pub fn submit(
    store: &Store,
    rules: &Rules,
    exts: &[Box<dyn Extension>],
    mut args: Vec<String>,
) -> Result<String, String> {
    // Forward options belonging to a script verbatim, even if they
    // have the same names as agentq flags.
    let mut end = 0;
    while let Some(flag) = args.get(end).filter(|s| s.starts_with("--")) {
        if args.get(end + 1).is_none_or(|v| v.starts_with("--") || v.is_empty()) {
            return Err(format!("{flag} needs a value"));
        }
        end += 2;
    }
    let mut options = args.drain(..end).collect();
    let agent = agent(&mut options)?;
    let needs = take_flag(&mut options, "--needs");
    let expect = take_flag(&mut options, "--expect").map(|e| estimate::parse_duration(&e)).transpose()?;
    let workflow = crate::workflow::Workflow::parse(&mut options)?;
    if args.is_empty() {
        return Err(format!(
            "{} submit --agent NAME KIND [ARGS]; kinds: {}",
            cmd(),
            rules.kinds.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    let kind = args.remove(0);
    let k = rules.kind(&kind)?;
    if let Some(ext) = crate::extension::of(exts, k) {
        ext.check(k, &args)?;
    }
    let job = {
        let g = store.lock()?;
        let ticket = store.next_ticket(&g)?;
        let mut job = request(rules, &agent, &kind, args, needs, &ticket, now())?;
        job.expect_s = expect;
        job.workflow = workflow;
        crate::workflow::enqueue(store, &mut job, k.deduplicate)?;
        job
    };
    let timings = store.timings();
    let history = crate::resources::profile::History::load(store, rules);
    let est = history.predict(&job, rules).map_or_else(|| estimate::of(&job, &timings, rules), |p| p.estimate());
    let first = crate::priority::Grants::load(store).first(now());
    let wait = crate::board::ranked_waits(&store.pending(), rules, &timings, &first, now(), &history)
        .get(&job.ticket)
        .copied()
        .unwrap_or(0.0);
    let mut out = format!("{}\nqueued: {} (agent {})", job.ticket, job.line(), job.agent);
    if let Some(t) = &job.workflow.shared {
        out.push_str(&format!("\nsharing {t}"));
    }
    if let Some(n) = &job.needs {
        out.push_str(&format!(", needs {n}"));
    }
    out.push_str(&format!("\neta: starts in ~{}, takes ~{} ({})", human(wait), human(est.secs), est.from));
    if let Some(e) = job.expect_s {
        let ceiling = k.timeout_s();
        let cap = if ceiling > 0 { format!("; the kind's limit of {ceiling} s still holds") } else { String::new() };
        out.push_str(&format!("\nexpect: {} as you said: its limits follow it{cap}", human(e)));
    }
    if let Some(h) = store.hold(rules.hold.max_s, now()) {
        out.push_str(&format!("\nHOLD on ({}: {}): it waits until `{} go`", h.by, h.reason, cmd()));
    }
    if first.contains(&job.agent) {
        out.push_str("\npriority: yours, from the owner: it starts before other agents' queued jobs");
    }
    out.push_str(&crate::claims::stale::notices_for(store, &job.agent));
    out.push_str(&crate::owner::notices_for(store, &job.agent));
    out.push_str(&crate::limits::notices_for(store, &job.agent));
    if let Some(h) = &k.hint {
        out.push_str(&format!("\nhint: {h}"));
    }
    Ok(out)
}

/// What is known of a ticket, every line of it.
pub fn result_text(job: &Job, now: f64) -> String {
    let mut s = format!("{} {} {}\nstatus: {}", job.ticket, job.agent, job.line(), job.status.word());
    if let Some(group) = &job.workflow.group {
        s.push_str(&format!("\ngroup: {group}"));
    }
    if !job.workflow.after.is_empty() {
        s.push_str(&format!("\nafter: {}", job.workflow.after.join(", ")));
    }
    if !job.workflow.after_success.is_empty() {
        s.push_str(&format!("\nafter success: {}", job.workflow.after_success.join(", ")));
    }
    if let Some(shared) = &job.workflow.shared {
        s.push_str(&format!("\nshared with {shared}"));
    }
    if let Some(e) = &job.exit {
        s.push_str(&format!("  exit: {e}"));
    }
    if let (Some(st), fin) = (job.started, job.finished) {
        s.push_str(&format!("\ntook: {} (waited {})", human(fin.unwrap_or(now) - st), human(st - job.submitted)));
    }
    if let Some(n) = &job.needs {
        s.push_str(&format!("\nneeds: {n}"));
    }
    if let Some(e) = job.expect_s {
        s.push_str(&format!("\nexpect: {} (declared)", human(e)));
    }
    if let Some(o) = &job.overdue {
        let at = human(o.since - job.started.unwrap_or(o.since));
        s.push_str(&format!("\noverdue: past its limit's warning at {at} of ~{} ({})", human(o.estimate_s), o.from));
    }
    if let Some(f) = &job.fingerprint {
        s.push_str(&format!(
            "\nbinary: fingerprint {f}{}",
            if job.rebuilt { ", built for it" } else { ", no rebuild" }
        ));
    }
    if let Some(l) = &job.log {
        s.push_str(&format!("\nlog: {l}"));
    }
    for p in &job.pngs {
        let ext = std::path::Path::new(p).extension().map_or("file".into(), |e| e.to_string_lossy().to_string());
        s.push_str(&format!("\n{ext}: {p}"));
    }
    if let Some(w) = &job.waiting {
        let so_far = job.waiting_since.map(|s| format!(" ({} so far)", human(now - s))).unwrap_or_default();
        s.push_str(&format!("\nwaiting: {w}{so_far}"));
    }
    if !job.notes.is_empty() {
        s.push_str("\nnotes:");
        for n in &job.notes {
            s.push_str(&format!("\n  {n}"));
        }
    }
    s
}

/// The exit `agentq wait` and `agentq result` give: the job's own code where it had
/// one, 1 for any other failure, 2 cancelled, 0 passed.
pub fn exit_of(job: &Job) -> i32 {
    match job.status {
        Status::Passed => 0,
        Status::Cancelled => 2,
        Status::Failed => job.code.filter(|c| *c != 0).unwrap_or(1),
        _ => 3,
    }
}

/// `wait TICKET [--timeout S]`: the result once done, with the job's exit
/// ([`exit_of`]); 124 and the result so far when the timeout passes first.
pub fn wait(store: &Store, ticket: &str, timeout: Option<f64>) -> Result<(String, i32), String> {
    wait_with_progress(store, ticket, timeout, None)
}

/// A stable summary, with no elapsed time or command arguments. Read the
/// pending index only, never the full board, history or system process list.
pub(crate) fn progress(store: &Store, job: &Job, rules: &Rules) -> String {
    let mut line = format!("{} {}", job.ticket, job.status.word());
    if job.cancel {
        line.push_str(" (cancelling)");
    }
    let hold = store.hold(rules.hold.max_s, now());
    if let Some(hold) = &hold {
        line.push_str(&format!(" | hold: {}", hold.reason));
    }
    if job.status == Status::Queued {
        if let Some(why) = &job.waiting
            && !hold.as_ref().is_some_and(|h| why.strip_prefix("held: ") == Some(h.reason.as_str()))
        {
            line.push_str(&format!(" | {why}"));
        }
        let pending = store.pending();
        let active: Vec<_> = pending.iter().filter(|j| j.status.active()).map(|j| j.ticket.as_str()).collect();
        if !active.is_empty() {
            line.push_str(&format!(" | active: {}", active.join(", ")));
        }
    }
    line.replace(['\n', '\r'], " ")
}

pub(crate) fn wait_with_progress(
    store: &Store,
    ticket: &str,
    timeout: Option<f64>,
    rules: Option<&Rules>,
) -> Result<(String, i32), String> {
    let mut previous = String::new();
    let start = now();
    loop {
        let job = store.job(ticket).ok_or_else(|| format!("no ticket {ticket}"))?;
        if job.status.done() {
            let mut text = result_text(&job, now());
            // The waiter's own news: its files breaking others' jobs, its overdue jobs.
            text.push_str(&crate::limits::notices_for(store, &job.agent));
            return Ok((text, exit_of(&job)));
        }
        if let Some(rules) = rules {
            let line = progress(store, &job, rules);
            if previous != line {
                eprintln!("{line}");
                previous = line;
            }
        }
        if timeout.is_some_and(|t| now() - start > t) {
            return Ok((
                format!(
                    "{}\n(still {} after the wait: {} wait {ticket} again)",
                    result_text(&job, now()),
                    job.status.word(),
                    cmd()
                ),
                124,
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// `cancel TICKET`: a queued job is cancelled; a running one is asked to
/// stop (its `cancel` file), and its result says when it has.
pub fn cancel(store: &Store, ticket: &str) -> Result<String, String> {
    let t = now();
    let job = store
        .update(ticket, |j| match j.status {
            Status::Queued => j.finish(&crate::exec::Exit::Cancelled, t),
            s if s.active() => j.cancel = true,
            _ => {}
        })?
        .ok_or_else(|| format!("no ticket {ticket}"))?;
    if job.status.active() {
        let path = store.results(ticket).join("cancel");
        std::fs::write(&path, "")
            .map_err(|e| describe(&format!("ask the runner to stop {ticket}: write"), &path, &e))?;
        return Ok(format!("{ticket}: asked to stop ({}); its result says when it has", job.status.word()));
    }
    Ok(format!("{ticket}: {}", job.status.word()))
}

/// `hold [--reason WHY]`: nothing new starts in the held lanes; gated
/// when the config says (`owner.gated` holds `hold`).
pub fn hold(
    store: &Store,
    rules: &Rules,
    exts: &[Box<dyn Extension>],
    gate: &Gate,
    args: Vec<String>,
) -> Result<String, String> {
    set_hold(store, rules, exts, gate, args, false)
}

pub fn pause(
    store: &Store,
    rules: &Rules,
    exts: &[Box<dyn Extension>],
    gate: &Gate,
    args: Vec<String>,
) -> Result<String, String> {
    set_hold(store, rules, exts, gate, args, true)
}

fn set_hold(
    store: &Store,
    rules: &Rules,
    exts: &[Box<dyn Extension>],
    gate: &Gate,
    mut args: Vec<String>,
    pause: bool,
) -> Result<String, String> {
    let asker = asker(&mut args)?;
    let reason = take_flag(&mut args, "--reason").unwrap_or_else(|| match args.is_empty() {
        true => "held".into(),
        false => args.join(" "),
    });
    let command = if pause { "pause" } else { "hold" };
    let mut replay = vec![command.to_string(), "--reason".into(), reason.clone()];
    replay.extend(flag_words("--agent", asker.as_ref()));
    let ask = Ask {
        action: "hold".into(),
        agent: asker.clone(),
        facts: format!("{command} the queue: {reason}"),
        words: None,
        replay,
    };
    gate.allow(&ask)?;
    let owner = asker.is_none() && !pause;
    let by = asker.unwrap_or_else(|| "owner".into());
    let _g = store.lock()?;
    store.set_hold(Some(&Hold { reason: reason.clone(), by: by.clone(), since: now() }))?;
    // Runner::take uses the same lock. Every affected ticket is either
    // still queued or already visible here, including merged builds.
    let mut stopping = Vec::new();
    let mut errors = Vec::new();
    if owner {
        for mut job in store.unfinished().into_iter().filter(|j| j.status.active()) {
            let lane = match job.status {
                Status::Building => rules.build_lane(),
                _ => rules.kinds.get(&job.kind).map_or("", |k| k.lane()),
            };
            if !rules.held_lane(lane) && crate::plan::held_anyway(&job, rules, exts).is_none() {
                continue;
            }
            if !job.cancel {
                job.cancel = true;
                job.notes.push(format!("cancelled by owner hold: {reason}"));
                if let Err(e) = store.write_job(&job) {
                    errors.push(e);
                }
            }
            let path = store.results(&job.ticket).join("cancel");
            match std::fs::write(&path, "hold") {
                Ok(()) => stopping.push(job.ticket),
                Err(e) => errors.push(describe("ask the runner to stop: write", &path, &e)),
            }
        }
    }
    let label = if pause { "PAUSE" } else { "HOLD" };
    let mut text = format!("{label} on by {by}: {reason}. Held work stays queued. `{} go` lifts it.", cmd());
    if !stopping.is_empty() {
        text.push_str(&format!(" Asked to stop: {}.", stopping.join(", ")));
    }
    if !errors.is_empty() {
        return Err(format!("{text}\n{}", errors.join("\n")));
    }
    Ok(text)
}

/// `go`: lifts the hold; gated when the config says (`go`).
pub fn go(store: &Store, gate: &Gate, mut args: Vec<String>) -> Result<String, String> {
    let asker = asker(&mut args)?;
    let mut replay = vec!["go".to_string()];
    replay.extend(flag_words("--agent", asker.as_ref()));
    gate.allow(&Ask { action: "go".into(), agent: asker, facts: "lift the hold".into(), words: None, replay })?;
    let _g = store.lock()?;
    let was = store.hold(0, now());
    let yielding = crate::resources::manual_yield(store);
    if yielding && gate.gated("yield") && !gate.gated("go") {
        return Err("manual yield requires approval, use yield off first".into());
    }
    if yielding {
        crate::resources::set_yield(store, false)?;
    }
    store.set_hold(None)?;
    Ok(match was {
        Some(h) => format!("hold lifted (was {}: {}, for {})", h.by, h.reason, human(now() - h.since)),
        None if yielding => "manual yield lifted".into(),
        None => "no hold was on".into(),
    })
}

/// Starts a runner, detached in its own process group, when none holds the
/// lock. One that cannot be started is warned of: its jobs wait until one runs.
pub fn ensure_runner(store: &Store, root: &Path) -> Option<String> {
    if crate::runner::running(store).is_some() || std::env::var_os(env_var("NO_AUTOSTART")).is_some() {
        return None;
    }
    let started = start_runner(store, root);
    started.map_err(|e| warn_once(&format!("{e}; queued jobs wait until a runner runs (`{} run`)", cmd()))).ok()
}

fn start_runner(store: &Store, root: &Path) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("could not start a runner: its own path: {e}"))?;
    let log_path = store.path("runner.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| describe("start a runner: open its log", &log_path, &e))?;
    let log2 = log.try_clone().map_err(|e| describe("start a runner: share its log", &log_path, &e))?;
    let mut command = std::process::Command::new(&exe);
    command.env_remove("AGENTQ_PROJECT").env_remove(env_var("AGENT"));
    if let Some(config) = crate::app::RUNNER_CONFIG.get() {
        command.env("AGENTQ_CONFIG", config);
    }
    let child = command
        .arg("run")
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(log2)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start a runner: {}: {e}", exe.display()))?;
    Ok(format!("runner started (pid {})", child.id()))
}
