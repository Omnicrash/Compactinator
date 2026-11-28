//! A read-only look at how compressed a drive already is: it adds up, over every file, how much
//! less space the file takes on disk than its size. Runs in the background at low priority.

use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use crate::store::RootStats;

const ATTR_REPARSE: u32 = 0x400;
const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

#[derive(Default)]
pub struct Survey {
    pub running: AtomicBool,
    pub saved: AtomicU64,
    pub on_disk: AtomicU64,
}

/// Starts going through a whole drive. The result is saved as that drive's stats when it's done.
pub fn start(letter: char) -> Arc<Survey> {
    let s = Arc::new(Survey::default());
    s.running.store(true, Relaxed);
    let survey = s.clone();
    std::thread::spawn(move || {
        crate::priority::background_thread();
        let root = PathBuf::from(format!("{letter}:\\"));
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                let attrs = meta.file_attributes();
                if attrs & ATTR_REPARSE != 0 {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(entry.path());
                    continue;
                }
                // A cloud placeholder takes no space here; that isn't compression.
                if attrs & (ATTR_OFFLINE | ATTR_RECALL_ON_DATA_ACCESS) != 0 {
                    continue;
                }
                let len = meta.len();
                if len <= 4096 {
                    continue;
                }
                if let Some(on_disk) = crate::wof::size_on_disk(&entry.path())
                    && on_disk < len
                {
                    survey.on_disk.fetch_add(on_disk, Relaxed);
                    survey.saved.fetch_add(len - on_disk, Relaxed);
                }
            }
        }
        let mut stats = crate::store::load_stats();
        stats.insert(
            format!("{}:\\", letter.to_ascii_lowercase()),
            RootStats { on_disk: survey.on_disk.load(Relaxed), saved: survey.saved.load(Relaxed) },
        );
        let _ = crate::store::save_stats(&stats);
        survey.running.store(false, Relaxed);
    });
    s
}
