//! Select one project before opening any state files.
use crate::app::{Setup, CONFIG};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static SOURCE: OnceLock<&'static str> = OnceLock::new();
pub fn source() -> &'static str {
    SOURCE.get().copied().unwrap_or("explicit setup")
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Registry {
    default: Option<String>,
    projects: BTreeMap<String, PathBuf>,
}

pub(crate) mod live;
pub(crate) static LIVE_STATE: OnceLock<PathBuf> = OnceLock::new();
static LIVE_ROOT: OnceLock<PathBuf> = OnceLock::new();

fn user_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
    dir.map(|d| d.join("agentq"))
}

fn registered(name: Option<&str>) -> Result<Option<PathBuf>, String> {
    let user = user_dir().map(|d| d.join("projects.toml"));
    // Shared installations may publish names, never a default queue.
    let shared = name
        .and_then(|_| std::env::current_exe().ok()?.canonicalize().ok())
        .map(|exe| exe.with_file_name("agentq-projects.toml"));
    for path in [user, shared].into_iter().flatten() {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let reg: Registry = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let Some(key) = name.or(reg.default.as_deref()) else { continue };
        let Some(config) = reg.projects.get(key) else {
            if name.is_some() {
                continue;
            }
            return Err(format!("unknown project {key:?} in {}", path.display()));
        };
        if !config.is_absolute() {
            return Err(format!("project {key:?} requires an absolute config path in {}", path.display()));
        }
        return Ok(Some(config.clone()));
    }
    if let Some(key) = name {
        if let Some(config) = live::find(key)? {
            return Ok(Some(config));
        }
        if Path::new(key).file_name().and_then(|s| s.to_str()) == Some(key)
            && let Some(home) = std::env::var_os("HOME")
        {
            let config = PathBuf::from(home).join("src").join(key).join(CONFIG);
            if config.is_file() {
                return Ok(Some(config));
            }
        }
    }
    Ok(None)
}

fn named(key: &str) -> Result<PathBuf, String> {
    registered(Some(key))?.ok_or_else(|| format!("unknown project {key:?}"))
}

/// Built-in commands take precedence over project names.
fn is_command(first: &str) -> bool {
    first.starts_with('-')
        || matches!(first, "help" | "remote" | "owner-session")
        || [
            "submit",
            "wait",
            "result",
            "log",
            "cancel",
            "priority",
            "requests",
            "approve",
            "refuse",
            "notices",
            "board",
            "kinds",
            "switch",
            "where",
            "doctor",
            "why",
            "history",
            "stats",
            "replay",
            "events",
            "group",
            "cancel-group",
            "watch",
            "resources",
            "yield",
            "pause",
            "hold",
            "go",
            "claim",
            "release",
            "ready",
            "unready",
            "claims",
            "fingerprint",
            "run",
            "stop",
            "migrate",
            "prune",
        ]
        .contains(&first)
}

fn nearest(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().map(|d| d.join(CONFIG)).find(|p| p.is_file())
}

fn choose(here: &Path, exe: Option<&Path>, read_only: bool) -> Result<Option<(PathBuf, &'static str)>, String> {
    let local = nearest(here);
    let bundled = exe.and_then(Path::parent).and_then(nearest);
    match (local,bundled){
        (Some(a),Some(b)) if !read_only && a.canonicalize().ok()!=b.canonicalize().ok() =>
            Err(format!("ambiguous queue: working directory selects {} but executable selects {}. Choose --config PATH before the command",a.display(),b.display())),
        (Some(p),_)=>Ok(Some((p,"working directory"))),
        (None,Some(p))=>Ok(Some((p,"executable location"))),
        _=>Ok(None),
    }
}

pub fn discover(args: &mut Vec<String>) -> Result<Setup, String> {
    discover_inner(args, false)
}

/// Only the standalone CLI knows the complete command set. Embedded
/// applications can provide additional commands through extensions.
pub fn discover_cli(args: &mut Vec<String>) -> Result<Setup, String> {
    discover_inner(args, true)
}

