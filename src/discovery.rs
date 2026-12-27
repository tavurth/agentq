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

fn registered(name: Option<&str>) -> Result<Option<PathBuf>, String> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
    let Some(path) = dir.map(|d| d.join("agentq/projects.toml")) else {
        return if name.is_some() { Err("no user config directory".into()) } else { Ok(None) };
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if name.is_none() && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let reg: Registry = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(key) = name.or(reg.default.as_deref()) else { return Ok(None) };
    let config = reg.projects.get(key).ok_or_else(|| format!("unknown project {key:?} in {}", path.display()))?;
    if !config.is_absolute() {
        return Err(format!("project {key:?} requires an absolute config path in {}", path.display()));
    }
    Ok(Some(config.clone()))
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
    let here = std::env::current_dir().map_err(|e| format!("could not read the current folder: {e}"))?;
    let explicit = match args.first().map(String::as_str) {
        Some(flag @ ("--config" | "--project")) => {
            let value = args.get(1).filter(|v| !v.is_empty()).ok_or_else(|| format!("{flag} requires a value"))?;
            let config = if flag == "--config" {
                Some((PathBuf::from(value), "--config"))
            } else {
                registered(Some(value))?.map(|p| (p, "--project"))
            };
            args.drain(..2);
            config
        }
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
        registered(Some(&key))?.map(|p| (p, "AGENTQ_PROJECT"))
    } else if let Some(pair) = choose(&here, std::env::current_exe().ok().as_deref(), read_only)? {
        Some(pair)
    } else {
        registered(None)?.map(|p| (p, "registered default"))
    };
    let (root, config, source) = if let Some((path, source)) = chosen {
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
