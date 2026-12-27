//! A job kind as the config describes it: how its jobs run, in which lane,
//! and what a request of it may carry.

use std::collections::BTreeMap;

use serde::Deserialize;

/// How a kind's job is run.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// `cargo <cargo> ARGS`, merged with like requests where that is exact.
    Cargo,
    /// A built binary run with ARGS, built first only when its sources moved.
    Binary,
    /// `command ARGS`, as it is.
    Script,
    /// Run by a handler the project's own build registers (`Extension`).
    Custom,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    pub mode: Mode,
    /// Safe to share with an equivalent request.
    #[serde(default)]
    pub deduplicate: bool,
    /// Reservation for one execution of this kind.
    #[serde(default)]
    pub resources: Option<crate::resources::Request>,
    /// One line for the kinds list.
    #[serde(default)]
    pub about: String,
    /// The lane it runs in; `defaults.lane` when absent. A binary's build
    /// always runs in the cargo lane.
    #[serde(default)]
    pub lane: Option<String>,
    /// Merged with other requests of the kind into one cargo invocation.
    #[serde(default)]
    pub batchable: bool,
    /// Higher goes first; ties by ticket.
    #[serde(default)]
    pub priority: Option<i32>,
    /// Killed past it (0: never), whatever the estimate: the ceiling.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// Its own values over `[limits]` (overdue and stopped by the estimate).
    #[serde(default)]
    pub limits: Option<crate::limits::KindLimits>,
    /// The guess before any run of the kind has been timed, in seconds.
    #[serde(default)]
    pub estimate_s: Option<u64>,
    /// `CARGO_BUILD_JOBS` for every process the job starts.
    #[serde(default)]
    pub jobs: Option<u32>,
    /// More environment for every process the job starts.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The cargo subcommand (`test`, `check`, `build`) in mode cargo.
    #[serde(default)]
    pub cargo: Option<String>,
    /// Mode script: the command. `{args}` stands for the request's
    /// arguments (appended when absent), `{root}`, `{ticket}`, `{results}`
    /// and `{binary}` for the project root, the ticket, its results folder
    /// and the kind's binary.
    #[serde(default)]
    pub command: Vec<String>,
    /// The binary in mode binary; the binary a script or custom handler
    /// runs, built first like a binary kind's.
    #[serde(default)]
    pub binary: Option<Binary>,
    /// Freshness of `binary` whatever the request asks (`any`: a custom
    /// handler's own tool, whose request `--needs` means something else).
    #[serde(default)]
    pub binary_needs: Option<String>,
    /// Mode custom: the handler's name.
    #[serde(default)]
    pub handler: Option<String>,
    /// Further binaries a handler reads (recorded like the queue's own builds).
    #[serde(default)]
    pub also_binaries: Vec<Binary>,
    /// Workspace crates a script compiles: others' files not ready in them
    /// hold it, and with `prebuild` the queue builds them first.
    #[serde(default)]
    pub packages: Vec<String>,
    /// Mode script: the cargo command its own build is, without `-p`
    /// (`["test", "--no-run", "--lib"]` for a script running `cargo test -p
    /// P --lib FILTER`). Before the script runs, the queue runs it once for
    /// each of `packages` with JSON messages, so the script finds them built;
    /// errors are put to their files' claimers, and a job whose build fails
    /// only in files other agents claim waits for them instead of failing.
    #[serde(default)]
    pub prebuild: Vec<String>,
    /// Paths a job of the kind reads, from the root: another agent's unready
    /// claim there holds it. With no cargo section, a script reads the
    /// whole tree when this is absent.
    #[serde(default)]
    pub reads: Option<Vec<String>>,
    /// Folders whose new files (of `artifact_ext`) belong to the job.
    #[serde(default)]
    pub artifact_dirs: Vec<String>,
    #[serde(default = "png")]
    pub artifact_ext: Vec<String>,
    /// The flag naming a job's own output folder (its files are collected too).
    #[serde(default)]
    pub out_flag: Option<String>,
    /// Flags a request must carry.
    #[serde(default)]
    pub require_flags: Vec<String>,
    /// Flags a request may not carry.
    #[serde(default)]
    pub forbid_flags: Vec<String>,
    /// Added to every run unless the request is timed or already carries the first.
    #[serde(default)]
    pub untimed_args: Vec<String>,
    /// The queue's own flag marking a timed measurement: stripped, no
    /// `untimed_args`, and the test slots drop to one while it runs.
    #[serde(default)]
    pub timed_flag: Option<String>,
    /// Freshness asked when a request names none (mode binary).
    #[serde(default = "default_needs")]
    pub default_needs: String,
    /// Mode binary: queued requests run together in one process.
    #[serde(default)]
    pub batch: Option<BatchRule>,
    /// Under a hold, a queued job of the kind waits whatever its lane unless
    /// its request carries one of these flags.
    #[serde(default)]
    pub hold_unless: Vec<String>,
    /// Said after a request of the kind is queued.
    #[serde(default)]
    pub hint: Option<String>,
}

