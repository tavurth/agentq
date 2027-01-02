//! Connect before opening storage. Retry connecting during handoff, never
//! resend a command after writing any of it to the runner.

use super::*;
use crate::config::Rules;
use crate::names::{env, env_var};
use crate::owner::session::peer;
use crate::store::Store;
use std::time::Instant;

// An old JSON worker ignores dependency and reservation fields.
pub(crate) fn require_current_worker(state: &Path) -> Result<(), String> {
    if crate::runner::running(&Store::at(state)).is_none() {
        return Ok(());
    }
    let state = state.canonicalize().map_err(|e| e.to_string())?;
    let owner = queue_owner(&state).map_err(|e| e.to_string())?;
    if connect(&endpoint(&state, owner), owner)?.is_none() {
        return Err("upgrade the running worker before using workflows, resource limits or yield".into());
    }
    Ok(())
}

fn connect(path: &Path, owner: u32) -> Result<Option<UnixStream>, String> {
    let stream = match UnixStream::connect(path) {
        Ok(stream) => stream,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => return Ok(None),
        Err(e) => return Err(format!("connect to {}: {e}", path.display())),
    };
    if peer(&stream).map_err(|e| format!("verify the runner's account: {e}"))? != owner {
        return Err(format!("{} is not served by queue owner uid {owner}", path.display()));
    }
    Ok(Some(stream))
}

fn exchange(
    mut stream: UnixStream,
    request: &Request,
    timeout: Duration,
    path: &Path,
    owner: u32,
) -> Result<Reply, String> {
    let bytes = serde_json::to_vec(request).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_REQUEST {
        return Err("agentq command exceeds the control request limit of 1 MiB".into());
    }
    stream.set_write_timeout(Some(IO_TIMEOUT)).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    let uncertain = |e| format!("runner connection lost ({e}). Check the board before retrying");
    send(&mut stream, &bytes).map_err(uncertain)?;
    let mut read = || -> Result<Reply, String> {
        let data = receive(&mut stream, u32::MAX as usize).map_err(uncertain)?;
        serde_json::from_slice(&data).map_err(|e| format!("invalid control response: {e}"))
    };
    let response = read()?;
    if request.check_key.is_some()
        && let Ok((tip, -127)) = &response
    {
        eprintln!("{tip}");
        return read();
    }
    // Older workers reject this optional field before dispatch. Only
    // retry that explicit rejection, never an ambiguous transport error.
    if request.check_key.is_some() && matches!(&response, Err(e) if e.starts_with("unknown field `check_key`")) {
        let socket = connect(path, owner)?.ok_or("worker stopped")?;
        let mut legacy = request.clone();
        legacy.check_key = None;
        return exchange(socket, &legacy, timeout, path, owner);
    }
    Ok(response)
}

