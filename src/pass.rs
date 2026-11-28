//! What every platform's compression pass shares: what to compress, and the progress the window
//! shows. The pass itself is per platform (`platform::pass::run`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64};

pub use crate::platform::pass::run;

pub struct Target {
    pub path: std::path::PathBuf,
    /// Inside a drive that holds Windows: drivers (`.sys`) are left alone, since some load at boot.
    pub on_system_drive: bool,
}

#[derive(Default)]
pub struct Progress {
    pub checked: AtomicU64,
    pub compressed: AtomicU64,
    pub saved: AtomicU64,
    pub error_count: AtomicU64,
    pub errors: Mutex<Vec<String>>,
    /// Per worker, the file it's on and that file's size; `None` while it waits for the next one.
    pub working: Mutex<Vec<Option<(String, u64)>>>,
    pub cancel: AtomicBool,
    pub done: AtomicBool,
}

