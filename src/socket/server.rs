//! Authorize before parsing commands. A bounded number of independent
//! requests keeps a slow reader or owner prompt from serializing the queue.

use super::*;
use crate::app::{dispatch, Env};
use crate::owner::session::peer;
use crate::runner::Runner;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

pub(crate) struct Server {
    path: PathBuf,
    listener: UnixListener,
    shutdown: (UnixStream, UnixStream),
    active: AtomicUsize,
    pub wake: Wake,
    reminders: reminder::Reminders,
}

impl Server {
    /// Called only by the runner holding the exclusive runner lock.
    pub fn bind(r: &Runner) -> Result<Self, String> {
        let state = r.store.root.canonicalize().map_err(|e| e.to_string())?;
        if queue_owner(&state).map_err(|e| e.to_string())? != uid() {
            return Err("only the queue directory owner can start its runner".into());
        }
        let path = endpoint(&state, uid());
        if let Ok(meta) = path.symlink_metadata() {
            if !meta.file_type().is_socket() || meta.uid() != uid() {
                return Err(format!("refusing to replace {}: not our socket", path.display()));
            }
            fs::remove_file(&path).map_err(|e| format!("remove stale socket {}: {e}", path.display()))?;
        }
        let listener = UnixListener::bind(&path).map_err(|e| format!("listen on {}: {e}", path.display()))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let shutdown = UnixStream::pair().map_err(|e| e.to_string())?;
        let server = Self {
            path,
            listener,
            shutdown,
            active: AtomicUsize::new(0),
            wake: Wake::default(),
            reminders: Default::default(),
        };
        // DAC permits connecting only. Both endpoints verify peer credentials
        // and the runner checks the account's role before any dispatch.
        let mode = if r.rules.control.shared() { 0o666 } else { 0o600 };
        fs::set_permissions(&server.path, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
        Ok(server)
    }

    pub fn busy(&self) -> bool {
        self.active.load(Ordering::Acquire) > 0
    }

    pub fn stop(&self) {
        self.wake.signal();
        // A private pair works even if the public socket has been moved.
        let _ = self.shutdown.0.shutdown(std::net::Shutdown::Write);
    }

    pub fn listen(&self, runner: &Runner) {
        let changes = (runner.rules.control.database == Database::Json)
            .then(|| super::changes::Changes::open(&runner.store.path("jobs")).ok())
            .flatten();
        let descriptor = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut fds = [
            descriptor(self.listener.as_raw_fd()),
            descriptor(self.shutdown.1.as_raw_fd()),
            descriptor(changes.as_ref().map_or(-1, |watch| watch.fd())),
        ];
        std::thread::scope(|scope| {
            while !runner.stop.load(Ordering::Acquire) {
                // SAFETY: all non-negative descriptors live at least through
                // the scope and the array has space for all three results.
                if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                if fds[1].revents != 0 {
                    break;
                }
                if fds[2].revents & libc::POLLIN != 0
                    && let Some(watch) = &changes
                {
                    watch.consume();
                    self.wake.signal();
                }
                if fds[2].revents & !libc::POLLIN != 0 {
                    fds[2].fd = -1;
                }
                if fds[0].revents & libc::POLLIN == 0 {
                    continue;
                }
                let Ok((mut stream, _)) = self.listener.accept() else {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let Ok(caller) = peer(&stream) else { continue };
                let control = &runner.rules.control;
                if caller != uid() && !control.owner_uids.contains(&caller) && !control.reader_uids.contains(&caller) {
                    let _ = send_reply(&mut stream, Err(format!("control denied for uid {caller}")));
                    continue;
                }
                if self.active.load(Ordering::Acquire) >= 64 {
                    let _ = send_reply(&mut stream, Err("too many concurrent control requests".into()));
                    continue;
                }
                self.active.fetch_add(1, Ordering::AcqRel);
                scope.spawn(move || {
                    let _active = Active(&self.active);
                    let response = self.handle(runner, caller, &mut stream);
                    let _ = send_reply(&mut stream, response);
                });
            }
        });
    }

    fn handle(&self, runner: &Runner, caller: u32, stream: &mut UnixStream) -> Reply {
        stream.set_read_timeout(Some(IO_TIMEOUT)).map_err(|e| e.to_string())?;
        let bytes = receive(stream, MAX_REQUEST).map_err(|e| e.to_string())?;
        let req: Request = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let control = &runner.rules.control;
        control.authorize(caller, &req)?;
        if req.version != PROTOCOL || req.root != runner.root {
            return Err("runner and client disagree on project or protocol. Check the configuration".into());
        }
        let local_recovery = caller == uid() && matches!(req.command.as_str(), "hold" | "pause" | "doctor" | "stop");
        if !local_recovery
            && (req.database != control.database
                || req.config.as_ref() != crate::app::CONFIG_HASH.get()
                || !same_config())
        {
            return Err(
                "queue configuration changed. As the runner account use pause, then stop and run to reload its rules"
                    .into(),
            );
        }
        if runner.stop.load(Ordering::Acquire) {
            return Err("runner is restarting. Repeat the command".into());
        }
        if let Some(key) = req.check_key
            && self.reminders.due(caller, key, Instant::now())
        {
            let tip = if req.command == "board" {
                "Tip: use agentq wait TICKET instead of repeatedly loading the board."
            } else {
                "Tip: usually one ticket is enough. Resume your wait. For several, use agentq wait t1 t2 --any or --all."
            };
            send_reply(stream, Ok((tip.into(), -127))).map_err(|e| e.to_string())?;
        }
        crate::names::set_caller(req.agent);
        let env = Env { root: &runner.root, rules: &runner.rules, store: &runner.store, exts: &runner.exts };
        let command = req.command.as_str();
        if matches!(command, "wait" | "wait-many") {
            return self.wait(runner, req.args, command == "wait-many");
        }
        if command == "stop" {
            if !req.args.is_empty() || crate::names::env("AGENT").is_some() {
                return Err("only the runner account without an agent identity can stop the runner".into());
            }
            crate::owner::Gate::new(&runner.rules.owner, &runner.store)?.allow(&crate::owner::Ask {
                action: "stop".into(),
                agent: None,
                facts: "stop the queue runner".into(),
                words: None,
                replay: vec!["stop".into()],
            })?;
            let _guard = runner.store.lock()?;
            if runner.store.pending().iter().any(|j| j.status.active()) {
                return Err("jobs are active. Pause or hold the queue before stopping".into());
            }
            runner.stop.store(true, Ordering::Release);
            self.stop();
            return Ok(("runner stopped".into(), 0));
        }
        if command == "prune" {
            runner.prune();
            return Ok(("pruned".into(), 0));
        }
        let result = dispatch(&env, command, req.args, None);
        if !matches!(
            command,
            "board"
                | "watch"
                | "resources"
                | "stats"
                | "replay"
                | "history"
                | "events"
                | "kinds"
                | "group"
                | "result"
                | "log"
                | "why"
                | "where"
                | "doctor"
                | "claims"
                | "notices"
                | "requests"
        ) {
            self.wake.signal();
        }
        result
    }

    fn wait(&self, runner: &Runner, mut args: Vec<String>, multi: bool) -> Reply {
        let seconds = crate::cli::take_flag(&mut args, "--timeout")
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|s| s.is_finite())
            .unwrap_or(5.0)
            .clamp(0.0, 5.0);
        let last = crate::cli::take_flag(&mut args, "--progress-token");
        use crate::cli::multi::{self, Tickets};
        let tickets = Tickets::parse(args)?;
        let until = Instant::now() + Duration::from_secs_f64(seconds);
        loop {
            let seen = self.wake.seen();
            let jobs = tickets.read(&runner.store)?;
            if let Some(job) = Tickets::completed(&jobs) {
                let (text, code) = crate::cli::wait(&runner.store, &job.ticket, Some(0.))?;
                if multi {
                    let data = serde_json::to_string(&(&job.ticket, text, code)).map_err(|e| e.to_string())?;
                    return Ok((data, -123));
                }
                return Ok((text, code));
            }
            if let Some(token) = &last {
                let line = multi::summary(&runner.store, &jobs, &runner.rules);
                if token != blake3::hash(line.as_bytes()).to_hex().as_str() {
                    return Ok((line, -126));
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if runner.stop.load(Ordering::Acquire) {
                return Ok((String::new(), -125));
            }
            if left.is_zero() {
                if multi {
                    return Ok((multi::timed_out(&jobs), -124));
                }
                let job = &jobs[0];
                let ticket = &job.ticket;
                let text = crate::cli::result_text(job, crate::store::now());
                return Ok((
                    format!(
                        "{text}\n(still {} after the wait: {} wait {ticket} again)",
                        job.status.word(),
                        crate::names::cmd()
                    ),
                    -124,
                ));
            }
            self.wake.wait(seen, left.min(Duration::from_millis(500)));
        }
    }
}

fn send_reply(stream: &mut UnixStream, reply: Reply) -> io::Result<()> {
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    send(stream, &serde_json::to_vec(&reply)?)
}

struct Active<'a>(&'a AtomicUsize);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let same = self.path.symlink_metadata().is_ok_and(|m| m.file_type().is_socket() && m.uid() == uid());
        if same {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Recheck the runner's file as well as the client's digest. In particular
/// a removed remote UID must not be able to keep using its former policy
/// by sending requests from an older client.
fn same_config() -> bool {
    let Some(path) = crate::app::RUNNER_CONFIG.get() else { return true };
    std::fs::read(path).is_ok_and(|bytes| {
        crate::app::CONFIG_HASH.get().is_some_and(|old| blake3::hash(&bytes).to_hex().as_str() == old)
    })
}
