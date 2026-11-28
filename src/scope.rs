//! Which drives and folders can be compressed. Finding them is per platform (`platform::drives`).

use std::path::{Path, PathBuf};

pub use crate::platform::drives;

/// Joins a drive id and a folder label into a row id: `C:\\AppData` on Windows.
#[cfg(windows)]
const ROW_SEP: &str = "\\";
#[cfg(not(windows))]
const ROW_SEP: &str = "|";

#[derive(Debug, Clone)]
pub struct Drive {
    /// Stable name: `C:` on Windows, the mount point on a Mac.
    pub id: String,
    /// What the drive's badge shows.
    pub badge: String,
    pub label: String,
    pub root: PathBuf,
    pub size: u64,
    pub free: u64,
    /// Holds the operating system, so only the folders in `folders` are offered.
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
    /// The row id for the whole drive: `D:\\` on Windows.
    pub fn whole_id(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    pub fn folder_id(&self, label: &str) -> String {
        format!("{}{ROW_SEP}{label}", self.id)
    }

    /// The row ids a drive's card stands for: its folders, or the whole drive.
    pub fn row_ids(&self) -> Vec<String> {
        if self.folders.is_empty() { vec![self.whole_id()] } else { self.folders.iter().map(|f| self.folder_id(&f.label)).collect() }
    }

    /// The key its background check is saved under.
    pub fn stats_key(&self) -> String {
        self.whole_id().to_lowercase()
    }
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
        if !d.folders.is_empty() {
            for f in &d.folders {
                out.push(Row { id: d.folder_id(&f.label), paths: f.paths.clone(), on_system_drive: true });
            }
        } else {
            out.push(Row { id: d.whole_id(), paths: vec![d.root.clone()], on_system_drive: d.system });
        }
    }
    out
}

/// Turns picked rows into pass targets. Ids that no longer match a row are dropped.
pub fn targets(ids: &[String], drives: &[Drive]) -> Vec<crate::pass::Target> {
    rows(drives)
        .into_iter()
        .filter(|r| ids.iter().any(|i| picks_row(i, r)))
        .flat_map(|r| r.paths.into_iter().map(move |path| crate::pass::Target { path, on_system_drive: r.on_system_drive }))
        .collect()
}

/// Whether a saved id picks a row. A whole-drive row is also picked by an older folder id on that
/// drive (`C:\\AppData` from when the Windows drive had folder rows), so saved picks carry over.
pub fn picks_row(id: &str, row: &Row) -> bool {
    id.eq_ignore_ascii_case(&row.id)
        || (row.on_system_drive && row.paths.len() == 1 && row.paths[0].to_string_lossy() == row.id && id.to_lowercase().starts_with(&row.id.to_lowercase()))
}

/// A folder given on the command line: allowed anywhere on a drive without Windows, and only
/// inside the safe folders on a drive with it.
pub fn allowed_folder(path: &Path, drives: &[Drive]) -> Option<crate::pass::Target> {
    let path = std::fs::canonicalize(path).ok()?;
    let plain = PathBuf::from(path.to_string_lossy().trim_start_matches("\\\\?\\").to_string());
    // The drive with the longest root the path is under: on a Mac `/Volumes/X` beats `/`.
    let drive = drives
        .iter()
        .filter(|d| plain.to_string_lossy().to_lowercase().starts_with(&d.whole_id().to_lowercase()))
        .max_by_key(|d| d.whole_id().len())?;
    if !drive.system {
        return Some(crate::pass::Target { path: plain, on_system_drive: false });
    }
    #[cfg(windows)]
    if drive.folders.is_empty() {
        return crate::platform::system_path_allowed(&drive.root, &plain).then_some(crate::pass::Target { path: plain, on_system_drive: true });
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
