//! Reservations are process-scoped leases. One short lock around reading
//! and claiming prevents two projects from spending the same capacity.
//! The kernel releases a crashed runner's leases. No PID reuse check needed.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::Reservation;

pub(super) struct Pool {
    _guard: File,
    dir: PathBuf,
    pub reservations: Vec<Reservation>,
}

pub(crate) struct Lease {
    _guard: File,
    path: PathBuf,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Pool {
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let guard = options.clone().create(true).open(dir.join("agentq-pool.lock"))?;
        guard.try_lock()?;
        let mut reservations = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let Some((pid, id)) = name
                .strip_prefix("agentq-lease-")
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| n.split_once('-'))
            else {
                continue;
            };
            // Only our numbered lease files can be reclaimed after a crash.
            if pid.parse::<u32>().is_err() || id.parse::<u64>().is_err() {
                continue;
            }
            let file = match options.open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            match file.try_lock() {
                Ok(()) => {
                    let _ = fs::remove_file(path);
                }
                Err(TryLockError::WouldBlock) => reservations.push(serde_json::from_reader(file)?),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(Self { _guard: guard, dir: dir.into(), reservations })
    }

    pub fn reserve(&self, item: &Reservation) -> io::Result<Lease> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = self.dir.join(format!("agentq-lease-{pid}-{id}.json"));
        let file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path)?;
        let lease = Lease { _guard: file, path };
        lease._guard.try_lock()?;
        serde_json::to_writer(&lease._guard, item)?;
        Ok(lease)
    }
}
