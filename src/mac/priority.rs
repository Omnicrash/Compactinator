//! Low priority for passes, and one pass at a time across the window, the helper and launchd.

use std::os::fd::AsRawFd;

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos: u32, relpri: i32) -> i32;
    fn setiopolicy_np(iotype: i32, scope: i32, policy: i32) -> i32;
}

const IOPOL_TYPE_DISK: i32 = 0;
const IOPOL_SCOPE_PROCESS: i32 = 0;
const IOPOL_THROTTLE: i32 = 3;

/// QOS_CLASS_BACKGROUND: the lowest CPU priority, with disk access throttled behind everything else.
const QOS_CLASS_BACKGROUND: u32 = 0x09;

pub fn background_process() {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 20);
        setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE);
    }
    background_thread();
}

pub fn background_thread() {
    unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0);
    }
}

/// Held while a pass runs: an exclusive lock on a file in the shared data folder.
pub struct PassLock {
    _file: std::fs::File,
}

impl PassLock {
    pub fn try_take() -> Option<PassLock> {
        let dir = super::data_dir();
        let _ = super::ensure_data_dir();
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("pass.lock")).ok()?;
        super::share(&dir.join("pass.lock"));
        (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(PassLock { _file: f })
    }
}
