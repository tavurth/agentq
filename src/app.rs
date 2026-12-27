//! The command line: the config found and read, then one command run. The
//! `agentq` binary finds its config itself; a project with its own
//! extensions builds a small binary that calls `main_with`.

use std::path::{Path, PathBuf};

use crate::cli::claims as cli_claims;
use crate::config::Rules;
use crate::exec::RealExec;
use crate::extension::{Cx, Extension};
use crate::graph::Graph;
use crate::names::{cmd, env, env_var};
use crate::owner::requests::{Request, Requests};
use crate::owner::Gate;
use crate::runner::{Runner, Served};
use crate::store::{now, Store};
use crate::{board, cli};

pub struct Setup {
    /// The project's root: paths in claims and the config are from here.
    pub root: PathBuf,
    /// The config file; empty for none found, when the built-in defaults
    /// ([`Rules::defaults`]) are used.
    pub config: PathBuf,
    pub extensions: Vec<Box<dyn Extension>>,
}

/// The config's file name, looked for in the folder and its parents.
pub const CONFIG: &str = "agentq.toml";

impl Setup {
    /// `--config PATH`, else `AGENTQ_CONFIG`, else `agentq.toml` here or in a
    /// parent folder; the root is the config's folder. With none found, the
    /// built-in defaults, rooted at the enclosing git repository or here.
    pub fn discover(args: &mut Vec<String>) -> Result<Setup, String> {
        let given = cli::take_flag(args, "--config").or_else(|| std::env::var("AGENTQ_CONFIG").ok()).map(PathBuf::from);
        let here = std::env::current_dir().map_err(|e| format!("could not read the current folder: {e}"))?;
        let Some(config) = given.or_else(|| here.ancestors().map(|d| d.join(CONFIG)).find(|p| p.is_file())) else {
            let root = here.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&here).to_path_buf();
            return Ok(Setup { root, config: PathBuf::new(), extensions: Vec::new() });
        };
        let config = std::fs::canonicalize(&config)
            .map_err(|e| format!("could not find the config {} (--config or AGENTQ_CONFIG): {e}", config.display()))?;
        let root = config.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(Setup { root, config, extensions: Vec::new() })
    }
}

fn usage(exts: &[Box<dyn Extension>]) -> String {
    let c = cmd();
    let mut s = format!(
        "{c}: the agents' job queue
  {c} submit --agent NAME [--needs built|any|crates=A,B|fingerprint=H] [--expect 20m] KIND [ARGS]
                                 queue a job; prints its ticket first, then its ETA;
                                 --expect: how long it takes, when you know it is long
  {c} wait TICKET [--timeout S]  wait for it; its result; exits with its code
  {c} result TICKET [--json]     its result now (status, exit, log, files, notes)
  {c} log TICKET                 its whole log
  {c} cancel TICKET              drop it, or stop it if running
  {c} board [--json]             hold, runner, claims, requests, running, queued with ETAs, recent
  {c} kinds                      the job kinds in the config
  {c} notices --agent NAME [--all] your news not yet seen; --all: the whole archive kept
  {c} priority AGENT [--for 30m] the owner: AGENT's jobs start first (ends by itself)
  {c} priority --agent ME --for 30m --why WHY   an agent asks the owner for its own priority
  {c} priority off [AGENT]       the owner ends it; an agent may end its own (--agent NAME)
  {c} priority                   who has it, until when
  {c} requests                   requests put to the owner, the last day
  {c} approve ID / {c} refuse ID [--why W]   the owner, at their terminal: decide a request
  {c} hold [--reason WHY]        owner stops active work and pauses starts in held lanes; `{c} go` lifts it
  {c} go
  {c} switch [NAME [on|off]]     the owner's switches, which jobs read; setting one may need the owner
  {c} claim --agent NAME PATHS... [--next WHAT --in 15m]   unready until `{c} ready`
  {c} ready --agent NAME [PATHS] your files there are whole: builds may read them
  {c} unready --agent NAME [PATHS]
  {c} release --agent NAME [PATHS]   drop claims (all, and your plan, with no paths)
  {c} claims [--stale] [--json]  who claims what; --stale: when each would be released
  {c} fingerprint KIND|BINARY    a binary's sources now and its last build (cargo)
  {c} run                        the runner (started by submit when none runs)
  {c} prune                      drop logs past the config's age (collected files stay)"
    );
    for line in exts.iter().flat_map(|e| e.usage()) {
        s.push_str(&format!("\n  {line}"));
    }
    s
}