pub(crate) fn forward(
    state: &Path,
    root: &Path,
    rules: &Rules,
    command: &str,
    args: &[String],
) -> Result<Option<Reply>, String> {
    let control = &rules.control;
    let database = control.database == Database::Redb;
    // Keep diagnostics for configuration and directory errors in Store::open.
    if !state.is_dir() {
        if !database || command == "stop" {
            return Ok(None);
        }
        std::fs::create_dir_all(state).map_err(|e| format!("create {}: {e}", state.display()))?;
    }
    let state = std::fs::canonicalize(state).map_err(|e| format!("resolve {}: {e}", state.display()))?;
    let owner = queue_owner(&state).map_err(|e| format!("inspect {}: {e}", state.display()))?;
    let local = owner == uid();
    // A legacy JSON queue may already authorize access by filesystem ACL.
    // Once socket roles are configured, never fall back for other users.
    if !local && !database && !control.shared() {
        return Ok(None);
    }
    // Preserve the caller's own terminal for file-mode approval prompts.
    if local
        && command != "stop"
        && !database
        && (matches!(command, "approve" | "refuse")
            || rules.owner.gated.iter().any(|k| k.split_whitespace().next() == Some(command)))
    {
        return Ok(None);
    }
    let path = endpoint(&state, owner);
    let mut stream = connect(&path, owner)?;
    if stream.is_none() {
        if !local {
            return Err(format!("no runner at {}. Start it as uid {owner}", path.display()));
        }
        if command == "stop" || !database || std::env::var_os(env_var("NO_AUTOSTART")).is_some() {
            return Ok(None);
        }
        let launcher = Store::at(&state);
        crate::cli::ensure_runner(&launcher, root);
        let until = Instant::now() + Duration::from_secs(8);
        while stream.is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(25));
            stream = connect(&path, owner)?;
        }
    }
    let stream = stream.ok_or_else(|| {
        format!(
            "no runner answered at {}. Check {} and migrate existing JSON state before enabling redb",
            path.display(),
            state.join("runner.log").display()
        )
    })?;
    let request = Request {
        version: PROTOCOL,
        config: crate::app::CONFIG_HASH.get().cloned(),
        root: root.into(),
        database: control.database.clone(),
        command: command.into(),
        args: args.to_vec(),
        agent: env("AGENT"),
        check_key: reminder::key(command, args),
    };
    let timeout = Duration::from_secs(rules.owner.prompt_timeout_s.saturating_add(60));
    // The server does not keep a connection or thread across an indefinite
    // wait. Only read-only timeout responses can be repeated.
    if command != "wait" {
        let answer = exchange(stream, &request, timeout, &path, owner)?;
        if command == "stop" && answer.is_ok() {
            let until = Instant::now() + IO_TIMEOUT;
            let store = Store::at(&state);
            while crate::runner::running(&store).is_some() {
                if Instant::now() >= until {
                    return Err("runner is still stopping. Check the board".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        return Ok(Some(answer));
    }
    let mut request = request;
    let limit = crate::cli::take_flag(&mut request.args, "--timeout")
        .map(|s| s.parse::<f64>())
        .transpose()
        .map_err(|e| e.to_string())?;
    if limit.is_some_and(|s| !s.is_finite()) {
        return Err("wait timeout must be finite".into());
    }
    let progress = request.args.iter().any(|arg| arg == "--progress");
    request.args.retain(|arg| arg != "--progress");
    let mut tickets = crate::cli::multi::Tickets::parse(std::mem::take(&mut request.args))?;
    // Older runners silently ignore extra arguments to wait. Use a distinct wire command.
    let multi = tickets.pending.len() > 1;
    if multi {
        request.command = "wait-many".into();
    }
    let mut token = String::new();
    let started = Instant::now();
    let mut stream = stream;
    loop {
        request.args.clone_from(&tickets.pending);
        let left = limit.map(|s| s - started.elapsed().as_secs_f64()).unwrap_or(5.0);
        if progress && (token.is_empty() || left > 0.) {
            request.args.extend(["--progress-token".into(), token.clone()]);
        }
        request.args.extend(["--timeout".into(), left.clamp(0.0, 5.0).to_string()]);
        let inode = path.symlink_metadata().ok().map(|m| m.ino());
        let answer = exchange(stream, &request, timeout, &path, owner)?;
        request.check_key = None;
        match answer {
            Ok((data, -123)) if multi => {
                let (ticket, text, code): (String, String, i32) =
                    serde_json::from_str(&data).map_err(|e| e.to_string())?;
                if let Some(result) = tickets.accept(&ticket, text, code)? {
                    return Ok(Some(Ok(result)));
                }
            }
            Ok((_, code)) if multi && code >= 0 => return Err("upgrade the runner for multi-ticket waits".into()),
            Ok((line, -126)) if progress => {
                token = blake3::hash(line.as_bytes()).to_hex().to_string();
                eprintln!("{line}");
            }
            Ok((_, -125)) => {
                // A graceful replacement must close the old socket before
                // the new runner can acquire the queue. Do not autostart a
                // worker that the owner explicitly stopped.
                let budget = limit.map(|s| (s - started.elapsed().as_secs_f64()).clamp(0.0, 5.0)).unwrap_or(5.0);
                let until = Instant::now() + Duration::from_secs_f64(budget);
                while Instant::now() < until {
                    if path.symlink_metadata().is_ok_and(|m| Some(m.ino()) != inode) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            Ok((text, -124)) if limit.is_some() && left <= 5.0 => return Ok(Some(Ok((text, 124)))),
            Ok((_, -124)) => (),
            _ => return Ok(Some(answer)),
        }

        stream = connect(&path, owner)?.ok_or("runner stopped while waiting, repeat the wait")?;
    }
}