fn png() -> Vec<String> {
    vec!["png".into()]
}

fn default_needs() -> String {
    "built".into()
}

/// How a binary kind's requests share one process: the binary is given
/// `flag FILE`, a file of asks, one a line, each its arguments split by tabs.
/// It prints `== ask N: start` and `== ask N: exit CODE` around each (from 1),
/// and the paths of the files it writes inside them.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRule {
    pub flag: String,
    /// Most asks in one process.
    pub max: usize,
    /// Flags an ask must carry to share a process.
    #[serde(default)]
    pub require: Vec<String>,
    /// Flags that keep an ask in a process of its own.
    #[serde(default)]
    pub forbid: Vec<String>,
}

impl BatchRule {
    /// Whether these arguments may share a process.
    pub fn takes(&self, args: &[String]) -> bool {
        let plain = args.iter().all(|a| !a.contains(['\t', '\n']));
        let has = |f: &String| args.contains(f);
        plain && self.require.iter().all(has) && !self.forbid.iter().any(has)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Binary {
    pub package: String,
    pub bin: String,
    #[serde(default)]
    pub release: bool,
}

impl Binary {
    /// The binary's path from the root, in cargo's target folder.
    pub fn path(&self) -> String {
        format!("{}/{}/{}", crate::config::target_dir(), if self.release { "release" } else { "debug" }, self.bin)
    }
}

impl Kind {
    /// The lane its jobs run in (set from the defaults when loaded).
    pub fn lane(&self) -> &str {
        self.lane.as_deref().unwrap_or("main")
    }

    pub fn priority(&self) -> i32 {
        self.priority.unwrap_or(0)
    }

    pub fn timeout_s(&self) -> u64 {
        self.timeout_s.unwrap_or(0)
    }

    pub fn estimate_s(&self) -> u64 {
        self.estimate_s.unwrap_or(60)
    }

    /// The environment every process of the job gets.
    pub fn env(&self) -> Vec<(String, String)> {
        let jobs = self.jobs.map(|j| ("CARGO_BUILD_JOBS".to_string(), j.to_string()));
        jobs.into_iter().chain(self.env.iter().map(|(k, v)| (k.clone(), v.clone()))).collect()
    }

    /// A script the queue builds first (`prebuild`).
    pub fn prebuilds(&self) -> bool {
        self.mode == Mode::Script && !self.prebuild.is_empty() && !self.packages.is_empty()
    }

    /// Whether its run compiles Rust: a script naming `packages`.
    pub fn compiles(&self) -> bool {
        self.mode == Mode::Script && !self.packages.is_empty()
    }

    /// Whether it runs on a built binary (and may wait for its build).
    pub fn on_binary(&self) -> bool {
        match self.mode {
            Mode::Binary => true,
            Mode::Script | Mode::Custom => self.binary.is_some(),
            Mode::Cargo => false,
        }
    }

    /// Why a queued job of the kind waits under a hold in any lane: it
    /// carries none of `hold_unless`.
    pub fn held_anyway(&self, args: &[String]) -> Option<String> {
        if self.hold_unless.is_empty() || self.hold_unless.iter().any(|f| args.contains(f)) {
            return None;
        }
        Some(format!("it runs under a hold only with {}", self.hold_unless.join(" or ")))
    }
}
