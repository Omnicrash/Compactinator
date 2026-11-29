//! Windows: drives, CompactOS (WOF) compression, the scheduled task and process priority.

pub mod drives;
pub mod pass;
pub mod priority;
pub mod schedule;
pub mod wof;

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub use drives::{drives, system_path_allowed};

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use crate::pass::Progress;
use crate::scope::Drive;
use crate::store::SkipList;

/// From the window: a pass over the picked rows on a thread of its own. The window already runs
/// as admin on Windows.
pub fn start_pass(ids: Vec<String>, drives: &[Drive], progress: Arc<Progress>) {
    let targets = crate::scope::targets(&ids, drives);
    std::thread::spawn(move || {
        // Taken on this thread: a Windows mutex belongs to the thread that takes it.
        let Some(_lock) = priority::PassLock::try_take() else {
            progress.done.store(true, Relaxed);
            return;
        };
        let skip = Mutex::new(SkipList::load());
        let mut checkpoint = || {
            let _ = skip.lock().unwrap().save();
        };
        // The pass runs in background mode, like the scheduled one, so the PC stays responsive;
        // only its threads, so the window keeps normal priority.
        priority::background_thread();
        crate::pass::run(&targets, crate::worker_threads(false), true, &progress, &skip, &mut checkpoint);
        let _ = skip.into_inner().unwrap().save();
        let _ = crate::summary(&progress).save();
        progress.done.store(true, Relaxed);
    });
}

/// Where passes write: on Windows the window runs as admin too, so it's one folder.
pub fn state_dir() -> PathBuf {
    shared_dir()
}

/// Where the window writes.
pub fn shared_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\ProgramData"));
    base.join("Compactinator")
}

pub fn local_time() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
}

/// Bytes a file takes on disk.
pub fn size_on_disk(path: &Path, _meta: &std::fs::Metadata) -> Option<u64> {
    wof::size_on_disk(path)
}

const ATTR_REPARSE: u32 = 0x400;
const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

/// Links and junctions: never followed.
pub fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_attributes() & ATTR_REPARSE != 0
}

/// A cloud placeholder takes no space here; that isn't compression.
pub fn is_cloud_only(meta: &std::fs::Metadata) -> bool {
    meta.file_attributes() & (ATTR_OFFLINE | ATTR_RECALL_ON_DATA_ACCESS) != 0
}

/// Replaces the running exe with the release: a running exe can be renamed but not overwritten, so
/// the old one moves aside and is deleted at the next start. Then the new one starts.
/// Windows' own programs, asked from Windows: environment variables can be changed by others.
pub fn system_folder() -> PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut buf)) } as usize;
    assert!(n > 0 && n < buf.len(), "Windows didn't say where its system folder is");
    PathBuf::from(String::from_utf16_lossy(&buf[..n]))
}

pub fn install_update(release: &crate::update::Release) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let new = me.with_extension("new.exe");
    let old = me.with_extension("old.exe");
    crate::update::download(release, &new)?;
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&me, &old).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&new, &me) {
        let _ = std::fs::rename(&old, &me);
        return Err(e.to_string());
    }
    std::process::Command::new(&me).spawn().map_err(|e| e.to_string())?;
    std::process::exit(0);
}

pub fn clean_up_update() {
    if let Ok(me) = std::env::current_exe() {
        let _ = std::fs::remove_file(me.with_extension("old.exe"));
    }
}
