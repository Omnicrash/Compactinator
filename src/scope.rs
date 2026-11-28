//! Which drives and folders can be compressed.

use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::core::PCWSTR;

const DRIVE_FIXED: u32 = 3;

/// User folders that are never touched, even inside an allowed profile.
const SKIPPED_PROFILES: [&str; 3] = ["Default", "Default User", "All Users"];

#[derive(Debug, Clone)]
pub struct Drive {
    pub letter: char,
    pub label: String,
    pub size: u64,
    pub free: u64,
    /// Holds a Windows installation, so only the folders in `folders` are offered.
    pub system: bool,
    pub folders: Vec<Folder>,
}

#[derive(Debug, Clone)]
pub struct Folder {
    pub label: String,
    /// Several paths for one row: AppData and Documents cover every user profile.
    pub paths: Vec<PathBuf>,
}

impl Drive {
    pub fn root(&self) -> PathBuf {
        PathBuf::from(format!("{}:\\", self.letter))
    }
}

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
        out.push(Drive { letter, label: from_wide(&label), size, free, system, folders });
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

/// One checkbox row: a whole drive, or a safe folder on a drive that holds Windows.
#[derive(Debug, Clone)]
pub struct Row {
    /// Stable name for saved settings: `D:\\` for a drive, `C:\\AppData` for a folder.
    pub id: String,
    pub paths: Vec<PathBuf>,
    pub on_system_drive: bool,
}

pub fn rows(drives: &[Drive]) -> Vec<Row> {
    let mut out = Vec::new();
    for d in drives {
        if d.system {
            for f in &d.folders {
                out.push(Row { id: format!("{}:\\{}", d.letter, f.label), paths: f.paths.clone(), on_system_drive: true });
            }
        } else {
            out.push(Row { id: format!("{}:\\", d.letter), paths: vec![d.root()], on_system_drive: false });
        }
    }
    out
}

/// Turns picked rows into pass targets. Ids that no longer match a row are dropped.
pub fn targets(ids: &[String], drives: &[Drive]) -> Vec<crate::pass::Target> {
    rows(drives)
        .into_iter()
        .filter(|r| ids.iter().any(|i| i.eq_ignore_ascii_case(&r.id)))
        .flat_map(|r| r.paths.into_iter().map(move |path| crate::pass::Target { path, on_system_drive: r.on_system_drive }))
        .collect()
}

/// A folder given on the command line: allowed anywhere on a drive without Windows, and only
/// inside the safe folders on a drive with it.
pub fn allowed_folder(path: &Path, drives: &[Drive]) -> Option<crate::pass::Target> {
    let path = std::fs::canonicalize(path).ok()?;
    let plain = PathBuf::from(path.to_string_lossy().trim_start_matches("\\\\?\\").to_string());
    let letter = plain.to_string_lossy().chars().next()?.to_ascii_uppercase();
    let drive = drives.iter().find(|d| d.letter == letter)?;
    if !drive.system {
        return Some(crate::pass::Target { path: plain, on_system_drive: false });
    }
    let inside = drive.folders.iter().flat_map(|f| &f.paths).any(|p| plain.starts_with(p));
    inside.then_some(crate::pass::Target { path: plain, on_system_drive: true })
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else if v < 10.0 { format!("{v:.1} {}", UNITS[u]) } else { format!("{v:.0} {}", UNITS[u]) }
}
