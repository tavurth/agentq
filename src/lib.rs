#![cfg(unix)]

//! agentq: one job queue for many coding agents sharing one machine.
//! Requests live in JSON files or redb in the project's state folder. One
//! runner merges and runs them in lanes; agents claim the files they edit
//! and say when those are whole; the owner may hold the queue, give an
//! agent priority and approve what the config gates. Cargo workspaces get
//! merged builds, binary fingerprints and compile errors put to whoever
//! claims the file (the config's `[cargo]` section).

pub mod app;
pub mod board;
pub mod cargo;
pub mod claims;
pub mod cli;
pub mod config;
pub mod diagnostics;
pub mod discovery;
pub mod estimate;
pub mod exec;
pub mod extension;
pub mod fingerprint;
pub mod graph;
pub mod job;
pub mod limits;
pub mod names;
pub mod needs;
pub mod notices;
pub mod outside;
pub mod owner;
pub mod plan;
pub mod priority;
pub mod readiness;
pub mod resources;
pub mod runner;
pub mod simulation;
pub mod socket;
pub mod store;
pub mod switch;
pub mod workflow;

/// The path of `append` before it moved to [`store`], kept for existing users.
#[doc(hidden)]
pub mod run_cargo {
    pub use crate::store::append;
}
