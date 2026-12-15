//! Who can approve a gated command, and how: Touch ID or the login
//! password (macOS), a polkit agent (Linux), `sudo`'s password, or a code
//! typed back at the controlling terminal. Only an approver that needs the
//! physical owner (`presence`) may approve an agent's request; the terminal
//! code never does.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::prompt::Prompt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    Refused(String),
    /// No answer in time.
    TimedOut,
    /// This approver cannot ask here (no terminal, no session): why.
    Unavailable(String),
}

pub trait Approver: Send + Sync {
    fn name(&self) -> &str;
    /// Approving needs the owner's body (a finger, a password typed into
    /// the system's own dialog), not merely a process of the owner's user.
    fn presence(&self) -> bool;
    /// Whether it can ask now.
    fn available(&self) -> bool;
    fn approve(&self, prompt: &Prompt, timeout: Duration) -> Verdict;
}

/// A code printed on the controlling terminal and typed back there. Agents
/// have no controlling terminal; one could make a pseudo-terminal of its
/// own, so this never approves an agent's request.
pub struct Tty;

impl Approver for Tty {
    fn name(&self) -> &str {
        "terminal code"
    }

    fn presence(&self) -> bool {
        false
    }

    fn available(&self) -> bool {
        OpenOptions::new().read(true).write(true).open("/dev/tty").is_ok()
    }

    fn approve(&self, prompt: &Prompt, _timeout: Duration) -> Verdict {
        if prompt.agent.is_some() {
            return Verdict::Refused("a terminal code never approves an agent's request".into());
        }
        let code = code();
        let ask = format!("{}\ntype {code} to approve: ", prompt.text());
        match ask_tty(&ask) {
            None => Verdict::Unavailable("no controlling terminal".into()),
            Some(answer) if answer == code => Verdict::Approved,
            Some(answer) => Verdict::Refused(format!("not approved (typed {answer:?}, wanted {code})")),
        }
    }
}

/// The answer typed to `prompt` at the controlling terminal, never stdin
/// (a pipe from an agent must not answer).
fn ask_tty(prompt: &str) -> Option<String> {
    let tty = OpenOptions::new().read(true).write(true).open("/dev/tty").ok()?;
    let mut w = tty.try_clone().ok()?;
    w.write_all(prompt.as_bytes()).ok()?;
    w.flush().ok()?;
    let mut line = String::new();
    BufReader::new(tty).read_line(&mut line).ok()?;
    Some(line.trim().to_string())
}

/// A code to type back, different each time.
fn code() -> String {
    let nanos =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let mixed = (nanos ^ std::process::id().rotate_left(16)).wrapping_mul(2_654_435_761);
    format!("{:04}", mixed % 10_000)
}

/// Linux: `pkexec` runs `true` (which does nothing) once a polkit agent has
/// had an administrator authenticate; the request rides in the command line
/// the dialog's details show.
pub struct Polkit;

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

fn graphical() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|v| std::env::var_os(v).is_some_and(|x| !x.is_empty()))
}

fn true_path() -> &'static str {
    ["/usr/bin/true", "/bin/true"].into_iter().find(|p| std::path::Path::new(p).exists()).unwrap_or("true")
}

impl Approver for Polkit {
    fn name(&self) -> &str {
        "polkit"
    }

    fn presence(&self) -> bool {
        true
    }

    fn available(&self) -> bool {
        on_path("pkexec") && graphical()
    }

    fn approve(&self, prompt: &Prompt, timeout: Duration) -> Verdict {
        if !on_path("pkexec") {
            return Verdict::Unavailable("pkexec is not installed".into());
        }
        eprintln!("{}\n(asking polkit: the dialog's details carry this request)", prompt.text());
        let child = Command::new("pkexec").arg(true_path()).arg(prompt.line()).stdin(Stdio::null()).spawn();
        let Ok(child) = child else {
            return Verdict::Unavailable("pkexec did not start".into());
        };
        match wait_for(child, timeout) {
            None => Verdict::TimedOut,
            Some(0) => Verdict::Approved,
            // pkexec: 126 the dialog was dismissed; 127 not authorized, or no agent to ask.
            Some(126) => Verdict::Refused("the polkit dialog was dismissed".into()),
            Some(127) => {
                Verdict::Unavailable("polkit did not authorize (no agent to ask, or authentication failed)".into())
            }
            Some(c) => Verdict::Refused(format!("polkit did not authorize (exit {c})")),
        }
    }
}

/// `sudo -k` then `sudo -v`: the password typed at the owner's terminal.
/// Not presence: a sudoers `NOPASSWD` rule would pass it with nobody there.
pub struct Sudo;

impl Approver for Sudo {
    fn name(&self) -> &str {
        "sudo password"
    }

    fn presence(&self) -> bool {
        false
    }

    fn available(&self) -> bool {
        on_path("sudo") && Tty.available()
    }

    fn approve(&self, prompt: &Prompt, timeout: Duration) -> Verdict {
        if prompt.agent.is_some() {
            return Verdict::Refused("sudo at a terminal never approves an agent's request".into());
        }
        if !self.available() {
            return Verdict::Unavailable("no sudo or no controlling terminal".into());
        }
        eprintln!("{}", prompt.text());
        let _ = Command::new("sudo").arg("-k").status();
        let child = Command::new("sudo").args(["-v", "-p", "password for %u to approve: "]).spawn();
        let Ok(child) = child else {
            return Verdict::Unavailable("sudo did not start".into());
        };
        match wait_for(child, timeout) {
            None => Verdict::TimedOut,
            Some(0) => Verdict::Approved,
            Some(c) => Verdict::Refused(format!("sudo did not authenticate (exit {c})")),
        }
    }
}

/// Approves nothing: every gated command is refused.
pub struct Nobody;

impl Approver for Nobody {
    fn name(&self) -> &str {
        "nobody"
    }

    fn presence(&self) -> bool {
        false
    }

    fn available(&self) -> bool {
        false
    }

    fn approve(&self, _prompt: &Prompt, _timeout: Duration) -> Verdict {
        Verdict::Refused("the config's owner.approver is none: nothing gated is approved".into())
    }
}

/// The child's exit code, or none when it outlived `timeout` (then killed).
fn wait_for(mut child: std::process::Child, timeout: Duration) -> Option<i32> {
    let start = std::time::Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status.code().unwrap_or(-1));
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The approver the config names; `auto` is Touch ID on macOS, polkit
/// where `pkexec` is installed, else the terminal code.
pub fn named(name: &str) -> Result<Box<dyn Approver>, String> {
    match name {
        "auto" if cfg!(target_os = "macos") => named("touch-id"),
        "auto" if on_path("pkexec") => Ok(Box::new(Polkit)),
        "auto" | "tty" => Ok(Box::new(Tty)),
        "touch-id" => touch_id(),
        "polkit" => Ok(Box::new(Polkit)),
        "sudo" => Ok(Box::new(Sudo)),
        "none" => Ok(Box::new(Nobody)),
        other => Err(format!("owner.approver: no approver {other:?} (auto, touch-id, polkit, sudo, tty, none)")),
    }
}

#[cfg(target_os = "macos")]
fn touch_id() -> Result<Box<dyn Approver>, String> {
    Ok(Box::new(super::touch_id::TouchId))
}

#[cfg(not(target_os = "macos"))]
fn touch_id() -> Result<Box<dyn Approver>, String> {
    Err("owner.approver: touch-id is macOS only".into())
}
