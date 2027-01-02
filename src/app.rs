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
    /// Discover a project using the caller and executable locations.
    pub fn discover(args: &mut Vec<String>) -> Result<Setup, String> {
        crate::discovery::discover(args)
    }
}

fn usage(exts: &[Box<dyn Extension>]) -> String {
    let c = cmd();
    let mut s = format!(
        "{c}: the agents' job queue
  {c} NAME [COMMAND [ARGS]]      select a project by name (default command: board)
  {c} submit --agent NAME [--needs built|any|crates=A,B|fingerprint=H] [--expect 20m] KIND [ARGS]
                                 queue a job; prints its ticket first, then its ETA;
                                 --expect: how long it takes, when you know it is long
  {c} wait TICKET... [--any|--all] [--progress] [--timeout S]  first result (default) or stream all
  {c} result TICKET [--json]     its result now (status, exit, log, files, notes)
  {c} log TICKET                 its whole log
  {c} cancel TICKET              drop it, or stop it if running
  {c} remote HOST --project NAME COMMAND [ARGS]   use a Unix worker over SSH
  {c} replay --simulate [--slots N] [--cpu N] [--memory-mib N] [--policy priority|fifo|shortest]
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
  {c} pause [--reason WHY]       pause new starts and let active jobs finish
  {c} go
  {c} resources [--json]         measured resource use and reservations
  {c} yield [on|off]             set manual yielding
  {c} stop                       stop an inactive runner before migration or reconfiguration
  {c} migrate                    migrate an offline JSON queue to redb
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
    s.push('\n');
    s.push_str(crate::diagnostics::usage());
    for line in exts.iter().flat_map(|e| e.usage()) {
        s.push_str(&format!("\n  {line}"));
    }
    s
}

pub(crate) static CONFIG_HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
pub(crate) static RUNNER_CONFIG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Reads the config, runs the command in the process's arguments, exits.
pub fn main_with(setup: Setup) -> ! {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "--project") {
        let _ = cli::take_flag(&mut args, "--project");
    }
    if args.first().is_some_and(|s| s == "--config") {
        let _ = cli::take_flag(&mut args, "--config");
    }
    main_with_args(setup, args)
}

/// Run the command left after project discovery.
pub fn main_with_args(setup: Setup, mut args: Vec<String>) -> ! {
    let defaults = setup.config.as_os_str().is_empty();
    // The runner `submit` starts reads the same config.
    if !defaults {
        // `main_with` never returns, so it is entered once a process.
        RUNNER_CONFIG.set(setup.config.clone()).expect("main_with runs once a process");
    }
    let loaded = if defaults {
        Rules::defaults()
    } else {
        std::fs::read_to_string(&setup.config)
            .map_err(|e| crate::store::describe("read the config", &setup.config, &e))
            .and_then(|text| {
                let _ = CONFIG_HASH.set(blake3::hash(text.as_bytes()).to_hex().to_string());
                Rules::parse(&text, &setup.config.display().to_string())
            })
    };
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
    let output = if (command == "events" && args.iter().any(|a| a == "--follow"))
        || (command == "watch" && !args.iter().any(|a| a == "--once"))
    {
        crate::diagnostics::follow(&command, &args, |cmd, args| run(&setup, &rules, cmd, args))
    } else if command == "run" {
        let state = state_dir(&setup.root, &rules);
        rules.control.open(&state).and_then(|store| serve(setup, rules, store))
    } else {
        run(&setup, &rules, &command, args)
    };
    let code = match output {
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
    env("DIR")
        .map(PathBuf::from)
        .or_else(|| crate::discovery::LIVE_STATE.get().cloned())
        .unwrap_or_else(|| root.join(&rules.project.state_dir))
}

/// What every command but the runner shares.
pub struct Env<'a> {
    pub root: &'a Path,
    pub rules: &'a Rules,
    pub store: &'a Store,
    pub exts: &'a [Box<dyn Extension>],
}