fn discover_inner(args: &mut Vec<String>, shorthand: bool) -> Result<Setup, String> {
    let here = std::env::current_dir().map_err(|e| format!("could not read the current folder: {e}"))?;
    let explicit = match args.first().map(String::as_str) {
        Some(flag @ ("--config" | "--project")) => {
            let value = args.get(1).filter(|v| !v.is_empty()).ok_or_else(|| format!("{flag} requires a value"))?;
            let config = if flag == "--config" {
                Some((PathBuf::from(value), "--config"))
            } else {
                Some((named(value)?, "--project"))
            };
            args.drain(..2);
            config
        }
        Some(key) if shorthand && !is_command(key) => registered(Some(key))?.map(|path| {
            args.remove(0);
            if args.is_empty() {
                args.push("board".into());
            }
            (path, "--project")
        }),
        _ => None,
    };
    let read_only = matches!(
        args.first().map(String::as_str),
        None | Some(
            "where"
                | "doctor"
                | "help"
                | "--help"
                | "-h"
                | "board"
                | "kinds"
                | "why"
                | "history"
                | "stats"
                | "resources"
                | "replay"
                | "events"
                | "result"
                | "log"
                | "group"
                | "watch"
        )
    );
    let chosen = if explicit.is_some() {
        explicit
    } else if let Some(p) = std::env::var_os("AGENTQ_CONFIG") {
        Some((p.into(), "AGENTQ_CONFIG"))
    } else if let Ok(key) = std::env::var("AGENTQ_PROJECT") {
        Some((named(&key)?, "AGENTQ_PROJECT"))
    } else if let Some(pair) = choose(&here, std::env::current_exe().ok().as_deref(), read_only)? {
        Some(pair)
    } else {
        registered(None)?.map(|p| (p, "registered default"))
    };
    let (root, config, source) = if let Some((path, source)) = chosen {
        if path.as_os_str().is_empty()
            && let Some(root) = LIVE_ROOT.get()
        {
            let _ = SOURCE.set(source);
            return Ok(Setup { root: root.clone(), config: path, extensions: Vec::new() });
        }
        let p = path.canonicalize().map_err(|e| format!("could not find the config {}: {e}", path.display()))?;
        if !p.is_file() {
            return Err(format!("{} is not a configuration file", p.display()));
        }
        (p.parent().unwrap_or(&here).to_owned(), p, source)
    } else {
        (
            here.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&here).to_owned(),
            PathBuf::new(),
            "built-in defaults",
        )
    };
    let _ = SOURCE.set(source);
    Ok(Setup { root, config, extensions: Vec::new() })
}

/// Resolve identity locally, even when the runner is unavailable or owned by another account.
pub fn location(setup: &Setup, json: bool) -> Result<String, String> {
    let rules = if setup.config.as_os_str().is_empty() {
        crate::config::Rules::defaults()?
    } else {
        crate::config::Rules::load(&setup.config)?
    };
    crate::names::set(&rules.project.command, &rules.project.env_prefix);
    let state = crate::app::state_dir(&setup.root, &rules);
    let pid =
        state.join("runner.lock").is_file().then(|| crate::runner::running(&crate::store::Store::at(&state))).flatten();
    let control = crate::socket::status(&state);
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let binary = std::env::current_exe().map_err(|e| e.to_string())?;
    let config =
        if setup.config.as_os_str().is_empty() { "(built-in)".into() } else { setup.config.display().to_string() };
    if json {
        return Ok(serde_json::json!({"root":setup.root,"config":config,"discovery":source(),"state":state,"runner":pid,"uid":uid,"executable":binary,"control":control,"database":rules.control.database}).to_string());
    }
    Ok(format!("Root       {}\nConfig     {config}\nDiscovery  {}\nExecutable {}\nState      {}\nRunner     {}\nCaller UID {uid}\nControl    {control}",setup.root.display(),source(),binary.display(),state.display(),pid.map_or_else(||"offline or inaccessible".into(),|v| v.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_both_trees_but_require_an_explicit_choice_for_writes() {
        let base = std::env::temp_dir().join(format!("agentq-discovery-{}", std::process::id()));
        let a = base.join("a");
        let b = base.join("b");
        for p in [&a, &b] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(p.join(CONFIG), "").unwrap();
        }
        let exe = a.join("target/debug/agentq");
        assert_eq!(choose(&base, Some(&exe), false).unwrap().unwrap().0, a.join(CONFIG));
        assert!(choose(&b, Some(&exe), false).is_err());
        assert_eq!(choose(&b, Some(&exe), true).unwrap().unwrap().0, b.join(CONFIG));
        assert!(choose(&a, Some(&exe), false).unwrap().is_some());
        std::fs::remove_dir_all(base).unwrap();
    }
}
