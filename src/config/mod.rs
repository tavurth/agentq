//! The queue's rules, read at run time from the project's config file
//! (`agentq.toml`): its names and folders, the runner's pace, the lanes,
//! what a hold stops, who must approve what, the optional cargo support,
//! and every job kind.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;

pub mod kind;
mod locate;

pub use kind::{BatchRule, Binary, Kind, Mode};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    #[serde(default)]
    pub project: Project,
    #[serde(default)]
    pub control: crate::socket::Control,
    /// Optional per-machine scheduling limits.
    #[serde(default)]
    pub resources: Option<crate::resources::Budget>,
    #[serde(default)]
    pub runner: RunnerRules,
    /// Each lane runs `slots` things at once beside the others. Absent: the
    /// lanes the kinds name, one slot each.
    #[serde(default)]
    pub lanes: BTreeMap<String, Lane>,
    #[serde(default)]
    pub hold: HoldRules,
    #[serde(default)]
    pub readiness: crate::readiness::ReadyRules,
    #[serde(default)]
    pub priority: PriorityRules,
    #[serde(default)]
    pub claims: ClaimRules,
    #[serde(default)]
    pub owner: crate::owner::OwnerRules,
    /// Present: the project is a cargo workspace and the cargo modes,
    /// fingerprints and compile-error attribution are on.
    #[serde(default)]
    pub cargo: Option<CargoRules>,
    #[serde(default)]
    pub outside: OutsideRules,
    #[serde(default)]
    pub defaults: Defaults,
    /// Limits that follow each job's estimate; a kind's `limits` over them.
    #[serde(default)]
    pub limits: crate::limits::LimitRules,
    pub kinds: BTreeMap<String, Kind>,
    /// The owner's switches (`switch NAME on|off`), told to every job.
    #[serde(default)]
    pub switches: BTreeMap<String, Switch>,
    /// Each extension's own settings, by its name, read by the extension.
    #[serde(default)]
    pub extensions: BTreeMap<String, toml::Table>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Project {
    /// The command agents type, said in messages.
    pub command: String,
    /// `{PREFIX}_AGENT`, `{PREFIX}_DIR`, `{PREFIX}_NO_AUTOSTART`.
    pub env_prefix: String,
    /// The queue's files, from the root.
    pub state_dir: String,
}

