//! What to tell a person when one of the queue's files or folders cannot be
//! opened, read or written: what agentq was doing, the path, the system's
//! error in words, and the likely fix. The usual cause is a queue shared
//! between Unix accounts (agents under one, the owner under another) whose
//! files are writable by their owner alone: the message then says who runs
//! agentq, who owns the file and its folder and with what modes, and the
//! command that makes them group-writable. A full disk, a read-only file
//! system, a missing folder and a file where a folder should be each get
//! their own fix.

use std::collections::BTreeSet;
use std::ffi::CStr;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::names::{cmd, env_var};

/// The accounts and modes behind a failed file, as far as they can be read.
pub(super) struct Who {
    /// The account running agentq.
    pub me: String,
    /// The file's owner and its mode, when it exists.
    pub file: Option<(String, u32)>,
    /// The nearest existing folder above the path, its owner and its mode.
    pub folder: Option<(PathBuf, String, u32)>,
    /// The queue's state folder holding the path (the one with `state.lock`).
    pub state: Option<PathBuf>,
}

impl Who {
    fn of(path: &Path) -> Who {
        let owner = |p: &Path| p.metadata().ok().map(|m| (name_of(m.uid()), m.mode() & 0o7777));
        let folder = path.ancestors().skip(1).find_map(|d| owner(d).map(|(o, m)| (d.to_path_buf(), o, m)));
        let state = path.ancestors().find(|d| d.join("state.lock").is_file()).map(Path::to_path_buf);
        // SAFETY: geteuid cannot fail and touches no memory.
        Who { me: name_of(unsafe { libc::geteuid() }), file: owner(path), folder, state }
    }
}

/// `could not {doing} {path}: {error}.`, then why and the fix, read from
/// the file system as it is now. `doing` reads before the path: "open the
/// queue's state lock", "save the claims to".
pub fn describe(doing: &str, path: &Path, e: &io::Error) -> String {
    describe_with(doing, path, e, &Who::of(path))
}

pub(super) fn describe_with(doing: &str, path: &Path, e: &io::Error, who: &Who) -> String {
    let mut s = format!("could not {doing} {}: {e}.", path.display());
    let elsewhere = format!("{} or `project.state_dir` in the config", env_var("DIR"));
    match e.kind() {
        ErrorKind::PermissionDenied => s += &refused(doing, path, who),
        // Missing only matters when the folder is: a file is often absent.
        ErrorKind::NotFound if who.folder.as_ref().is_some_and(|(d, ..)| Some(d.as_path()) != path.parent()) => {
            let folder = path.parent().unwrap_or(path).display();
            s += &format!(
                "\n  Its folder {folder} is missing: was the queue's state folder moved or deleted? \
                 The next `{}` command makes it again.",
                cmd()
            );
        }
        ErrorKind::ReadOnlyFilesystem => {
            s += &format!("\n  Its file system is read-only: keep the queue's state on a writable disk ({elsewhere}).");
        }
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => {
            s +=
                &format!("\n  The disk is full or over quota: free some space (`{} prune` drops old job logs).", cmd());
        }
        ErrorKind::NotADirectory => {
            s += &format!(
                "\n  Part of that path is a file where a folder should be: move it aside, or keep the state elsewhere ({elsewhere})."
            );
        }
        _ => {}
    }
    s
}

/// Who runs agentq, who owns the file and its folder, and the `chmod` that
/// lets the account running agentq read (`doing` a read) or write there.
fn refused(doing: &str, path: &Path, who: &Who) -> String {
    let mut s = format!("\n  You are running agentq as `{}`.", who.me);
    if let Some((owner, mode)) = &who.file {
        s += &format!("\n  The file belongs to `{owner}` with mode {mode:o}.");
    }
    if let Some((dir, owner, mode)) = &who.folder {
        s += &format!("\n  Its folder {} belongs to `{owner}` with mode {mode:o}.", dir.display());
    }
    let owner = who.file.as_ref().map(|(o, _)| o).or(who.folder.as_ref().map(|(_, o, _)| o));
    let reading = doing.starts_with("read");
    let (perm, able) = if reading { ("r", "readable") } else { ("w", "writable") };
    let fallback = path.parent().unwrap_or(path).to_path_buf();
    let (recurse, target) = match &who.state {
        Some(state) => ("-R ", state.as_path()),
        None if reading => ("", path),
        None => ("", who.folder.as_ref().map_or(fallback.as_path(), |(d, ..)| d.as_path())),
    };
    let target = target.display();
    match owner {
        Some(o) if *o == who.me => {
            s += &format!("\n  They are yours but not {able}: run\n    chmod {recurse}u+{perm} {target}");
        }
        _ => {
            let owner = owner.map_or("its owner", String::as_str);
            s += &format!(
                "\n  A queue shared between accounts needs its folder and files {able} by their group.\
                 \n  As `{owner}`, run:\
                 \n    chmod {recurse}g+{perm} {target}\
                 \n  Both accounts must share that group (`id -Gn`); `umask 002` in each keeps the files they make later group-writable."
            );
        }
    }
    s
}

