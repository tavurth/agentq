//! Running one command: its whole output to a log, its exit as it was.
//! Behind a trait so the tests drive the runner with no cargo.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    Timeout(u64),
    Cancelled,
    /// Stopped by the runner past its limits: the line it says.
    Stopped(String),
    /// It never started: why.
    NotRun(String),
}

impl Exit {
    /// Exit code 0, and only that.
    pub fn passed(&self) -> bool {
        *self == Exit::Code(0)
    }

    /// The process's exit code, when it ran to one.
    pub fn code(&self) -> Option<i32> {
        match self {
            Exit::Code(c) => Some(*c),
            _ => None,
        }
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Exit::Code(c) => write!(f, "{c}"),
            Exit::Signal(s) => write!(f, "signal {s}"),
            Exit::Timeout(s) => write!(f, "timeout after {s} s (killed)"),
            Exit::Cancelled => write!(f, "cancelled"),
            Exit::Stopped(why) => write!(f, "{why}"),
            Exit::NotRun(why) => write!(f, "not run: {why}"),
        }
    }
}

/// One command to run.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub timeout_s: u64,
    /// Both streams are appended here unless `stdout` takes the first.
    pub log: PathBuf,
    /// Standard output kept apart (cargo's JSON messages).
    pub stdout: Option<PathBuf>,
    /// Killed once every one of these files exists (each requester's cancel).
    pub cancel_when: Vec<PathBuf>,
    /// Stopped once any of these exists (the runner's stop past a job's
    /// limits); the file's line is the exit.
    pub stop_when: Vec<PathBuf>,
}

impl RunSpec {
    /// The command line as one string, for logs and the board.
    pub fn line(&self) -> String {
        std::iter::once(self.program.clone()).chain(self.args.iter().cloned()).collect::<Vec<_>>().join(" ")
    }
}

pub trait Exec: Send + Sync {
    /// Runs the spec until it ends or is stopped; how it ended.
    fn run(&self, spec: &RunSpec) -> Exit;
    /// Optional watchdog callback, shared by every active command.
    fn observe(&self) {}
    fn completed(&self, _job: &crate::job::Job, _rules: &crate::config::Rules) {}
}

/// Runs the command for real, in its own process group so a timeout or a
/// cancel ends everything it started.
pub struct RealExec;

fn cancelled(spec: &RunSpec) -> bool {
    !spec.cancel_when.is_empty() && spec.cancel_when.iter().all(|p| p.exists())
}

impl Exec for RealExec {
    fn run(&self, spec: &RunSpec) -> Exit {
        Self::observed(spec, |_| {}, |_, _| {})
    }
}

impl RealExec {
    pub(crate) fn observed(spec: &RunSpec, started: impl FnOnce(i32), measured: impl FnOnce(f64, u64)) -> Exit {
        if cancelled(spec) {
            return Exit::Cancelled;
        }
        let log = match OpenOptions::new().create(true).append(true).open(&spec.log) {
            Ok(f) => f,
            Err(e) => return Exit::NotRun(format!("cannot open {}: {e}", spec.log.display())),
        };
        let out = match &spec.stdout {
            Some(p) => File::create(p),
            None => log.try_clone(),
        };
        let (Ok(out), Ok(err)) = (out, log.try_clone()) else {
            return Exit::NotRun("cannot open the output files".into());
        };
        let mut child = match Command::new(&spec.program)
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .process_group(0)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return Exit::NotRun(format!("cannot start {}: {e}", spec.program)),
        };
        let start = Instant::now();
        let pid = child.id() as i32;
        started(pid);
        loop {
            // Reap this child only. Process-wide RUSAGE_CHILDREN would mix concurrent lanes.
            let mut status = 0;
            // SAFETY: wait4 fills the status and usage for this live child on success.
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            let result = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
            if result == pid {
                let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
                let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
                measured(
                    seconds(usage.ru_utime) + seconds(usage.ru_stime),
                    (usage.ru_maxrss as u64).saturating_mul(unit),
                );
                let status = std::process::ExitStatus::from_raw(status);

                return match (status.code(), status.signal()) {
                    (Some(c), _) => Exit::Code(c),
                    (None, Some(s)) => Exit::Signal(s),
                    (None, None) => Exit::NotRun("no exit status".into()),
                };
            }
            if result < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Exit::NotRun(format!("lost the child: {e}"));
            }
            let cancelled = cancelled(spec);
            if let Some(why) = spec.stop_when.iter().find_map(|p| crate::limits::stop_asked(p)) {
                end_group(pid, &mut child, Duration::from_secs(5));
                return Exit::Stopped(why);
            }
            let timed_out = spec.timeout_s > 0 && start.elapsed() > Duration::from_secs(spec.timeout_s);
            if cancelled || timed_out {
                let held = cancelled && spec.cancel_when.iter().any(|p| std::fs::read(p).is_ok_and(|v| v == b"hold"));
                end_group(pid, &mut child, if held { Duration::from_millis(300) } else { Duration::from_secs(5) });
                return if cancelled { Exit::Cancelled } else { Exit::Timeout(spec.timeout_s) };
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Allow the leader to clean up, then kill any remaining group members.
fn end_group(pid: i32, child: &mut std::process::Child, grace: Duration) {
    // SAFETY: a signal to a process group this process made.
    unsafe { libc::kill(-pid, libc::SIGTERM) };
    let until = Instant::now() + grace;
    while Instant::now() < until {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // SAFETY: as above.
    unsafe { libc::kill(-pid, libc::SIGKILL) };
    let _ = child.wait();
}

/// Whether a process is alive.
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}
