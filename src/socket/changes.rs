//! Job writes by a file-mode client that could not reach the control
//! server (including an older binary). The periodic lane check remains
//! the fallback where kernel notifications are unavailable.

use std::io;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

#[cfg(target_os = "linux")]
pub(super) struct Changes(OwnedFd);

#[cfg(target_os = "linux")]
impl Changes {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
        // SAFETY: inotify_init1 returns a fresh descriptor on success.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this is the only owner of the valid descriptor.
        let watcher = unsafe { OwnedFd::from_raw_fd(fd) };
        let mask = libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_DELETE;
        // SAFETY: the path is terminated and the descriptor lives throughout.
        if unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(watcher))
    }

    pub fn fd(&self) -> i32 {
        self.0.as_raw_fd()
    }

    pub fn consume(&self) {
        let mut bytes = [0u8; 8192];
        // SAFETY: bytes has the stated length and no event data outlives it.
        unsafe {
            libc::read(self.fd(), bytes.as_mut_ptr().cast(), bytes.len());
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) struct Changes {
    queue: OwnedFd,
    _directory: std::fs::File,
}

#[cfg(target_os = "macos")]
impl Changes {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let directory = std::fs::File::open(dir)?;
        // SAFETY: kqueue returns a fresh descriptor on success.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this is the only owner of the valid descriptor.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        let event = libc::kevent {
            ident: directory.as_raw_fd() as _,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_RENAME | libc::NOTE_DELETE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: submit one change for the open directory and request no output.
        let result = unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::kevent(fd, &event, 1, std::ptr::null_mut(), 0, std::ptr::null())
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { queue, _directory: directory })
    }

    pub fn fd(&self) -> i32 {
        self.queue.as_raw_fd()
    }

    pub fn consume(&self) {
        let mut event = std::mem::MaybeUninit::uninit();
        let zero = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: the output is space for one event. Ignore the payload.
        unsafe {
            libc::kevent(self.fd(), std::ptr::null(), 0, event.as_mut_ptr(), 1, &zero);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) struct Changes;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl Changes {
    pub fn open(_: &Path) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn fd(&self) -> i32 {
        -1
    }
    pub fn consume(&self) {}
}
