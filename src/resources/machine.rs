//! A single system snapshot per admission pass. Physical memory is the
//! budget ceiling, available memory is checked separately before starting.

use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
pub(super) struct Machine {
    pub cpu: usize,
    pub memory: Option<u64>,
    pub available_memory: Option<u64>,
    pub load_1m: Option<f64>,
}

pub(super) fn machine() -> Machine {
    let (memory, available_memory) = memory();
    let mut load = 0.0;
    // SAFETY: getloadavg writes at most one double into this allocation.
    let count = unsafe { libc::getloadavg(&mut load, 1) };
    Machine {
        cpu: std::thread::available_parallelism().map_or(1, usize::from),
        memory,
        available_memory,
        load_1m: (count == 1).then_some(load),
    }
}

#[cfg(target_os = "linux")]
fn memory() -> (Option<u64>, Option<u64>) {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let kb = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    (kb("MemTotal:"), kb("MemAvailable:"))
}

#[cfg(target_os = "macos")]
fn memory() -> (Option<u64>, Option<u64>) {
    use std::sync::OnceLock;
    unsafe extern "C" {
        fn mach_host_self() -> libc::mach_port_t;
    }
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    let mut size = 0u64;
    let mut len = std::mem::size_of_val(&size);
    // SAFETY: hw.memsize writes a uint64_t and receives the buffer length.
    let rc = unsafe {
        libc::sysctlbyname(c"hw.memsize".as_ptr(), (&raw mut size).cast(), &mut len, std::ptr::null_mut(), 0)
    };
    let total = (rc == 0).then_some(size);
    // SAFETY: retain a single host send right for the lifetime of the process.
    let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: count is the size of vm_statistics64 in integer_t words.
    let rc = unsafe { libc::host_statistics64(host, libc::HOST_VM_INFO64, stats.as_mut_ptr().cast(), &mut count) };
    if rc != libc::KERN_SUCCESS {
        return (total, None);
    }
    // SAFETY: host_statistics64 succeeded and the buffer was zero-initialized.
    let stats = unsafe { stats.assume_init() };
    let pages = u64::from(stats.free_count) + u64::from(stats.inactive_count);
    // SAFETY: sysconf takes a constant and returns the system page size.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok();
    (total, page.and_then(|n| pages.checked_mul(n)))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn memory() -> (Option<u64>, Option<u64>) {
    (None, None)
}
