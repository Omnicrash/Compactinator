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
    // A top folder named like a standard row (a `C:\\Documents`) would share its id: left out.
    let own: Vec<Folder> = own_folders(root).into_iter().filter(|f| !out.iter().any(|o| o.label.eq_ignore_ascii_case(&f.label))).collect();
    out.extend(own);
    out
}

/// Folders at the top of the Windows drive that belong to Windows, apps or protected game
/// installs, or that already have a row of their own.
const NOT_OWN_FOLDERS: [&str; 14] = [
    "Windows",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "Users",
    "Recovery",
    "PerfLogs",
    "Config.Msi",
    "Boot",
    "EFI",
    "System Volume Information",
    "WindowsApps",
    "XboxGames",
    "Intel",
];

const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;
const ATTR_REPARSE: u32 = 0x400;

/// People's own folders at the top of the Windows drive (`C:\\GameDev`): everything that isn't
/// Windows', hidden, a system folder or a junction.
fn own_folders(root: &Path) -> Vec<Folder> {
    use std::os::windows::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut out: Vec<Folder> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(meta) = e.metadata() else { return false };
            meta.is_dir()
                && meta.file_attributes() & (ATTR_HIDDEN | ATTR_SYSTEM | ATTR_REPARSE) == 0
                && !name.starts_with('$')
                && !name.starts_with('.')
                && !NOT_OWN_FOLDERS.iter().any(|n| n.eq_ignore_ascii_case(&name))
        })
        .map(|e| Folder { label: e.file_name().to_string_lossy().into_owned(), paths: vec![e.path()] })
        .collect();
    out.sort_by_key(|f| f.label.to_lowercase());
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