fn run(setup: &Setup, rules: &Rules, command: &str, args: Vec<String>) -> Result<(String, i32), String> {
    let state = state_dir(&setup.root, rules);
    if command == "migrate" {
        return Store::migrate_redb(&state).map(|s| (s, 0));
    }
    if let Some(reply) = crate::socket::forward(&state, &setup.root, rules, command, &args)? {
        return reply;
    }
    if command == "yield"
        || (command == "submit"
            && (rules.resources.is_some()
                || rules.kinds.values().any(|k| k.deduplicate)
                || args
                    .iter()
                    .any(|a| matches!(a.as_str(), "--after" | "--after-success" | "--replace-pending" | "--group"))))
    {
        crate::socket::require_current_worker(&state)?;
    }
    if command == "stop" {
        return if crate::runner::running(&Store::at(&state)).is_some() {
            Err("the running worker has no control socket. Wait for it to exit".into())
        } else {
            Ok(("runner is already stopped".into(), 0))
        };
    }
    let store = rules.control.open(&state)?;
    check_handlers(setup, rules)?;
    if command == "prune" {
        let runner =
            Runner::new(store, rules.clone(), &setup.root, Box::new(RealExec), Box::new(|| Ok(Graph::default())));
        runner.prune();
        return Ok(("pruned".into(), 0));
    }
    let env = Env { root: &setup.root, rules, store: &store, exts: &setup.extensions };
    dispatch(&env, command, args, None)
}

fn check_handlers(setup: &Setup, rules: &Rules) -> Result<(), String> {
    for k in rules.kinds.values().filter(|k| k.handler.is_some()) {
        if crate::extension::of(&setup.extensions, k).is_none() {
            return Err(crate::extension::missing(k));
        }
    }
    Ok(())
}

fn serve(setup: Setup, rules: Rules, store: Store) -> Result<(String, i32), String> {
    check_handlers(&setup, &rules)?;
    let root = setup.root.clone();
    let graph_root = root.clone();
    let loader = Box::new(move || Graph::load(&graph_root));
    let state = store.root.clone();
    let executor = crate::resources::executor(&rules, &store);
    let mut runner = Runner::new(store, rules, &root, executor, loader);
    runner.exts = setup.extensions;
    let outcome = runner.serve()?;
    drop(runner);
    let text = match outcome {
        Served::Idle => "runner: idle, exiting".into(),
        Served::Busy => "runner: another runner holds the lock".into(),
        Served::Replaced => {
            let store = Store::at(&state);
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
            let progress = args.iter().any(|s| s == "--progress");
            args.retain(|s| s != "--progress");
            if timeout.is_some_and(|t| !t.is_finite()) {
                return Err("wait timeout must be finite".into());
            }
            let tickets = cli::multi::Tickets::parse(args)?;
            if tickets.read(store)?.iter().any(|j| !j.status.done()) {
                cli::ensure_runner(store, root);
            }
            if tickets.pending.len() == 1 {
                cli::wait_with_progress(store, &tickets.pending[0], timeout, progress.then_some(rules))
            } else {
                cli::multi::local(store, tickets, timeout, progress.then_some(rules))
            }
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
        "cancel" if args.iter().any(|a| a == "--cascade") => {
            args.retain(|a| a != "--cascade");
            ok(crate::workflow::cancel_many(store, None, Some(ticket(&args)?), true)?)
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
        "where" | "doctor" | "why" | "history" | "stats" | "replay" | "events" | "group" | "cancel-group" | "watch" => {
            crate::diagnostics::command(env, command, args)
        }
        "resources" => ok(crate::resources::report(store, rules, args.iter().any(|a| a == "--json"))?),
        "yield" => {
            let agent = cli::asker(&mut args)?;
            let enabled = match args.first().map(String::as_str) {
                None => true,
                Some("on") if args.len() == 1 => true,
                Some("off") if args.len() == 1 => false,
                _ => return Err(format!("{} yield [on|off]", cmd())),
            };
            let value = if enabled { "on" } else { "off" };
            let mut replay = vec!["yield".into(), value.into()];
            replay.extend(cli::flag_words("--agent", agent.as_ref()));
            gate.allow(&crate::owner::Ask {
                action: "yield".into(),
                agent,
                facts: format!("set manual yielding {value}"),
                words: None,
                replay,
            })?;
            let _guard = store.lock()?;
            crate::resources::set_yield(store, enabled)?;
            ok(format!("manual yielding {value}"))
        }
        "pause" => ok(cli::pause(store, rules, env.exts, &gate, args)?),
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