pub(crate) static RUNNER_CONFIG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Reads the config, runs the command in the process's arguments, exits.
pub fn main_with(setup: Setup) -> ! {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let _ = cli::take_flag(&mut args, "--config");
    let defaults = setup.config.as_os_str().is_empty();
    // The runner `submit` starts reads the same config.
    if !defaults {
        // `main_with` never returns, so it is entered once a process.
        RUNNER_CONFIG.set(setup.config.clone()).expect("main_with runs once a process");
    }
    let loaded = if defaults { Rules::defaults() } else { Rules::load(&setup.config) };
    let rules = match loaded {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{}: {e}", cmd());
            std::process::exit(2);
        }
    };
    crate::names::set(&rules.project.command, &rules.project.env_prefix);
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        println!("{}", usage(&setup.extensions));
        std::process::exit(0);
    }
    let command = args.remove(0);
    let code = match run(setup, rules, &command, args) {
        Ok((text, code)) => {
            if !text.is_empty() {
                println!("{text}");
            }
            code
        }
        Err(e) => {
            eprintln!("{} {command}: {e}", cmd());
            2
        }
    };
    std::process::exit(code);
}

/// The state folder: `{PREFIX}_DIR`, else the config's `project.state_dir`.
pub fn state_dir(root: &Path, rules: &Rules) -> PathBuf {
    env("DIR").map(PathBuf::from).unwrap_or_else(|| root.join(&rules.project.state_dir))
}

/// What every command but the runner shares.
pub struct Env<'a> {
    pub root: &'a Path,
    pub rules: &'a Rules,
    pub store: &'a Store,
    pub exts: &'a [Box<dyn Extension>],
}

fn run(setup: Setup, rules: Rules, command: &str, args: Vec<String>) -> Result<(String, i32), String> {
    let store = Store::open(&state_dir(&setup.root, &rules))?;
    for k in rules.kinds.values().filter(|k| k.handler.is_some()) {
        if crate::extension::of(&setup.extensions, k).is_none() {
            return Err(crate::extension::missing(k));
        }
    }
    if matches!(command, "run" | "prune") {
        return serve(setup, rules, store, command == "prune");
    }
    let env = Env { root: &setup.root, rules: &rules, store: &store, exts: &setup.extensions };
    dispatch(&env, command, args, None)
}

fn serve(setup: Setup, rules: Rules, store: Store, prune: bool) -> Result<(String, i32), String> {
    let root = setup.root.clone();
    let graph_root = root.clone();
    let loader = Box::new(move || Graph::load(&graph_root));
    let state = store.root.clone();
    let mut runner = Runner::new(store, rules, &root, Box::new(RealExec), loader);
    runner.exts = setup.extensions;
    if prune {
        runner.prune();
        return Ok(("pruned".into(), 0));
    }
    let text = match runner.serve()? {
        Served::Idle => "runner: idle, exiting".into(),
        Served::Busy => "runner: another runner holds the lock".into(),
        Served::Replaced => {
            let store = Store::open(&state)?;
            let next = cli::ensure_runner(&store, &root).unwrap_or_else(|| "no new runner started".into());
            format!("runner: its binary was rebuilt; {next}")
        }
    };
    Ok((text, 0))
}

fn ticket(args: &[String]) -> Result<&str, String> {
    args.first().map(String::as_str).ok_or_else(|| "which ticket?".into())
}

/// A request left waiting for the owner: a runner started to put it to the
/// owner's dialog, where it can show one.
fn ask_through_runner(store: &Store, root: &Path) {
    if Requests::load(store).pending().next().is_some() {
        cli::ensure_runner(store, root);
    }
}

/// Runs an approved request's command as its agent asked it.
pub fn replay(env: &Env, request: &Request) -> Result<String, String> {
    let (first, rest) = request.replay.split_first().ok_or("the request holds no command")?;
    dispatch(env, first, rest.to_vec(), Some(request.clone())).map(|(text, _)| text)
}

