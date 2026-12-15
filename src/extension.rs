//! What a project's own build adds to the queue: handlers for its custom
//! job kinds (`mode = "custom"`, `handler = NAME`), its own commands, and
//! lines on the board. The `agentq` binary has none; a project that needs
//! some builds its own small binary around `app::main_with`.

use std::path::Path;

use crate::config::{Kind, Rules};
use crate::job::Job;
use crate::owner::Gate;
use crate::runner::Runner;
use crate::store::Store;

/// What a command is given.
pub struct Cx<'a> {
    pub store: &'a Store,
    pub rules: &'a Rules,
    pub root: &'a Path,
    pub gate: &'a Gate<'a>,
    pub now: f64,
}

pub trait Extension: Send + Sync {
    /// The handler name custom kinds give.
    fn name(&self) -> &str;

    /// Checks a request of a custom kind before it is queued.
    fn check(&self, _kind: &Kind, _args: &[String]) -> Result<(), String> {
        Ok(())
    }

    /// Runs a custom kind's job; it must end it (`Runner::finish`).
    fn run(&self, r: &Runner, job: &Job, kind: &Kind, notes: &[String]);

    /// A queued job of its kinds that waits while a hold is on, whatever
    /// its lane: why.
    fn held(&self, _job: &Job, _kind: &Kind) -> Option<String> {
        None
    }

    /// Usage lines for its commands.
    fn usage(&self) -> Vec<String> {
        Vec::new()
    }

    /// Runs `cmd` when it is one of its own; none when it is not.
    fn command(&self, _cx: &Cx, _cmd: &str, _args: Vec<String>) -> Option<Result<String, String>> {
        None
    }

    /// Lines for the board.
    fn board(&self, _store: &Store, _now: f64) -> Vec<String> {
        Vec::new()
    }
}

/// Why a custom kind cannot run in this build.
pub fn missing(kind: &Kind) -> String {
    format!("no handler {:?} in this build of {}", kind.handler.as_deref().unwrap_or_default(), crate::names::cmd())
}

/// The extension handling a kind, by its handler name.
pub fn of<'a>(exts: &'a [Box<dyn Extension>], kind: &Kind) -> Option<&'a dyn Extension> {
    let name = kind.handler.as_deref()?;
    exts.iter().find(|e| e.name() == name).map(|e| e.as_ref())
}
