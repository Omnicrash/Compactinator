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

/// Above this size a file is test-compressed in samples first: compressing a big file that won't
/// shrink takes minutes, can't be interrupted, and holds up Stop.
pub const SAMPLE_ABOVE: u64 = 16 << 20;
const SAMPLE_SIZE: usize = 1 << 20;
/// One slice per GB, between 8 and 64: a 70 GB archive is read in 64 places.
fn samples_for(len: u64) -> u64 {
    (len >> 30).clamp(8, 64)
}
/// Windows' LZX compresses a file in independent 32 KB pieces; the samples are tested the same way,
/// so they predict what it will save.
const CHUNK: usize = 32 << 10;
/// A file is worth compressing when its samples predict at least 5% savings, or at least 1 GB:
/// on a 70 GB archive, 2% is still 1.4 GB.
const SAMPLE_WORTH_IT: f64 = 0.95;
const WORTH_IT_BYTES: f64 = (1u64 << 30) as f64;

/// Compresses 1 MB samples spread through the whole file (8 to 64 of them, one per GB), in 32 KB
/// pieces, with the Windows compression API, and tells whether the file looks worth compressing.
pub fn looks_compressible(path: &Path, len: u64) -> std::io::Result<bool> {
    let ratio = sample_ratio(path, len)?;
    Ok(ratio < SAMPLE_WORTH_IT || (1.0 - ratio) * len as f64 >= WORTH_IT_BYTES)
}

/// What fraction of their size the samples compress to (1.0 = no gain).
pub fn sample_ratio(path: &Path, len: u64) -> std::io::Result<f64> {
    use std::io::{Read, Seek, SeekFrom};
    use windows::Win32::Storage::Compression::{
        COMPRESS_ALGORITHM_XPRESS_HUFF, COMPRESSOR_HANDLE, CloseCompressor, Compress, CreateCompressor,
    };
    let mut file = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE | 0x2).open(path)?;
    let mut handle = COMPRESSOR_HANDLE::default();
    unsafe { CreateCompressor(COMPRESS_ALGORITHM_XPRESS_HUFF, None, &mut handle) }.map_err(io_error)?;
    let mut input = vec![0u8; SAMPLE_SIZE];
    let mut output = vec![0u8; CHUNK * 2];
    let (mut raw, mut packed) = (0usize, 0usize);
    let last = len.saturating_sub(SAMPLE_SIZE as u64);
    let samples = samples_for(len);
    for i in 0..samples {
        file.seek(SeekFrom::Start(last * i / (samples - 1)))?;
        let n = file.read(&mut input)?;
        for piece in input[..n].chunks(CHUNK) {
            let mut out_len = 0usize;
            let r = unsafe {
                Compress(handle, Some(piece.as_ptr().cast()), piece.len(), Some(output.as_mut_ptr().cast()), output.len(), &mut out_len)
            };
            raw += piece.len();
            // A piece that doesn't shrink is stored as it is.
            packed += if r.is_ok() { out_len.min(piece.len()) } else { piece.len() };
        }
    }
    let _ = unsafe { CloseCompressor(handle) };
    Ok(if raw == 0 { 0.0 } else { packed as f64 / raw as f64 })
}

/// Takes a file back to plain storage, so it can be compressed again with LZX: removes a weaker
/// WOF algorithm (XPRESS) or the old NTFS compression. Needs write access, so it fails, harmlessly,
/// while another program has the file open for writing.
pub fn uncompress(path: &Path, ntfs: bool) -> std::io::Result<()> {
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{FSCTL_DELETE_EXTERNAL_BACKING, FSCTL_SET_COMPRESSION};
    let file = std::fs::OpenOptions::new().read(true).write(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).open(path)?;
    let handle = HANDLE(file.as_raw_handle());
    let r = if ntfs {
        let none: u16 = 0;
        unsafe { DeviceIoControl(handle, FSCTL_SET_COMPRESSION, Some((&none as *const u16).cast()), 2, None, 0, None, None) }
    } else {
        unsafe { DeviceIoControl(handle, FSCTL_DELETE_EXTERNAL_BACKING, None, 0, None, 0, None, None) }
    };
    match r.map_err(io_error) {
        // Opening a WOF file for writing already took it back to plain: nothing left to remove.
        Err(e) if !ntfs && e.raw_os_error() == Some(NOT_EXTERNALLY_BACKED) => {}
        other => other?,
    }
    // The plain data goes to the drive before LZX starts changing the file again.
    file.sync_all()
}

/// ERROR_OBJECT_NOT_EXTERNALLY_BACKED
const NOT_EXTERNALLY_BACKED: i32 = 342;

/// WOF's number for LZX.
pub const LZX: u32 = 1;

/// Compresses a test file the weaker way: with this WOF algorithm, or the old NTFS compression.
#[cfg(test)]
pub fn compress_weaker(path: &Path, algorithm: Option<u32>) -> std::io::Result<()> {
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::FSCTL_SET_COMPRESSION;
    let file = std::fs::OpenOptions::new().read(true).write(algorithm.is_none()).open(path)?;
    let handle = HANDLE(file.as_raw_handle());
    match algorithm {
        Some(algorithm) => {
            let info = WOF_FILE_COMPRESSION_INFO_V1 { Algorithm: algorithm, Flags: 0 };
            let size = std::mem::size_of_val(&info) as u32;
            unsafe { WofSetFileDataLocation(handle, WOF_PROVIDER_FILE, (&info as *const WOF_FILE_COMPRESSION_INFO_V1).cast(), size) }
        }
        None => {
            let default: u16 = 1;
            unsafe { DeviceIoControl(handle, FSCTL_SET_COMPRESSION, Some((&default as *const u16).cast()), 2, None, 0, None, None) }
        }
    }
    .map_err(io_error)
}