/// One command; `replaying` is set while an approved request runs.
pub fn dispatch(
    env: &Env,
    command: &str,
    mut args: Vec<String>,
    replaying: Option<Request>,
) -> Result<(String, i32), String> {
    let (root, rules, store) = (env.root, env.rules, env.store);
    let mut gate = Gate::new(&rules.owner, store)?;
    gate.replaying = replaying;
    let ok = |s: String| Ok((s, 0));
    match command {
        "submit" => {
            let mut text = cli::submit(store, rules, env.exts, args)?;
            if let Some(started) = cli::ensure_runner(store, root) {
                text.push_str(&format!("\n{started}"));
            }
            ok(text)
        }
        "wait" => {
            let timeout = cli::take_flag(&mut args, "--timeout")
                .map(|t| t.parse::<f64>())
                .transpose()
                .map_err(|e| e.to_string())?;
            let t = ticket(&args)?.to_string();
            if store.job(&t).is_some_and(|j| !j.status.done()) {
                cli::ensure_runner(store, root);
            }
            cli::wait(store, &t, timeout)
        }
        "result" => {
            let json = args.iter().any(|a| a == "--json");
            args.retain(|a| a != "--json");
            let job = store.job(ticket(&args)?).ok_or("no such ticket")?;
            let text = match json {
                true => serde_json::to_string_pretty(&job)
                    .map_err(|e| format!("could not write the result as JSON: {e}"))?,
                false => cli::result_text(&job, now()),
            };
            Ok((text, if job.status.done() { cli::exit_of(&job) } else { 3 }))
        }
        "log" => {
            let job = store.job(ticket(&args)?).ok_or("no such ticket")?;
            let path = store.results(&job.ticket).join("log");
            let doing = format!("read the log of {} at", job.ticket);
            ok(std::fs::read_to_string(&path).map_err(|e| crate::store::describe(&doing, &path, &e))?)
        }
        "cancel" => ok(cli::cancel(store, ticket(&args)?)?),
        "priority" => {
            let out = crate::priority::command(store, rules, args, &gate, crate::names::env("AGENT"), now());
            ask_through_runner(store, root);
            ok(out?)
        }
        "requests" => ok(crate::owner::list(store, now())),
        "approve" | "refuse" => {
            let caller = cli::asker(&mut args)?;
            let why = cli::take_flag(&mut args, "--why");
            let id =
                args.first().ok_or_else(|| format!("{} {command} ID ({} requests lists them)", cmd(), cmd()))?.clone();
            let replay = |r: &Request| replay(env, r);
            ok(crate::owner::decide(&gate, &id, command == "approve", why, caller, &replay)?)
        }
        "notices" => {
            let all = args.iter().any(|a| a == "--all");
            let who = cli::agent(&mut args)?;
            let text = match all {
                true => crate::notices::archive_for(store, &who),
                false => crate::notices::all_for(store, &who),
            };
            ok(if text.is_empty() { format!("no notices for {who}") } else { text })
        }
        "board" if args.iter().any(|a| a == "--json") => ok(board::render_json(store, rules, now())),
        "board" => ok(board::render(store, rules, env.exts, now())),
        "kinds" => ok(rules
            .kinds
            .iter()
            .map(|(n, k)| format!("{n:<14} [{}] {}", k.lane(), k.about))
            .collect::<Vec<_>>()
            .join("\n")),
        "switch" => {
            let out = crate::switch::command(store, rules, &gate, args, now());
            ask_through_runner(store, root);
            ok(out?)
        }
        "hold" => ok(cli::hold(store, rules, env.exts, &gate, args)?),
        "go" => ok(cli::go(store, &gate, args)?),
        "claim" => ok(cli_claims::claim(store, root, args)?),
        "release" => ok(cli_claims::release(store, root, args)?),
        "ready" => ok(cli_claims::ready(store, root, args, true)?),
        "unready" => ok(cli_claims::ready(store, root, args, false)?),
        "claims" if args.iter().any(|a| a == "--stale") => {
            ok(crate::claims::stale::report(store, root, &rules.claims, now()))
        }
        "claims" if args.iter().any(|a| a == "--json") => ok(cli_claims::list_json(store)),
        "claims" => ok(cli_claims::list(store)),
        "fingerprint" => ok(cli_claims::show_fingerprint(store, rules, root, ticket(&args)?)?),
        _ => {
            let cx = Cx { store, rules, root, gate: &gate, now: now() };
            match env.exts.iter().find_map(|e| e.command(&cx, command, args.clone())) {
                Some(r) => {
                    ask_through_runner(store, root);
                    ok(r?)
                }
                None => Err(format!(
                    "no command {command:?} ({} help lists them; {} names the agent)",
                    cmd(),
                    env_var("AGENT")
                )),
            }
        }
    }
}