impl Default for Project {
    fn default() -> Self {
        Project { command: "agentq".into(), env_prefix: "AGENTQ".into(), state_dir: ".agentq".into() }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RunnerRules {
    /// Seconds with nothing queued or running before the runner exits.
    pub idle_exit_s: u64,
    /// How often an idle lane looks at the queue, in ms.
    pub poll_ms: u64,
    /// Logs of finished jobs older than this are deleted (collected files are kept).
    pub prune_logs_after_days: u64,
    /// Finished jobs listed on the board.
    pub board_recent: usize,
    /// Longest a job waits on another agent's unready claim, in seconds.
    pub ready_wait_s: u64,
    /// Past runs averaged for an estimate.
    pub estimate_history: usize,
    /// Times a job is started again after its runner died under it.
    pub max_attempts: u32,
    /// Requesters of a merged test batch whose test binaries run at once;
    /// one while a timed job runs.
    pub test_slots: usize,
}

impl Default for RunnerRules {
    fn default() -> Self {
        RunnerRules {
            idle_exit_s: 900,
            poll_ms: 500,
            prune_logs_after_days: 7,
            board_recent: 12,
            ready_wait_s: 600,
            estimate_history: 5,
            max_attempts: 2,
            test_slots: 1,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Lane {
    pub slots: usize,
}

impl Default for Lane {
    fn default() -> Self {
        Lane { slots: 1 }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HoldRules {
    /// Lanes a hold stops starting new work in (empty: every lane);
    /// an owner hold also cancels active jobs in these lanes.
    pub lanes: Vec<String>,
    /// A hold lifts by itself after this many seconds; 0 keeps it until lifted.
    pub max_s: u64,
}

/// The owner's grant of priority to an agent.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PriorityRules {
    /// A grant with no `--for` ends after this many seconds.
    pub default_s: u64,
    /// No grant lasts longer, so none is left on by mistake.
    pub max_s: u64,
}

impl Default for PriorityRules {
    fn default() -> Self {
        PriorityRules { default_s: 3600, max_s: 4 * 3600 }
    }
}

/// When the runner releases a claim left behind (`stale`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ClaimRules {
    /// A claim whose paths were all untouched this long, in seconds, past
    /// its agent's `--in`, with no job of its agent queued or running, is released.
    pub untouched_s: u64,
    /// The deadline of a claim whose agent gave no `--in`: this long after it was made.
    pub no_plan_s: u64,
    /// How often the runner looks, in seconds.
    pub sweep_s: u64,
}

impl Default for ClaimRules {
    fn default() -> Self {
        ClaimRules { untouched_s: 1800, no_plan_s: 7200, sweep_s: 60 }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CargoRules {
    /// The lane every compile runs in, one at a time (one target folder).
    pub lane: String,
    /// Cargo's target folder, from the root.
    pub target_dir: String,
    /// One `cargo check` of the crates holding others' changed files before
    /// a build, once a state of those files.
    pub check_before_build: bool,
    pub check_jobs: u32,
    pub check_nice: i32,
    /// Folder names whose files are read at run time, never compiled.
    pub runtime_dirs: Vec<String>,
    /// Paths every run reads at run time, whatever its crates.
    pub shared_runtime: Vec<String>,
}

impl Default for CargoRules {
    fn default() -> Self {
        CargoRules {
            lane: "build".into(),
            target_dir: "target".into(),
            check_before_build: false,
            check_jobs: 2,
            check_nice: 10,
            runtime_dirs: vec!["data".into(), "assets".into()],
            shared_runtime: Vec::new(),
        }
    }
}

/// Heavy programs started outside the queue, listed on the board.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OutsideRules {
    /// Program names (the executable's file name).
    pub programs: Vec<String>,
    /// A command line containing one of these is not counted.
    pub ignore: Vec<String>,
    /// A command line carrying one of these flags is the owner's own.
    pub owner_flags: Vec<String>,
}

/// An on/off choice of the owner's that jobs read (`{PREFIX}_SWITCH_NAME`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Switch {
    /// What turning it on lets jobs do, for the board and the owner's dialog.
    pub about: String,
}

/// What a kind takes when it does not say.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Defaults {
    pub lane: String,
    pub priority: i32,
    pub timeout_s: u64,
    pub estimate_s: u64,
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults { lane: "main".into(), priority: 0, timeout_s: 3600, estimate_s: 60 }
    }
}

static TARGET: OnceLock<String> = OnceLock::new();

/// Cargo's target folder from the root (`target` unless the config says).
pub fn target_dir() -> &'static str {
    TARGET.get().map_or("target", String::as_str)
}

/// The rules with no config file: one lane, and a `run` kind that queues any
/// command line.
pub const DEFAULTS: &str = r#"
[kinds.run]
about = "any command line: run PROGRAM [ARGS]"
mode = "script"
command = ["{args}"]
"#;

impl Rules {
    pub fn defaults() -> Result<Rules, String> {
        Rules::parse(DEFAULTS, "the built-in defaults")
    }

    /// The rules in `text`; a fault is said as `{origin}:{line}: {key}:
    /// {what}`, with the line as written.
    pub fn parse(text: &str, origin: &str) -> Result<Rules, String> {
        let mut rules: Rules = toml::from_str(text).map_err(|e| locate::toml_error(origin, text, &e))?;
        rules.fill();
        rules.validate().map_err(|e| locate::check_error(origin, text, &e))?;
        if let Some(c) = &rules.cargo {
            let _ = TARGET.set(c.target_dir.clone());
        }
        Ok(rules)
    }

    pub fn load(path: &Path) -> Result<Rules, String> {
        let text = std::fs::read_to_string(path).map_err(|e| crate::store::describe("read the config", path, &e))?;
        Rules::parse(&text, &path.display().to_string())
    }

    /// An extension's settings as its own type (`[extensions.NAME]`).
    pub fn extension<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<T, String> {
        let table = self.extensions.get(name).cloned().unwrap_or_default();
        table.try_into().map_err(|e| format!("extensions.{name}: {e}"))
    }

    pub fn kind(&self, name: &str) -> Result<&Kind, String> {
        self.kinds.get(name).ok_or_else(|| {
            format!("no job kind {name:?}; kinds: {}", self.kinds.keys().cloned().collect::<Vec<_>>().join(", "))
        })
    }

    /// The limits a kind's jobs follow: `[limits]` with its own over them.
    pub fn limits_for(&self, kind: &str) -> crate::limits::LimitRules {
        self.limits.with(self.kinds.get(kind).and_then(|k| k.limits.as_ref()))
    }

    /// Every binary the kinds name, their own and those handlers read.
    pub fn binaries(&self) -> impl Iterator<Item = &Binary> {
        self.kinds.values().flat_map(|k| k.binary.iter().chain(&k.also_binaries))
    }

    /// The lane builds run in: the cargo lane, else none.
    pub fn build_lane(&self) -> &str {
        self.cargo.as_ref().map_or("", |c| c.lane.as_str())
    }

    /// The lanes, in order.
    pub fn lane_names(&self) -> Vec<String> {
        self.lanes.keys().cloned().collect()
    }

    /// Whether a hold stops this lane.
    pub fn held_lane(&self, lane: &str) -> bool {
        self.hold.lanes.is_empty() || self.hold.lanes.iter().any(|l| l == lane)
    }

    fn fill(&mut self) {
        let d = self.defaults.clone();
        let mut named: Vec<String> = Vec::new();
        for k in self.kinds.values_mut() {
            let lane = match k.mode {
                Mode::Cargo => self.cargo.as_ref().map(|c| c.lane.clone()),
                _ => None,
            };
            k.lane = lane.or(k.lane.take()).or_else(|| Some(d.lane.clone()));
            k.priority.get_or_insert(d.priority);
            k.timeout_s.get_or_insert(d.timeout_s);
            k.estimate_s.get_or_insert(d.estimate_s);
            named.extend(k.lane.clone());
        }
        named.extend(self.cargo.as_ref().map(|c| c.lane.clone()));
        if self.lanes.is_empty() {
            self.lanes = named.into_iter().map(|l| (l, Lane::default())).collect();
        }
    }

    fn validate(&self) -> Result<(), String> {
        let lanes = self.lane_names().join(", ");
        for lane in &self.hold.lanes {
            if !self.lanes.contains_key(lane) {
                return Err(format!("hold.lanes: no lane {lane:?} (lanes: {lanes})"));
            }
        }
        if let Some(c) = &self.cargo {
            match self.lanes.get(&c.lane) {
                None => return Err(format!("cargo.lane: no lane {:?} (lanes: {lanes})", c.lane)),
                Some(l) if l.slots != 1 => {
                    return Err(format!("lanes.{}: the cargo lane runs one thing at a time (slots = 1)", c.lane))
                }
                _ => {}
            }
        }
        for (name, k) in &self.kinds {
            let cargo = self.cargo.is_some();
            let fault = match k.mode {
                Mode::Cargo | Mode::Binary if !cargo => Some("modes cargo and binary want a [cargo] section"),
                Mode::Cargo if !matches!(k.cargo.as_deref(), Some("test" | "check" | "build")) => {
                    Some("mode cargo wants cargo = \"test\", \"check\" or \"build\"")
                }
                Mode::Binary if k.binary.is_none() => Some("mode binary wants a [kinds.NAME.binary]"),
                Mode::Custom if k.handler.is_none() => Some("mode custom wants a handler"),
                Mode::Custom | Mode::Script if k.binary.is_some() && !cargo => Some("a binary wants a [cargo] section"),
                Mode::Script if k.command.is_empty() => Some("mode script wants a command"),
                _ if !k.prebuild.is_empty() && (k.mode != Mode::Script || !cargo) => {
                    Some("prebuild is for mode script, with a [cargo] section")
                }
                _ if !k.prebuild.is_empty() && k.packages.is_empty() => Some("prebuild builds `packages`: name them"),
                _ if k
                    .prebuild
                    .iter()
                    .any(|a| a == "-p" || a.starts_with("--package") || a.starts_with("--message-format")) =>
                {
                    Some("prebuild takes no -p or --message-format: the queue adds them")
                }
                _ if k.batchable && k.mode != Mode::Cargo => Some("only mode cargo merges (batchable)"),
                _ if k.batch.is_some() && k.mode != Mode::Binary => Some("only mode binary runs asks together (batch)"),
                _ if k.batch.as_ref().is_some_and(|b| b.max < 2) => Some("batch.max below 2 runs nothing together"),
                _ => None,
            };
            if let Some(f) = fault {
                return Err(format!("kinds.{name}: {f}"));
            }
            if !self.lanes.contains_key(k.lane()) {
                return Err(format!("kinds.{name}: no lane {:?} (lanes: {lanes})", k.lane()));
            }
            self.limits_for(name).validate(&format!("kinds.{name}.limits"))?;
            crate::needs::Needs::parse(&k.default_needs).map_err(|e| format!("kinds.{name}.default_needs: {e}"))?;
            if let Some(n) = &k.binary_needs {
                crate::needs::Needs::parse(n).map_err(|e| format!("kinds.{name}.binary_needs: {e}"))?;
            }
        }
        if let Some(bad) = self.switches.keys().find(|n| !crate::switch::valid_name(n)) {
            return Err(format!("switches.{bad}: a switch's name is lowercase letters, digits and _"));
        }
        self.limits.validate("limits")?;
        for (name, l) in &self.lanes {
            if l.slots == 0 {
                return Err(format!("lanes.{name}: slots 0 runs nothing"));
            }
        }
        crate::resources::validate(self)?;
        self.owner.validate()
    }
}
