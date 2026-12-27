//! The names a project gives the queue: the command its agents type (said
//! in every message) and the prefix of its environment variables. Set once
//! at start from the config; `agentq` and `AGENTQ` until then.

use std::sync::OnceLock;

static NAMES: OnceLock<(String, String)> = OnceLock::new();

/// Sets the command name and the environment prefix; the first call wins.
pub fn set(command: &str, env_prefix: &str) {
    let _ = NAMES.set((command.to_string(), env_prefix.to_string()));
}

/// The command agents type: `agentq`, or the project's own (`myq`).
pub fn cmd() -> &'static str {
    NAMES.get().map_or("agentq", |(c, _)| c.as_str())
}

/// `{PREFIX}_{name}`: `AGENTQ_AGENT`, or `MYQ_AGENT` for a project with prefix `MYQ`.
pub fn env_var(name: &str) -> String {
    format!("{}_{name}", NAMES.get().map_or("AGENTQ", |(_, p)| p.as_str()))
}

/// The environment variable's value, when set and not blank.
pub fn env(name: &str) -> Option<String> {
    if name == "AGENT"
        && let Some(value) = CALLER.with(|caller| caller.get().cloned())
    {
        return value;
    }
    std::env::var(env_var(name)).ok().filter(|v| !v.trim().is_empty())
}

thread_local! {
    // Each control request runs on a dedicated thread. Never let the agent
    // who started a runner become the identity of a later owner command.
    static CALLER: std::cell::OnceCell<Option<String>> = const { std::cell::OnceCell::new() };
}

pub(crate) fn set_caller(agent: Option<String>) {
    CALLER.with(|caller| caller.set(agent).expect("a control thread handles one request"));
}
