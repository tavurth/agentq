//! One local control endpoint per queue. The runner owns state, applies
//! its own rules and authorizes peers using kernel credentials.
mod changes;
mod client;
mod reminder;
mod server;
mod wake;

use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub(crate) use client::{forward, require_current_worker};
pub(crate) use server::Server;
pub(crate) use wake::Wake;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Database {
    #[default]
    Json,
    Redb,
}

#[derive(Default, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Control {
    pub database: Database,
    pub owner_uids: Vec<u32>,
    pub reader_uids: Vec<u32>,
}

impl Control {
    pub(crate) fn open(&self, state: &Path) -> Result<crate::store::Store, String> {
        match self.database {
            Database::Json => crate::store::Store::open(state),
            Database::Redb => crate::store::Store::open_redb(state),
        }
    }

    pub(crate) fn shared(&self) -> bool {
        !self.owner_uids.is_empty() || !self.reader_uids.is_empty()
    }

    fn authorize(&self, peer: u32, request: &Request) -> Result<(), String> {
        if peer == uid() {
            return Ok(());
        }
        let owner = self.owner_uids.contains(&peer);
        let read = owner || self.reader_uids.contains(&peer);
        let command = request.command.as_str();
        // Keep this a positive list. Extensions, scripts, approver access
        // and arbitrary file paths are never exposed to another account.
        let allowed = match command {
            "where" | "doctor" | "board" | "watch" | "resources" | "stats" | "history" | "replay" | "events"
            | "kinds" | "group" => read,
            "result" | "why" | "cancel" => {
                let ticket = request.args.iter().find(|a| a.as_str() != "--json");
                let valid = ticket
                    .and_then(|t| t.strip_prefix('t'))
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
                valid && if command == "cancel" { owner && ticket == request.args.first() } else { read }
            }
            "hold" | "pause" | "go" | "yield" | "cancel-group" => owner,
            _ => false,
        };
        if allowed {
            Ok(())
        } else {
            Err(format!("uid {peer} is not allowed to use {command:?} on this queue"))
        }
    }
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// Keep long checkout paths within the Unix socket path limit. In the
/// shared temporary directory, clients still verify the queue owner's UID.
fn endpoint(state: &Path, owner: u32) -> PathBuf {
    let path = state.join("control.sock");
    if path.as_os_str().as_encoded_bytes().len() < 100 {
        return path;
    }
    let key = blake3::hash(state.as_os_str().as_encoded_bytes()).to_hex();
    PathBuf::from(format!("/tmp/agentq-{owner}-{}.sock", &key[..32]))
}

fn queue_owner(state: &Path) -> io::Result<u32> {
    Ok(std::fs::metadata(state)?.uid())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    config: Option<String>,
    root: PathBuf,
    database: Database,
    command: String,
    args: Vec<String>,
    agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check_key: Option<u64>,
}

type Reply = Result<(String, i32), String>;

const PROTOCOL: u32 = 1;
const MAX_REQUEST: usize = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

fn send(stream: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    let size = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    stream.write_all(&size.to_be_bytes())?;
    stream.write_all(bytes)
}

fn receive(stream: &mut UnixStream, max: usize) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if len == 0 || len > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid control message length"));
    }
    let mut data = Vec::new();
    stream.take(len as u64).read_to_end(&mut data)?;
    if data.len() != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(data)
}

/// Explain which control endpoint a client would use without issuing a command.
pub fn status(state: &Path) -> String {
    use std::os::unix::fs::FileTypeExt;
    let Ok(state) = state.canonicalize() else { return "state not accessible".into() };
    let Ok(owner) = queue_owner(&state) else { return "unknown queue owner".into() };
    let path = endpoint(&state, owner);
    let status = match path.symlink_metadata() {
        Ok(meta) if meta.uid() == owner && meta.file_type().is_socket() => "socket present",
        Ok(_) => "unexpected file type or owner",
        Err(_) => "socket absent or inaccessible",
    };
    format!("{} ({status}, uid {owner}, protocol {PROTOCOL})", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_limit_cross_account_access_even_with_forged_agent_names() {
        let control = Control { database: Database::Json, owner_uids: vec![uid() ^ 1], reader_uids: vec![uid() ^ 2] };
        let request = |command: &str, ticket: &str| Request {
            version: PROTOCOL,
            config: None,
            root: PathBuf::new(),
            database: Database::Json,
            command: command.into(),
            args: vec![ticket.into()],
            agent: Some("owner".into()),
            check_key: None,
        };
        for command in ["hold", "pause", "yield", "go", "cancel", "cancel-group"] {
            assert!(control.authorize(uid() ^ 1, &request(command, "t23")).is_ok());
            assert!(control.authorize(uid() ^ 2, &request(command, "t23")).is_err());
        }
        for command in ["submit", "run", "prune", "switch", "approve", "claims", "migrate"] {
            assert!(control.authorize(uid() ^ 1, &request(command, "t23")).is_err());
        }
        assert!(control.authorize(uid() ^ 1, &request("cancel", "../t1")).is_err());
        assert!(control.authorize(uid() ^ 2, &request("result", "../t1")).is_err());
        assert!(control.authorize(uid() ^ 2, &request("result", "t1")).is_ok());
        assert!(control.authorize(uid() ^ 3, &request("board", "t1")).is_err());
    }

    #[test]
    fn reject_oversized_frame_before_buffering_body() {
        let (mut client, mut worker) = UnixStream::pair().unwrap();
        client.write_all(&u32::MAX.to_be_bytes()).unwrap();
        assert_eq!(receive(&mut worker, MAX_REQUEST).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_signal_before_sleep_is_not_lost() {
        let wake = Wake::default();
        let seen = wake.seen();
        wake.signal();
        let start = std::time::Instant::now();
        wake.wait(seen, Duration::from_secs(30));
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