/// Says `message` on stderr once in this process: a failure that loses
/// nothing the command needs, or one the runner meets again at every look.
pub fn warn_once(message: &str) {
    static SAID: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    // A panic elsewhere while it was held leaves the set usable: say it again.
    let first = SAID.lock().map_or(true, |mut said| said.insert(message.to_string()));
    if first {
        eprintln!("{}: warning: {message}", cmd());
    }
}

/// A write that can fail without stopping the command (a log's header, a
/// cache, a notice): its value, or a warning once, naming the path.
pub fn or_warn<T>(r: io::Result<T>, doing: &str, path: &Path) -> Option<T> {
    r.map_err(|e| warn_once(&describe(doing, path, &e))).ok()
}

/// As [`or_warn`] for a failure already said in full: its value, or the
/// message warned once.
pub fn warned<T>(r: Result<T, String>) -> Option<T> {
    r.map_err(|e| warn_once(&e)).ok()
}

/// An account's name, or `uid N` when it has none.
fn name_of(uid: u32) -> String {
    // SAFETY: getpwuid returns null or a pointer to a static record that is
    // valid until the next call on this thread; its name is copied at once.
    unsafe {
        let p = libc::getpwuid(uid);
        if p.is_null() || (*p).pw_name.is_null() {
            return format!("uid {uid}");
        }
        CStr::from_ptr((*p).pw_name).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(me: &str, state: Option<&str>) -> Who {
        Who {
            me: me.into(),
            file: Some(("agent".into(), 0o644)),
            folder: Some(("/q".into(), "agent".into(), 0o755)),
            state: state.map(PathBuf::from),
        }
    }

    #[test]
    fn a_denied_lock_names_both_accounts_the_modes_and_the_fix() {
        let e = io::Error::from(ErrorKind::PermissionDenied);
        let s = describe_with("open the queue's state lock", Path::new("/q/state.lock"), &e, &who("will", Some("/q")));
        assert!(s.starts_with("could not open the queue's state lock /q/state.lock: permission denied."), "{s}");
        assert!(s.contains("running agentq as `will`"), "{s}");
        assert!(s.contains("The file belongs to `agent` with mode 644"), "{s}");
        assert!(s.contains("folder /q belongs to `agent` with mode 755"), "{s}");
        assert!(s.contains("As `agent`, run:\n    chmod -R g+w /q\n"), "{s}");
    }

    #[test]
    fn outside_a_state_folder_only_the_folder_is_opened_up() {
        let e = io::Error::from(ErrorKind::PermissionDenied);
        let s = describe_with("make the state folder", Path::new("/q/jobs"), &e, &who("will", None));
        assert!(s.contains("chmod g+w /q\n"), "{s}");
    }

    #[test]
    fn ones_own_read_only_files_are_made_writable_again() {
        let e = io::Error::from(ErrorKind::PermissionDenied);
        let s = describe_with("save the claims to", Path::new("/q/claims.json"), &e, &who("agent", Some("/q")));
        assert!(s.contains("yours but not writable: run\n    chmod -R u+w /q"), "{s}");
        assert!(!s.contains("group"), "{s}");
    }

    #[test]
    fn a_file_that_cannot_be_read_is_made_readable() {
        let e = io::Error::from(ErrorKind::PermissionDenied);
        let s = describe_with("read the config", Path::new("/p/agentq.toml"), &e, &who("will", None));
        assert!(s.contains("As `agent`, run:\n    chmod g+r /p/agentq.toml\n"), "{s}");
    }

    #[test]
    fn a_full_disk_and_a_read_only_disk_say_so() {
        let full = describe_with("save", Path::new("/q/x"), &ErrorKind::StorageFull.into(), &who("w", None));
        assert!(full.contains("disk is full"), "{full}");
        let ro = describe_with("save", Path::new("/q/x"), &ErrorKind::ReadOnlyFilesystem.into(), &who("w", None));
        assert!(ro.contains("read-only") && ro.contains("AGENTQ_DIR"), "{ro}");
    }

    #[test]
    fn a_missing_folder_is_told_but_not_a_missing_file() {
        let e = io::Error::from(ErrorKind::NotFound);
        let gone = Who { folder: Some(("/".into(), "root".into(), 0o755)), ..who("w", None) };
        let s = describe_with("save job t1 to", Path::new("/q/jobs/t1.json"), &e, &gone);
        assert!(s.contains("folder /q/jobs is missing"), "{s}");
        let here = Who { folder: Some(("/q/jobs".into(), "w".into(), 0o755)), ..who("w", None) };
        let s = describe_with("read", Path::new("/q/jobs/t1.json"), &e, &here);
        assert!(!s.contains("missing"), "{s}");
    }

    #[test]
    fn the_running_account_has_a_name() {
        assert!(!name_of(unsafe { libc::geteuid() }).is_empty());
    }
}
