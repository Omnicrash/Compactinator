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

/// Held while a pass runs: an exclusive lock on a file in the state folder. The window, which can't
/// write there, checks it with a shared lock instead, which fails while a pass holds it.
pub struct PassLock {
    _file: Option<std::fs::File>,
}

impl PassLock {
    pub fn try_take() -> Option<PassLock> {
        let path = super::state_dir().join("pass.lock");
        if super::is_admin() {
            super::ensure_state_dir().ok()?;
            let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).ok()?;
            return (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(PassLock { _file: Some(f) });
        }
        // No lock file yet: no pass has ever run.
        let Ok(f) = std::fs::File::open(&path) else { return Some(PassLock { _file: None }) };
        (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0).then_some(PassLock { _file: Some(f) })
    }
}
