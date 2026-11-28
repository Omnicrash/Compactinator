//! Which drives and folders can be compressed: Mac volumes.

use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};

use crate::scope::{Drive, Folder};

/// Home folders that aren't people.
const SKIPPED_HOMES: [&str; 2] = ["Shared", "Guest"];

/// The startup disk, plus other local, writable APFS or HFS+ volumes. Network shares, disk images,
/// Time Machine and the system's own helper volumes aren't offered.
pub fn drives() -> Vec<Drive> {
    let mut out = Vec::new();
    if let Some(mut d) = volume(Path::new("/")) {
        d.system = true;
        d.folders = system_folders();
        out.push(d);
    }
    let Ok(entries) = std::fs::read_dir("/Volumes") else { return out };
    for e in entries.flatten() {
        let path = e.path();
        // `/Volumes/Macintosh HD` is a link back to the startup disk.
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        if path.join("Backups.backupdb").exists() || path.join(".com.apple.timemachine.supported").exists() {
            continue;
        }
        if let Some(d) = volume(&path) {
            out.push(d);
        }
    }
    out
}

fn volume(path: &Path) -> Option<Drive> {
    let c = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let fs = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) }.to_string_lossy().into_owned();
    let flags = st.f_flags;
    let local = flags & libc::MNT_LOCAL as u32 != 0;
    let writable = flags & libc::MNT_RDONLY as u32 == 0 || path == Path::new("/");
    // A volume of its own: not a folder on the startup disk.
    let mounted_here = unsafe { CStr::from_ptr(st.f_mntonname.as_ptr()) }.to_bytes() == path.as_os_str().as_encoded_bytes();
    if !local || !writable || !mounted_here || !(fs == "apfs" || fs == "hfs") {
        return None;
    }
    let block = st.f_bsize as u64;
    let name = if path == Path::new("/") { startup_name() } else { path.file_name()?.to_string_lossy().into_owned() };
    Some(Drive {
        id: path.to_string_lossy().into_owned(),
        badge: badge_for(&name),
        label: name,
        root: path.to_path_buf(),
        size: st.f_blocks * block,
        free: st.f_bavail * block,
        system: false,
        folders: Vec::new(),
    })
}

/// The startup disk's name as the Finder shows it.
fn startup_name() -> String {
    std::process::Command::new("/usr/sbin/diskutil")
        .args(["info", "/"])
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find_map(|l| l.trim().strip_prefix("Volume Name:").map(|v| v.trim().to_string()))
        })
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Macintosh HD".into())
}

/// Macs have no drive letters: the badge shows the name's first letter.
fn badge_for(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into())
}

/// The safe folders on the startup disk: apps, and every person's Library and Documents. The
/// system itself is on a sealed, read-only volume.
fn system_folders() -> Vec<Folder> {
    let mut out = Vec::new();
    if Path::new("/Applications").is_dir() {
        out.push(Folder { label: "Applications".into(), paths: vec!["/Applications".into()] });
    }
    let homes = homes();
    for sub in ["Library", "Documents"] {
        let paths: Vec<PathBuf> = homes.iter().map(|h| h.join(sub)).filter(|p| p.is_dir()).collect();
        if !paths.is_empty() {
            out.push(Folder { label: sub.into(), paths });
        }
    }
    out
}

fn homes() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir("/Users") else { return Vec::new() };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            !n.starts_with('.') && !SKIPPED_HOMES.contains(&n.as_ref())
        })
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}
