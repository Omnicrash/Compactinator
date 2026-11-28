//! Windows: drives, CompactOS (WOF) compression, the scheduled task and process priority.

pub mod drives;
pub mod pass;
pub mod priority;
pub mod schedule;
pub mod wof;

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub use drives::drives;

pub fn data_dir() -> PathBuf {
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
