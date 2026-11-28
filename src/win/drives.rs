//! Which drives and folders can be compressed: Windows drives.

use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::core::PCWSTR;

use crate::scope::{Drive, Folder};

const DRIVE_FIXED: u32 = 3;

/// User folders that are never touched, even inside an allowed profile.
const SKIPPED_PROFILES: [&str; 3] = ["Default", "Default User", "All Users"];

/// Local fixed NTFS drives. Network shares and removable drives aren't offered.
pub fn drives() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != DRIVE_FIXED {
            continue;
        }
        let mut label = [0u16; 261];
        let mut fs = [0u16; 32];
        let ok = unsafe {
            GetVolumeInformationW(PCWSTR(root.as_ptr()), Some(&mut label), None, None, None, Some(&mut fs))
        };
        if ok.is_err() || from_wide(&fs) != "NTFS" {
            continue;
        }
        let (mut free, mut size) = (0u64, 0u64);
        let _ = unsafe { GetDiskFreeSpaceExW(PCWSTR(root.as_ptr()), Some(&mut free), Some(&mut size), None) };
        let root_path = PathBuf::from(format!("{letter}:\\"));
        let system = root_path.join("Windows").join("System32").is_dir();
        let folders = if system { system_folders(&root_path) } else { Vec::new() };
        out.push(Drive {
            id: format!("{letter}:"),
            badge: format!("{letter}:"),
            label: from_wide(&label),
            root: root_path,
            size,
            free,
            system,
            folders,
        });
    }
    out
}

/// The safe folders on a drive that holds Windows: never Windows itself or the boot files.
fn system_folders(root: &Path) -> Vec<Folder> {
    let mut out = Vec::new();
    for name in ["Program Files", "Program Files (x86)"] {
        let p = root.join(name);
        if p.is_dir() {
            out.push(Folder { label: name.to_string(), paths: vec![p] });
        }
    }
    let profiles = user_profiles(root);
    for (label, sub) in [("AppData", "AppData"), ("Documents", "Documents")] {
        let paths: Vec<PathBuf> = profiles.iter().map(|p| p.join(sub)).filter(|p| p.is_dir()).collect();
        if !paths.is_empty() {
            out.push(Folder { label: label.to_string(), paths });
        }
    }
    out
}

fn user_profiles(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root.join("Users")) else { return Vec::new() };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()))
        .filter(|e| !SKIPPED_PROFILES.iter().any(|s| e.file_name().eq_ignore_ascii_case(s)))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}
