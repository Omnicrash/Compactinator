//! macOS: volumes, APFS transparent compression (LZFSE, through applesauce), launchd and the admin
//! helper that runs passes with admin rights.

pub mod drives;
pub mod helper;
pub mod openfiles;
pub mod pass;
pub mod priority;
pub mod schedule;

use std::os::darwin::fs::MetadataExt;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
use std::path::{Path, PathBuf};

pub use drives::drives;
pub use helper::start_pass;

/// Where passes write, running as admin: a folder only admin can change. The window, running as
/// the person, can read it. Writing only here is what keeps an ordinary program from planting a
/// link that an admin pass would follow.
pub fn state_dir() -> PathBuf {
    PathBuf::from("/Library/Application Support/Compactinator/state")
}

/// Where the window writes, running as the person: settings, pass requests, the stop request and
/// drive checks. Passes only read from it, never write, and never follow links in it.
pub fn shared_dir() -> PathBuf {
    PathBuf::from("/Users/Shared/Compactinator")
}

/// From the window: the shared folder, open to every account on this Mac.
pub fn ensure_shared_dir() -> std::io::Result<()> {
    std::fs::create_dir_all(shared_dir())?;
    let _ = std::fs::set_permissions(shared_dir(), std::fs::Permissions::from_mode(0o777));
    Ok(())
}

/// As admin: the state folder, refusing one that isn't a real folder owned by admin.
pub fn ensure_state_dir() -> std::io::Result<()> {
    std::fs::create_dir_all(state_dir())?;
    for dir in [state_dir().parent().unwrap_or(Path::new("/")).to_path_buf(), state_dir()] {
        let meta = std::fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(std::io::Error::other(format!("{} isn't a folder only admin can change", dir.display())));
        }
    }
    Ok(())
}

pub fn is_admin() -> bool {
    unsafe { libc::geteuid() == 0 }
}

pub fn local_time() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
    }
}

pub fn size_on_disk(_path: &Path, meta: &std::fs::Metadata) -> Option<u64> {
    Some(meta.blocks() * 512)
}

pub fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// SF_DATALESS: an iCloud file whose content isn't on this Mac; reading it downloads it.
const SF_DATALESS: u32 = 0x4000_0000;

pub fn is_cloud_only(meta: &std::fs::Metadata) -> bool {
    meta.st_flags() & SF_DATALESS != 0
}

/// UF_COMPRESSED: stored with transparent compression.
pub const UF_COMPRESSED: u32 = 0x20;

pub fn is_compressed(meta: &std::fs::Metadata) -> bool {
    meta.st_flags() & UF_COMPRESSED != 0
}

/// Seconds since the last keyboard or mouse input.
pub fn idle_seconds() -> Option<u64> {
    let out = std::process::Command::new("/usr/sbin/ioreg").args(["-c", "IOHIDSystem", "-d", "4"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
    let ns: u64 = line.rsplit('=').next()?.trim().parse().ok()?;
    Some(ns / 1_000_000_000)
}
