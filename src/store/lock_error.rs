//! What to tell a person when the queue's state lock cannot be opened or
//! taken. The usual cause is a queue shared between Unix accounts (agents
//! under one, the owner under another) whose folder or lock is writable by
//! its owner alone: the message says who runs agentq, who owns the file and
//! with what mode, and the command that makes it group-writable.

use std::ffi::CStr;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The account names behind a failed lock, as far as they can be read.
pub(super) struct Who {
    /// The account running agentq.
    pub me: String,
    /// The lock's owner and its mode, when the file exists.
    pub file: Option<(String, u32)>,
    /// The state folder's owner and its mode.
    pub folder: Option<(String, u32)>,
}

impl Who {
    fn of(path: &Path) -> Who {
        let owner = |p: &Path| p.metadata().ok().map(|m| (name_of(m.uid()), m.mode() & 0o7777));
        Who { me: name_of(unsafe { libc::geteuid() }), file: owner(path), folder: path.parent().and_then(owner) }
    }
}

/// The message for a lock that could not be opened or taken (`what`).
pub(super) fn lock_error(path: &Path, what: &str, e: &io::Error) -> String {
    describe(path, what, e, &Who::of(path))
}

pub(super) fn describe(path: &Path, what: &str, e: &io::Error, who: &Who) -> String {
    let mut s = format!("agentq could not {what} the queue's state lock {}: {e}.", path.display());
    if e.kind() != io::ErrorKind::PermissionDenied {
        return s;
    }
    let folder = path.parent().unwrap_or(path);
    s += &format!("\n  You are running agentq as `{}`.", who.me);
    if let Some((owner, mode)) = &who.file {
        s += &format!("\n  The lock belongs to `{owner}` with mode {mode:o}.");
    }
    if let Some((owner, mode)) = &who.folder {
        s += &format!("\n  Its folder {} belongs to `{owner}` with mode {mode:o}.", folder.display());
    }
    let owner = who.file.as_ref().or(who.folder.as_ref()).map_or("its owner", |(o, _)| o.as_str());
    s += &format!(
        "\n  A queue shared between accounts needs its folder and lock writable by their group.\
         \n  As `{owner}`, run:\
         \n    chmod g+w {} {}\
         \n  and make sure both accounts share that group (`id -Gn`).",
        folder.display(),
        path.display()
    );
    s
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

    fn who() -> Who {
        Who { me: "will".into(), file: Some(("agent".into(), 0o644)), folder: Some(("agent".into(), 0o755)) }
    }

    #[test]
    fn a_denied_lock_names_both_accounts_the_modes_and_the_fix() {
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        let s = describe(Path::new("/q/state.lock"), "open", &e, &who());
        assert!(s.starts_with("agentq could not open the queue's state lock /q/state.lock"), "{s}");
        assert!(s.contains("running agentq as `will`"), "{s}");
        assert!(s.contains("lock belongs to `agent` with mode 644"), "{s}");
        assert!(s.contains("folder /q belongs to `agent` with mode 755"), "{s}");
        assert!(s.contains("As `agent`, run:\n    chmod g+w /q /q/state.lock"), "{s}");
    }

    #[test]
    fn any_other_failure_is_told_plainly() {
        let e = io::Error::from(io::ErrorKind::NotFound);
        let s = describe(Path::new("/q/state.lock"), "take", &e, &who());
        assert!(s.starts_with("agentq could not take the queue's state lock /q/state.lock"), "{s}");
        assert!(!s.contains("chmod"), "{s}");
    }

    #[test]
    fn the_running_account_has_a_name() {
        assert!(!name_of(unsafe { libc::geteuid() }).is_empty());
    }
}
