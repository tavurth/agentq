//! An owner-side dialog service. Only a short description crosses into
//! the desktop account. The queue retains the request and its replay.
use super::approver::{self, Approver, Verdict};
use super::prompt::{sanitize, Prompt};
use serde::Deserialize;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub uid: u32,
    pub socket: PathBuf,
}

pub(crate) fn peer(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the live socket and output buffer have the stated sizes.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if len as usize != size_of::<libc::ucred>() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: getsockopt filled the complete credential structure.
        Ok(unsafe { cred.assume_init() }.uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: both outputs are writable and the socket remains open.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid)
    }
}

impl Session {
    fn request(&self, prompt: &Prompt, timeout: Duration) -> io::Result<Verdict> {
        let mut stream = UnixStream::connect(&self.socket)?;
        if peer(&stream)? != self.uid {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        stream.set_write_timeout(Some(timeout))?;
        stream.set_read_timeout(Some(timeout))?;
        let reason = prompt.reason();
        stream.write_all(&(reason.len() as u16).to_be_bytes())?;
        stream.write_all(reason.as_bytes())?;
        let mut answer = [0];
        stream.read_exact(&mut answer)?;
        Ok(match answer[0] {
            b'y' => Verdict::Approved,
            b'n' => Verdict::Refused("owner declined".into()),
            b't' => Verdict::TimedOut,
            _ => Verdict::Unavailable("owner session could not ask".into()),
        })
    }
}

impl Approver for Session {
    fn name(&self) -> &str {
        "owner session"
    }
    fn presence(&self) -> bool {
        true
    }
    fn available(&self) -> bool {
        fs::symlink_metadata(&self.socket).is_ok_and(|m| m.file_type().is_socket() && m.uid() == self.uid)
    }
    fn approve(&self, prompt: &Prompt, timeout: Duration) -> Verdict {
        match self.request(prompt, timeout) {
            Ok(v) => v,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Verdict::TimedOut,
            Err(e) => Verdict::Unavailable(format!("owner session at {}: {e}", self.socket.display())),
        }
    }
}

fn handle(mut stream: UnixStream, allowed: &[u32], backend: &dyn Approver) -> io::Result<()> {
    let uid = peer(&stream)?;
    if !allowed.contains(&uid) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut size = [0; 2];
    stream.read_exact(&mut size)?;
    let len = u16::from_be_bytes(size) as usize;
    if !(1..=360).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    if text != sanitize(text, 90) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let prompt = Prompt {
        command: "agentq".into(),
        agent: Some(format!("uid {uid}")),
        facts: text.into(),
        origin: "local socket".into(),
        words: None,
    };
    eprintln!("{}", prompt.text());
    let reply = match backend.approve(&prompt, Duration::from_secs(60)) {
        Verdict::Approved => b'y',
        Verdict::Refused(_) => b'n',
        Verdict::TimedOut => b't',
        Verdict::Unavailable(_) => b'u',
    };
    stream.write_all(&[reply])
}

const USAGE: &str = "agentq owner-session --socket /absolute/path --allow-uid UID [--allow-uid UID ...]";

pub fn run(args: &[String]) -> Result<(), String> {
    if args == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    let mut socket = PathBuf::new();
    let mut allowed = Vec::new();
    for pair in args.chunks(2) {
        match pair {
            [flag, value] if flag == "--socket" && socket.as_os_str().is_empty() => socket = value.into(),
            [flag, value] if flag == "--allow-uid" => allowed.push(value.parse().map_err(|_| USAGE)?),
            _ => return Err(USAGE.into()),
        }
    }
    if allowed.is_empty() || !socket.is_absolute() {
        return Err(USAGE.into());
    }
    let backend = approver::named("auto")?;
    if !backend.presence() || !backend.available() {
        return Err("start in a desktop session with Touch ID or polkit available".into());
    }
    let dir = fs::symlink_metadata(socket.parent().ok_or(USAGE)?).map_err(|e| e.to_string())?;
    // SAFETY: geteuid has no preconditions.
    if !dir.is_dir() || dir.uid() != unsafe { libc::geteuid() } || dir.mode() & 0o022 != 0 {
        return Err("socket directory must be owned by you and writable only by you".into());
    }
    let listener = UnixListener::bind(&socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o660)).map_err(|e| e.to_string())?;
    eprintln!("Listening on {} for UIDs {allowed:?}", socket.display());
    for stream in listener.incoming() {
        if let Err(e) = handle(stream.map_err(|e| e.to_string())?, &allowed, backend.as_ref()) {
            eprintln!("owner session: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owner::OwnerRules;
    struct Dialog(Verdict);
    impl Approver for Dialog {
        fn name(&self) -> &str {
            "test"
        }
        fn presence(&self) -> bool {
            true
        }
        fn available(&self) -> bool {
            true
        }
        fn approve(&self, p: &Prompt, _: Duration) -> Verdict {
            assert_eq!(p.agent, Some(format!("uid {}", uid())));
            assert_eq!(p.facts, "worker asks: priority");
            assert!(p.words.is_none());
            self.0.clone()
        }
    }
    fn uid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }
    fn prompt() -> Prompt {
        Prompt {
            command: "queue".into(),
            agent: Some("worker".into()),
            facts: "priority".into(),
            origin: "terminal".into(),
            words: Some("private".into()),
        }
    }

    #[test]
    fn round_trip_checks_both_accounts() {
        let socket = PathBuf::from(format!("/tmp/agentq-test-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&socket).unwrap();
        let mut client = Session { uid: uid(), socket };
        assert!(client.available());
        let ask = |client: &Session, allowed: u32, verdict: Verdict| {
            std::thread::scope(|scope| {
                let server = scope.spawn(|| handle(listener.accept().unwrap().0, &[allowed], &Dialog(verdict)));
                let answer = client.approve(&prompt(), Duration::from_secs(2));
                (answer, server.join().unwrap())
            })
        };
        let (answer, result) = ask(&client, uid(), Verdict::Approved);
        result.unwrap();
        assert_eq!(answer, Verdict::Approved);
        assert!(matches!(ask(&client, uid(), Verdict::Refused("no".into())).0, Verdict::Refused(_)));
        assert_eq!(ask(&client, uid(), Verdict::TimedOut).0, Verdict::TimedOut);
        let (answer, result) = ask(&client, uid() ^ 1, Verdict::Approved);
        assert!(result.is_err() && matches!(answer, Verdict::Unavailable(_)));
        client.uid ^= 1;
        assert!(!client.available());
        let (answer, result) = ask(&client, uid(), Verdict::Approved);
        assert!(result.is_err() && matches!(answer, Verdict::Unavailable(_)));
        fs::remove_file(client.socket).unwrap();
    }

    #[test]
    fn malformed_requests_never_prompt() {
        for bytes in [b"\x00\x02a\n".as_slice(), b"\xff\xff", b"\x00\x01\xff", b"\x00\x00"] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(bytes).unwrap();
            assert!(handle(server, &[uid()], &Dialog(Verdict::Approved)).is_err());
        }
    }

    #[test]
    fn session_requires_absolute_path_and_exclusive_backend() {
        let mut rules: OwnerRules = toml::from_str("session = { uid = 42, socket = 'relative' }").unwrap();
        assert!(rules.validate().is_err());
        rules.session.as_mut().unwrap().socket = "/tmp/example.sock".into();
        assert_eq!(rules.backend().unwrap().name(), "owner session");
        rules.approver = "tty".into();
        assert!(rules.validate().is_err());
    }
}
