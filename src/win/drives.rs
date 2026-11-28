//! Which drives and folders can be compressed: Windows drives.

use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::core::PCWSTR;

use crate::scope::Drive;

const DRIVE_FIXED: u32 = 3;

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
        // The Windows drive is one row too: the pass leaves out Windows' own parts (`win::pass`).
        let folders = Vec::new();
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

/// Folders at the top of the Windows drive a pass never enters: Windows' own, boot and recovery
/// data, and protected Store and Xbox game installs. Folders starting with `$` and hidden or system
/// folders are left out too, and so are files lying in the root itself.
pub const WINDOWS_ROOT_DIRS: [&str; 10] = [
    "Windows",
    "ProgramData",
    "Recovery",
    "Boot",
    "EFI",
    "PerfLogs",
    "Config.Msi",
    "System Volume Information",
    "WindowsApps",
    "XboxGames",
];

/// Whether a folder right under the Windows drive's root may be compressed.
pub fn allowed_root_dir(name: &str, attributes: u32) -> bool {
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    !name.starts_with('$')
        && attributes & (HIDDEN | SYSTEM) == 0
        && !WINDOWS_ROOT_DIRS.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// For a folder given on the command line: on the Windows drive, inside an allowed top folder.
pub fn system_path_allowed(root: &Path, path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    let Ok(rest) = path.strip_prefix(root) else { return false };
    let Some(top) = rest.components().next() else { return false };
    let top_path = root.join(top);
    let attrs = std::fs::symlink_metadata(&top_path).map_or(0, |m| m.file_attributes());
    allowed_root_dir(&top.as_os_str().to_string_lossy(), attrs)
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}
