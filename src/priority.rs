//! Low priority for the weekly pass, and one pass at a time across the app and the task.

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentThread, IDLE_PRIORITY_CLASS, PROCESS_MODE_BACKGROUND_BEGIN, ReleaseMutex,
    SetPriorityClass, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, WaitForSingleObject,
};
use windows::core::w;

/// The lowest CPU priority class, plus background mode for very low disk and memory priority.
pub fn background_process() {
    unsafe {
        // Background mode first: entering it resets the class, so the idle class goes on after.
        let _ = SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN);
        let _ = SetPriorityClass(GetCurrentProcess(), IDLE_PRIORITY_CLASS);
    }
}

pub fn background_thread() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

/// Held while a pass runs, so the app and the weekly task never compress at the same time.
pub struct PassLock(HANDLE);

// The handle is only released through Drop.
unsafe impl Send for PassLock {}

impl PassLock {
    pub fn try_take() -> Option<PassLock> {
        unsafe {
            let h = CreateMutexW(None, false, w!("Global\\CompactinatorPass")).ok()?;
            let r = WaitForSingleObject(h, 0);
            if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
                Some(PassLock(h))
            } else {
                let _ = CloseHandle(h);
                None
            }
        }
    }
}

impl Drop for PassLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}
