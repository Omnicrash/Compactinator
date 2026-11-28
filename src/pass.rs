//! What every platform's compression pass shares: what to compress, and the progress the window
//! shows. The pass itself is per platform (`platform::pass::run`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use serde::{Deserialize, Serialize};

pub use crate::platform::pass::run;

pub struct Target {
    pub path: std::path::PathBuf,
    /// Inside a drive that holds Windows: drivers (`.sys`) are left alone, since some load at boot.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub on_system_drive: bool,
}

#[derive(Default)]
pub struct Progress {
    pub checked: AtomicU64,
    pub compressed: AtomicU64,
    pub saved: AtomicU64,
    /// What this pass saved so far per target folder (lowercase path), so drive bars can grow live.
    pub saved_by_root: Mutex<std::collections::HashMap<String, u64>>,
    pub error_count: AtomicU64,
    pub errors: Mutex<Vec<String>>,
    /// Per worker, the file it's on and that file's size; `None` while it waits for the next one.
    pub working: std::sync::Arc<Mutex<Vec<Option<(String, u64)>>>>,
    /// Stop, as a pause: no new files start, and the pass ends (`cancel`) once the files in work
    /// are done. Cleared before then, the pass carries on.
    pub pause: AtomicBool,
    /// Files being compressed right now.
    pub in_flight: std::sync::atomic::AtomicUsize,
    pub cancel: AtomicBool,
    pub done: AtomicBool,
}


/// The file types skipped by default, editable in the window: video is compressed already. In tests,
/// 85 videos of 4 to 24 GB saved nothing, and trying took minutes each.
pub const VIDEO_EXTENSIONS: [&str; 13] = ["mp4", "m4v", "mkv", "mov", "avi", "wmv", "webm", "flv", "ts", "m2ts", "mts", "mpg", "mpeg"];

/// A pass's progress as plain data: how a pass running with admin rights on a Mac reports to the
/// window, which runs as the person.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub checked: u64,
    pub compressed: u64,
    pub saved: u64,
    pub error_count: u64,
    pub errors: Vec<String>,
    pub working: Vec<(String, u64)>,
    #[serde(default)]
    pub saved_by_root: std::collections::HashMap<String, u64>,
    pub done: bool,
    /// Which pass request this answers, so the window ignores an older pass's report.
    #[serde(default)]
    pub run: u64,
}

impl Progress {
    /// While paused: once nothing is in work any more, the pass ends for real. Returns whether the
    /// pass should wait (paused, files still in work).
    pub fn hold(&self) -> bool {
        if !self.pause.load(Relaxed) || self.cancel.load(Relaxed) {
            return false;
        }
        if self.in_flight.load(Relaxed) == 0 {
            self.cancel.store(true, Relaxed);
            return false;
        }
        true
    }

    pub fn add_saved(&self, root: &str, bytes: u64) {
        self.saved.fetch_add(bytes, Relaxed);
        *self.saved_by_root.lock().unwrap().entry(root.to_string()).or_default() += bytes;
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            checked: self.checked.load(Relaxed),
            compressed: self.compressed.load(Relaxed),
            saved: self.saved.load(Relaxed),
            error_count: self.error_count.load(Relaxed),
            errors: self.errors.lock().unwrap().clone(),
            working: self.working.lock().unwrap().iter().flatten().cloned().collect(),
            saved_by_root: self.saved_by_root.lock().unwrap().clone(),
            done: self.done.load(Relaxed),
            run: 0,
        }
    }

    pub fn apply(&self, s: &Snapshot) {
        self.checked.store(s.checked, Relaxed);
        self.compressed.store(s.compressed, Relaxed);
        self.saved.store(s.saved, Relaxed);
        self.error_count.store(s.error_count, Relaxed);
        *self.errors.lock().unwrap() = s.errors.clone();
        *self.working.lock().unwrap() = s.working.iter().cloned().map(Some).collect();
        *self.saved_by_root.lock().unwrap() = s.saved_by_root.clone();
    }
}
