//! Per-file CompactOS compression through the Windows Overlay Filter, the same as `compact /exe`.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows::Win32::Foundation::HANDLE;
use windows::core::BOOL;
use windows::Win32::Storage::FileSystem::{
    FILE_PROVIDER_COMPRESSION_LZX, GetCompressedFileSizeW, INVALID_FILE_SIZE, WOF_FILE_COMPRESSION_INFO_V1,
    WOF_PROVIDER_FILE, WofIsExternalFile, WofSetFileDataLocation,
};
use windows::core::PCWSTR;

/// HRESULT_FROM_WIN32(ERROR_COMPRESSION_NOT_BENEFICIAL): the file doesn't get smaller.
const NOT_BENEFICIAL: i32 = 0x8007_0158_u32 as i32;

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_DELETE: u32 = 0x4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Plain,
    /// Compressed by WOF; the number is the algorithm (1 = LZX).
    Wof(u32),
    /// Backed by something other than per-file compression (a WIM image).
    OtherProvider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Compressed,
    NotBeneficial,
}

pub fn wide(path: &Path) -> Vec<u16> {
    let s = path.as_os_str();
    let mut v: Vec<u16> = Vec::with_capacity(s.len() + 8);
    // Verbatim prefix so paths past MAX_PATH work.
    let raw: Vec<u16> = s.encode_wide().collect();
    let starts_verbatim = raw.starts_with(&['\\' as u16, '\\' as u16, '?' as u16, '\\' as u16]);
    if !starts_verbatim && raw.len() >= 3 && raw[1] == ':' as u16 {
        v.extend("\\\\?\\".encode_utf16());
    }
    v.extend(raw);
    v.push(0);
    v
}

pub fn state(path: &Path) -> std::io::Result<State> {
    let w = wide(path);
    let mut external = BOOL(0);
    let mut provider = 0u32;
    let mut info = WOF_FILE_COMPRESSION_INFO_V1::default();
    let mut len = std::mem::size_of_val(&info) as u32;
    unsafe {
        WofIsExternalFile(
            PCWSTR(w.as_ptr()),
            Some(&mut external),
            Some(&mut provider),
            Some((&mut info as *mut WOF_FILE_COMPRESSION_INFO_V1).cast()),
            Some(&mut len),
        )
    }
    .map_err(io_error)?;
    if !external.as_bool() {
        return Ok(State::Plain);
    }
    if provider == WOF_PROVIDER_FILE {
        Ok(State::Wof(info.Algorithm))
    } else {
        Ok(State::OtherProvider)
    }
}

/// Bytes the file takes on disk.
pub fn size_on_disk(path: &Path) -> Option<u64> {
    let w = wide(path);
    let mut high = 0u32;
    let low = unsafe { GetCompressedFileSizeW(PCWSTR(w.as_ptr()), Some(&mut high)) };
    if low == INVALID_FILE_SIZE && std::io::Error::last_os_error().raw_os_error() != Some(0) {
        return None;
    }
    Some(((high as u64) << 32) | low as u64)
}

/// Compresses one file with LZX. Fails when another program has it open for writing.
pub fn compress(path: &Path) -> std::io::Result<Outcome> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)?;
    let info = WOF_FILE_COMPRESSION_INFO_V1 { Algorithm: FILE_PROVIDER_COMPRESSION_LZX, Flags: 0 };
    let r = unsafe {
        WofSetFileDataLocation(
            HANDLE(file.as_raw_handle()),
            WOF_PROVIDER_FILE,
            (&info as *const WOF_FILE_COMPRESSION_INFO_V1).cast(),
            std::mem::size_of::<WOF_FILE_COMPRESSION_INFO_V1>() as u32,
        )
    };
    match r {
        Ok(()) => Ok(Outcome::Compressed),
        Err(e) if e.code().0 == NOT_BENEFICIAL => Ok(Outcome::NotBeneficial),
        Err(e) => Err(io_error(e)),
    }
}

/// Turns an HRESULT that wraps a Win32 error back into that error, so messages read normally.
fn io_error(e: windows::core::Error) -> std::io::Error {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        std::io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        std::io::Error::other(e)
    }
}
