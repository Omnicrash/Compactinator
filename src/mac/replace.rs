//! Replaces one file with its compressed copy, without ever risking the file.
//!
//! Passes run as admin over folders that people own, while apps keep saving files. So:
//! - Nothing is looked up by path twice. The folder is opened once, refusing links anywhere in its
//!   path, and everything after that goes through that open folder. Swapping a folder for a link
//!   can't lead a pass elsewhere.
//! - Only kinds of files the tests cover are touched (`refuse`).
//! - The copy is made in a folder only this account can enter, has to match the original in
//!   everything (`Snapshot`), is on the disk before the swap, and is read back and compared.
//! - The swap exchanges the two files in one step, so the original still exists afterwards. If it
//!   changed or came into use in the meantime, it goes back.

use std::ffi::{CStr, CString, OsString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, BufWriter};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use applesauce_core::compressor::Kind;
use applesauce_core::{BLOCK_SIZE, decmpfs, writer::Writer};
use resource_fork::ResourceFork;

/// Files this small can't get smaller on disk.
pub const MIN_SIZE: u64 = 4096;
/// The format's limit: a compressed file can't be 4 GB or more.
pub const MAX_SIZE: u64 = u32::MAX as u64;
const CHECK_EARLY_ABOVE: u64 = 1 << 20;
/// A copy above this fraction of the file's size isn't worth having.
const GIVE_UP_ABOVE: f64 = 0.995;

const UF_COMPRESSED: u32 = 0x20;
const UF_HIDDEN: u32 = 0x8000;
const SF_DATALESS: u32 = 0x4000_0000;

const O_NOFOLLOW_ANY: c_int = 0x2000_0000;
const RENAME_SWAP: u32 = 0x2;
const RENAME_EXCL: u32 = 0x4;
const ACL_TYPE_EXTENDED: c_int = 0x100;
const XATTR_SHOWCOMPRESSION: c_int = 0x20;
const COPYFILE_XATTR: u32 = 1 << 2;
const PROC_ALL_PIDS: u32 = 1;
const PROC_LISTPIDSPATH_EXCLUDE_EVTONLY: u32 = 2;
const ATTR_CMN_CRTIME: u32 = 0x200;
const ATTR_CMN_MODTIME: u32 = 0x400;
const ATTR_CMN_ACCTIME: u32 = 0x1000;
const ATTR_CMN_ADDEDTIME: u32 = 0x1000_0000;
const RESOURCE_FORK: &str = "com.apple.ResourceFork";

unsafe extern "C" {
    fn renameatx_np(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char, flags: u32) -> c_int;
    fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
    fn acl_set_fd_np(fd: c_int, acl: *mut c_void, kind: c_int) -> c_int;
    fn acl_init(count: c_int) -> *mut c_void;
    fn acl_get_entry(acl: *mut c_void, id: c_int, entry: *mut *mut c_void) -> c_int;
    fn acl_free(acl: *mut c_void) -> c_int;
    fn fcopyfile(from: c_int, to: c_int, state: *mut c_void, flags: u32) -> c_int;
    fn proc_listpidspath(kind: u32, info: u32, path: *const c_char, flags: u32, buf: *mut c_void, size: c_int) -> c_int;
    fn fsetattrlist(fd: c_int, list: *mut c_void, buf: *mut c_void, size: usize, options: u32) -> c_int;
    fn fgetattrlist(fd: c_int, list: *mut c_void, buf: *mut c_void, size: usize, options: u32) -> c_int;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    NotAFile,
    Size,
    HardLink,
    /// A flag outside the tested ones: locked, append-only, protected by the system...
    Flags,
    /// Setuid, setgid or sticky.
    SpecialPermissions,
    Acl,
    /// An extended attribute that macOS changes when it's copied, such as some download markers.
    Attributes,
    ResourceFork,
    AlreadyCompressed,
    CloudOnly,
    OtherVolume,
    InUse,
    /// It changed, or was replaced, while it was being compressed. The newest version stays.
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Compressed { on_disk: u64 },
    NotWorthIt,
    Skipped(Why),
    Stopped,
}

/// Where the tests get to interfere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    BeforeCheck,
    /// Nothing was found using the original; before the last look at it.
    BeforeLastLook,
    BeforeSwap,
    AfterSwap,
    /// After the swap, once nothing was found using the original.
    AfterUseCheck,
    /// Right before the original goes back.
    BeforePutBack,
}

fn check(rc: c_int) -> io::Result<c_int> {
    if rc == -1 { Err(io::Error::last_os_error()) } else { Ok(rc) }
}

/// An error from reading the original, as opposed to anything about our copy.
#[derive(Debug)]
struct Original(&'static str, io::Error);

impl std::fmt::Display for Original {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}: {}", self.0, self.1)
    }
}

impl std::error::Error for Original {}

fn original<T>(what: &'static str, r: io::Result<T>) -> io::Result<T> {
    r.map_err(|e| io::Error::new(e.kind(), Original(what, e)))
}

/// Says what went wrong with the copy. Never taken for a change to the original.
fn copying<T>(what: &'static str, r: io::Result<T>) -> io::Result<T> {
    r.map_err(|e| match e.get_ref() {
        Some(inner) if inner.is::<Original>() => e,
        _ => io::Error::new(e.kind(), format!("{what}: {e}")),
    })
}

fn cstring(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn open_at(dir: RawFd, name: &CStr, flags: c_int, mode: c_int) -> io::Result<File> {
    let fd = check(unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC, mode) })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Opens someone's file to read, never through a link and never waiting (a pipe would).
/// While another program saves into a compressed file, macOS decompresses it first, and opening it
/// at that moment can fail. So those errors get a few more tries; one that stays is reported.
fn open_file(dir: &File, name: &CStr) -> io::Result<File> {
    const TRIES: u32 = 10;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    for tried in 0..TRIES {
        match open_at(dir.as_raw_fd(), name, flags, 0) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOATTR | libc::EIO)) => {
                #[cfg(test)]
                println!("OPENING AGAIN, try {}: {e}", tried + 1);
                std::thread::sleep(Duration::from_millis(5 << tried.min(5)));
            }
            other => return other,
        }
    }
    open_at(dir.as_raw_fd(), name, flags, 0)
}

/// Opens a folder, refusing a link anywhere in its path.
fn open_dir(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = cstring(path.as_os_str().as_bytes())?;
    open_at(libc::AT_FDCWD, &path, libc::O_RDONLY | libc::O_DIRECTORY | O_NOFOLLOW_ANY, 0)
}

fn stat(file: &File) -> io::Result<libc::stat> {
    let mut st = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstat(file.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// Which file a name in an open folder stands for right now (device and inode).
fn id_at(dir: &File, name: &CStr) -> io::Result<(i64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(id(&st))
}

fn id(st: &libc::stat) -> (i64, u64) {
    (st.st_dev as i64, st.st_ino)
}

/// Swaps a file in `dir` with the one in the scratch folder and keeps the folder's date: the swap
/// changes it, but nothing in the folder changed for the person.
fn swap_in(scratch: &Scratch, temp: &CStr, dir: &File, name: &CStr) -> io::Result<()> {
    // One at a time, or a date another swap just changed would be put back.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let folder = stat(dir)?;
    swap(&scratch.dir, temp, dir, name)?;
    let _ = set_times(dir, ATTR_CMN_MODTIME, &mut [timespec(folder.st_mtime, folder.st_mtime_nsec)]);
    Ok(())
}

fn swap(a_dir: &File, a: &CStr, b_dir: &File, b: &CStr) -> io::Result<()> {
    check(unsafe { renameatx_np(a_dir.as_raw_fd(), a.as_ptr(), b_dir.as_raw_fd(), b.as_ptr(), RENAME_SWAP) }).map(|_| ())
}

fn has_acl(file: &File) -> io::Result<bool> {
    unsafe {
        let acl = acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED);
        if acl.is_null() {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENOENT) { Ok(false) } else { Err(e) };
        }
        let mut entry = std::ptr::null_mut();
        let any = acl_get_entry(acl, 0, &mut entry) == 0;
        acl_free(acl);
        Ok(any)
    }
}

fn clear_acl(file: &File) -> io::Result<()> {
    unsafe {
        let empty = acl_init(1);
        if empty.is_null() {
            return Err(io::Error::last_os_error());
        }
        let r = check(acl_set_fd_np(file.as_raw_fd(), empty, ACL_TYPE_EXTENDED));
        acl_free(empty);
        r.map(|_| ())
    }
}

/// Every extended attribute with its value, sorted by name; the compressed data itself left out.
/// Other programs can change them between listing and reading: then it starts over.
fn xattrs(file: &File) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    for _ in 0..20 {
        match read_xattrs(file) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOATTR | libc::ERANGE)) => {}
            other => return other,
        }
    }
    read_xattrs(file)
}

fn read_xattrs(file: &File) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let fd = file.as_raw_fd();
    let size = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, XATTR_SHOWCOMPRESSION) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut names = vec![0u8; size as usize];
    let size = unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len(), XATTR_SHOWCOMPRESSION) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    names.truncate(size as usize);
    let mut out = Vec::new();
    for name in names.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        if is_compressed_data(name) {
            continue;
        }
        let c = cstring(name)?;
        let len = unsafe { libc::fgetxattr(fd, c.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
        if len < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut value = vec![0u8; len as usize];
        let got = unsafe { libc::fgetxattr(fd, c.as_ptr(), value.as_mut_ptr().cast(), value.len(), 0, 0) };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        if got != len {
            return Err(io::Error::from_raw_os_error(libc::ERANGE));
        }
        out.push((name.to_vec(), value));
    }
    out.sort();
    Ok(out)
}

fn is_compressed_data(name: &[u8]) -> bool {
    name == decmpfs::XATTR_NAME.to_bytes() || name == RESOURCE_FORK.as_bytes()
}

fn has_compressed_data(file: &File) -> bool {
    [decmpfs::XATTR_NAME.to_owned(), CString::new(RESOURCE_FORK).unwrap()].iter().any(|n| unsafe {
        libc::fgetxattr(file.as_raw_fd(), n.as_ptr(), std::ptr::null_mut(), 0, 0, XATTR_SHOWCOMPRESSION) >= 0
    })
}

/// Everything about a file that has to be the same afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    size: i64,
    owner: (u32, u32),
    mode: u32,
    /// Without the "compressed" flag, the one difference there should be.
    flags: u32,
    modified: (i64, i64),
    created: (i64, i64),
    acl: bool,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Snapshot {
    fn of(file: &File) -> io::Result<Snapshot> {
        let st = stat(file)?;
        Ok(Snapshot {
            size: st.st_size,
            owner: (st.st_uid, st.st_gid),
            mode: st.st_mode as u32,
            flags: st.st_flags & !UF_COMPRESSED,
            modified: (st.st_mtime, st.st_mtime_nsec),
            created: (st.st_birthtime, st.st_birthtime_nsec),
            acl: has_acl(file)?,
            xattrs: xattrs(file)?,
        })
    }
}

/// Only what the tests cover gets compressed; anything else is left alone.
fn refuse(st: &libc::stat, volume: i64) -> Option<Why> {
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        Some(Why::NotAFile)
    } else if st.st_flags & SF_DATALESS != 0 {
        Some(Why::CloudOnly)
    } else if st.st_flags & UF_COMPRESSED != 0 {
        Some(Why::AlreadyCompressed)
    } else if st.st_flags & !UF_HIDDEN != 0 {
        Some(Why::Flags)
    } else if st.st_mode as u32 & 0o7000 != 0 {
        Some(Why::SpecialPermissions)
    } else if st.st_nlink != 1 {
        Some(Why::HardLink)
    } else if st.st_size as u64 <= MIN_SIZE || st.st_size as u64 >= MAX_SIZE {
        Some(Why::Size)
    } else if st.st_dev as i64 != volume {
        Some(Why::OtherVolume)
    } else {
        None
    }
}

/// Whether another program has the file open or loaded (a running app or library counts). As admin
/// this sees every program. Fails rather than guesses.
fn in_use(file: &File) -> io::Result<bool> {
    let mut path = [0 as c_char; libc::PATH_MAX as usize];
    check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) })?;
    let mut pids = vec![0i32; 4096];
    let size = (pids.len() * size_of::<i32>()) as c_int;
    let got = check(unsafe {
        proc_listpidspath(PROC_ALL_PIDS, 0, path.as_ptr(), PROC_LISTPIDSPATH_EXCLUDE_EVTONLY, pids.as_mut_ptr().cast(), size)
    })?;
    let me = std::process::id() as i32;
    Ok(pids[..got as usize / size_of::<i32>()].iter().any(|&p| p != 0 && p != me))
}

#[repr(C)]
#[derive(Default)]
struct AttrList {
    count: u16,
    reserved: u16,
    common: u32,
    rest: [u32; 4],
}

impl AttrList {
    fn common(common: u32) -> AttrList {
        AttrList { count: 5, common, ..Default::default() }
    }
}

fn set_times(file: &File, common: u32, times: &mut [libc::timespec]) -> io::Result<()> {
    let mut list = AttrList::common(common);
    let r = unsafe {
        fsetattrlist(file.as_raw_fd(), (&raw mut list).cast(), times.as_mut_ptr().cast(), size_of_val(times), 0)
    };
    check(r).map(|_| ())
}

#[repr(C, packed(4))]
struct AddedTime {
    len: u32,
    time: libc::timespec,
}

/// When the file was added to its folder; the Finder sorts Downloads by it.
fn added_time(file: &File) -> Option<libc::timespec> {
    let mut list = AttrList::common(ATTR_CMN_ADDEDTIME);
    let mut buf: AddedTime = unsafe { std::mem::zeroed() };
    let r = unsafe {
        fgetattrlist(file.as_raw_fd(), (&raw mut list).cast(), (&raw mut buf).cast(), size_of::<AddedTime>(), 0)
    };
    (r == 0 && buf.len as usize == size_of::<AddedTime>()).then_some(buf.time)
}

fn timespec(sec: i64, nsec: i64) -> libc::timespec {
    libc::timespec { tv_sec: sec, tv_nsec: nsec }
}

/// A copy that was only just created, always empty.
const NEW: &str = "new-";
/// A copy, with its own inode in its name (`tmp-<inode>-<number>`). After the swap the original is
/// under this name, with another inode: that's how `clear` tells them apart.
const TEMP: &str = "tmp-";
/// Next to a copy while it's in work: the path of the file it's for, so that after a kill it's
/// known where what's left belongs.
const NOTE: &str = ".path";
/// A file both sides changed at once, so neither is thrown away. Never cleaned up.
const KEPT: &str = "kept-";

/// The folder copies are made in: on the same volume as the files, and only this account can enter
/// it. Copies can't be tampered with there, and don't pick up access rules from their folder.
pub struct Scratch {
    dir: File,
    volume: i64,
}

impl Scratch {
    /// Opens or creates `name` in `parent`. Refuses one that's a link, someone else's or open to
    /// others.
    pub fn open(parent: &Path, name: &str) -> io::Result<Scratch> {
        let parent = open_dir(parent)?;
        let name = cstring(name.as_bytes())?;
        if let Err(e) = check(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) })
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        let dir = open_at(parent.as_raw_fd(), &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, 0)?;
        let st = stat(&dir)?;
        if st.st_uid != unsafe { libc::geteuid() } || st.st_mode as u32 & 0o077 != 0 {
            return Err(io::Error::other("the folder for temporary copies isn't private"));
        }
        if has_acl(&dir)? {
            clear_acl(&dir)?;
        }
        Ok(Scratch { volume: st.st_dev as i64, dir })
    }

    pub fn volume(&self) -> i64 {
        self.volume
    }

    /// Removes what a killed pass left behind: copies, and originals whose compressed copy is in
    /// place. Anything else may be the newest version of a file, so it's put aside. Returns a
    /// message for each of those. Only while holding the pass lock.
    pub fn clear(&self) -> io::Result<Vec<String>> {
        let mut messages = Vec::new();
        let names = self.entries()?;
        for name in names.iter().filter(|n| !n.to_bytes().ends_with(NOTE.as_bytes())) {
            let text = name.to_string_lossy();
            if text.starts_with(NEW) {
                self.remove(name)?;
                continue;
            }
            let Some(rest) = text.strip_prefix(TEMP) else { continue };
            let inode: Option<u64> = rest.split('-').next().and_then(|n| n.parse().ok());
            if inode == Some(id_at(&self.dir, name)?.1) {
                self.remove(name)?;
                continue;
            }
            let path = self.read_note(name);
            match path.as_deref().zip(inode).map_or(Ok(Leftover::Unknown), |(p, i)| self.leftover(name, p, i)) {
                Ok(Leftover::Duplicate) => self.remove(name)?,
                // Looked at again by the next pass.
                Ok(Leftover::InUse) => {}
                Ok(Leftover::Unknown) | Err(_) => {
                    let kept = self.put_aside(name)?;
                    let file = path.map_or("a file".into(), |p| p.display().to_string());
                    messages.push(format!("{file}: another version from an interrupted pass was kept as {kept}"));
                }
            }
        }
        // Notes whose file is gone.
        let left = self.entries()?;
        for note in left.iter().filter(|n| n.to_bytes().ends_with(NOTE.as_bytes())) {
            let of = &note.to_bytes()[..note.to_bytes().len() - NOTE.len()];
            if !left.iter().any(|n| n.to_bytes() == of) {
                check(unsafe { libc::unlinkat(self.dir.as_raw_fd(), note.as_ptr(), 0) })?;
            }
        }
        Ok(messages)
    }

    /// What a swapped-out file is: a duplicate only when its own compressed copy, the one with
    /// `inode`, is in its place with the same contents.
    fn leftover(&self, name: &CStr, path: &Path, inode: u64) -> io::Result<Leftover> {
        let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) else {
            return Ok(Leftover::Unknown);
        };
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let left = open_at(self.dir.as_raw_fd(), name, flags, 0)?;
        // First, for the same reason as after a swap.
        if in_use(&left)? {
            return Ok(Leftover::InUse);
        }
        let dir = open_dir(parent)?;
        let placed = open_file(&dir, &cstring(file_name.as_bytes())?)?;
        let (a, b) = (stat(&left)?, stat(&placed)?);
        let same = id(&b) == (self.volume, inode)
            && b.st_flags & UF_COMPRESSED != 0
            && a.st_mode & libc::S_IFMT == libc::S_IFREG
            && Snapshot::of(&left)? == Snapshot::of(&placed)?
            && same_contents(&left, &placed, a.st_size as u64, &|| false)? == Some(true);
        Ok(if same { Leftover::Duplicate } else { Leftover::Unknown })
    }

    fn note_of(name: &CStr) -> io::Result<CString> {
        cstring(&[name.to_bytes(), NOTE.as_bytes()].concat())
    }

    /// On the disk before the swap, so it's there after a crash as well.
    fn write_note(&self, name: &CStr, path: &Path) -> io::Result<()> {
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
        let note = open_at(self.dir.as_raw_fd(), &Self::note_of(name)?, flags, 0o600)?;
        note.write_all_at(path.as_os_str().as_bytes(), 0)?;
        check(unsafe { libc::fsync(note.as_raw_fd()) }).map(|_| ())
    }

    fn read_note(&self, name: &CStr) -> Option<PathBuf> {
        use std::io::Read;
        let note = open_at(self.dir.as_raw_fd(), &Self::note_of(name).ok()?, libc::O_RDONLY | libc::O_NOFOLLOW, 0);
        let mut path = Vec::new();
        note.ok()?.read_to_end(&mut path).ok()?;
        (!path.is_empty()).then(|| OsString::from_vec(path).into())
    }

    /// Removes a file and its note, if it has one.
    fn remove(&self, name: &CStr) -> io::Result<()> {
        check(unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) })?;
        if let Ok(note) = Self::note_of(name) {
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), note.as_ptr(), 0) };
        }
        Ok(())
    }

    /// Renames it to something `clear` never touches, without replacing anything.
    fn put_aside(&self, name: &CStr) -> io::Result<String> {
        let dir = self.dir.as_raw_fd();
        let base = name.to_string_lossy().replacen(TEMP, KEPT, 1);
        for n in 0..1000 {
            let kept = if n == 0 { base.clone() } else { format!("{base}-{n}") };
            let to = cstring(kept.as_bytes())?;
            match check(unsafe { renameatx_np(dir, name.as_ptr(), dir, to.as_ptr(), RENAME_EXCL) }) {
                Ok(_) => {
                    if let (Ok(from), Ok(to)) = (Self::note_of(name), Self::note_of(&to)) {
                        unsafe { renameatx_np(dir, from.as_ptr(), dir, to.as_ptr(), RENAME_EXCL) };
                    }
                    return Ok(kept);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    fn entries(&self) -> io::Result<Vec<CString>> {
        let fd = open_at(self.dir.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        let mut out = Vec::new();
        unsafe {
            let d = libc::fdopendir(std::os::fd::IntoRawFd::into_raw_fd(fd));
            if d.is_null() {
                return Err(io::Error::last_os_error());
            }
            loop {
                let e = libc::readdir(d);
                if e.is_null() {
                    break;
                }
                let name = CStr::from_ptr((*e).d_name.as_ptr());
                if name != c"." && name != c".." {
                    out.push(name.to_owned());
                }
            }
            libc::closedir(d);
        }
        Ok(out)
    }

    /// Whether this volume can exchange two files in one step.
    pub fn can_swap(&self) -> io::Result<()> {
        let (a, b) = (self.temp()?, self.temp()?);
        swap(&self.dir, &a.name, &self.dir, &b.name)
    }

    fn temp(&self) -> io::Result<Temp<'_>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Relaxed));
        let dir = self.dir.as_raw_fd();
        let new = cstring(format!("{NEW}{number}").as_bytes())?;
        let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
        let mut temp = Temp { scratch: self, file: open_at(dir, &new, flags, 0o600)?, name: new, keep: false };
        let name = cstring(format!("{TEMP}{}-{number}", stat(&temp.file)?.st_ino).as_bytes())?;
        check(unsafe { renameatx_np(dir, temp.name.as_ptr(), dir, name.as_ptr(), RENAME_EXCL) })?;
        temp.name = name;
        Ok(temp)
    }
}

/// A name in the scratch folder: first the copy, and after the swap the original. Whatever is
/// there goes away with this, unless it's kept.
struct Temp<'a> {
    scratch: &'a Scratch,
    name: CString,
    /// The compressed copy, wherever it is.
    file: File,
    keep: bool,
}

impl Temp<'_> {
    /// Neither version can be thrown away: puts the one here aside for good.
    fn keep(&mut self, original: &Path) -> io::Error {
        self.keep = true;
        match self.scratch.put_aside(&self.name) {
            Ok(kept) => io::Error::other(format!("{} changed twice at once; the other version was kept as {kept}", original.display())),
            Err(e) => io::Error::other(format!("{} changed twice at once; the other version is still {} ({e})", original.display(), self.name.to_string_lossy())),
        }
    }
}

impl Drop for Temp<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = self.scratch.remove(&self.name);
        }
    }
}

enum Leftover {
    Duplicate,
    InUse,
    Unknown,
}

/// Compresses the file at `path`. `worth_it` gets the open file and its size and decides whether
/// to try; `stop` is asked before every block. On any error or doubt the file stays as it was.
pub fn compress(
    path: &Path,
    scratch: &Scratch,
    worth_it: &dyn Fn(&File, u64) -> io::Result<bool>,
    stop: &dyn Fn() -> bool,
    hook: &dyn Fn(Step),
) -> io::Result<Outcome> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let dir = copying("opening the folder", open_dir(parent))?;
    let name = cstring(name.as_bytes())?;
    let file = match open_file(&dir, &name) {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(Outcome::Skipped(Why::NotAFile)),
        other => copying("opening the file", other)?,
    };
    let first = copying("reading the file's status", stat(&file))?;
    if let Some(why) = refuse(&first, scratch.volume) {
        return Ok(Outcome::Skipped(why));
    }
    match replace(path, scratch, &dir, &name, &file, &first, worth_it, stop, hook) {
        // Reading a file another program is saving at that moment can fail, for instance while
        // macOS decompresses it to be written to. Only for reads of the original, before the swap,
        // and only when it really did change: anything about the copy stays an error.
        Err(e) if e.get_ref().is_some_and(|i| i.is::<Original>()) && !same_file(&file, &first)? => {
            #[cfg(test)]
            println!("CHANGED WHILE READ: {e}");
            Ok(Outcome::Skipped(Why::Changed))
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn replace(
    path: &Path,
    scratch: &Scratch,
    dir: &File,
    name: &CStr,
    file: &File,
    first: &libc::stat,
    worth_it: &dyn Fn(&File, u64) -> io::Result<bool>,
    stop: &dyn Fn() -> bool,
    hook: &dyn Fn(Step),
) -> io::Result<Outcome> {
    if has_compressed_data(file) {
        return Ok(Outcome::Skipped(Why::ResourceFork));
    }
    let before = original("reading the file's details", Snapshot::of(file))?;
    if before.acl {
        return Ok(Outcome::Skipped(Why::Acl));
    }
    let size = first.st_size as u64;
    // This check takes longer than compressing a small file. It's always done around the swap;
    // here it only saves the work.
    if size > CHECK_EARLY_ABOVE && copying("checking for use", in_use(file))? {
        return Ok(Outcome::Skipped(Why::InUse));
    }
    let added = added_time(file);
    if !original("reading samples", worth_it(file, size))? {
        return Ok(Outcome::NotWorthIt);
    }

    // The copy, with everything but its place.
    let mut temp = copying("making the copy", scratch.temp())?;
    // Reads the original and writes the copy, so it isn't taken for either.
    copying("copying the attributes", check(unsafe {
        fcopyfile(file.as_raw_fd(), temp.file.as_raw_fd(), std::ptr::null_mut(), COPYFILE_XATTR)
    }))?;
    if copying("reading the copy's attributes", xattrs(&temp.file))? != before.xattrs {
        return Ok(Outcome::Skipped(if same_file(file, first)? { Why::Attributes } else { Why::Changed }));
    }
    match copying("writing the copy", write_compressed(file, &temp.file, size, stop))? {
        Written::Done => {}
        Written::NotWorthIt => return Ok(Outcome::NotWorthIt),
        Written::Short => return Ok(Outcome::Skipped(Why::Changed)),
        Written::Stopped => return Ok(Outcome::Stopped),
    }
    let fd = temp.file.as_raw_fd();
    copying("setting the copy's owner", check(unsafe { libc::fchown(fd, first.st_uid, first.st_gid) }))?;
    copying("setting the copy's permissions", check(unsafe { libc::fchmod(fd, first.st_mode & 0o777) }))?;
    copying("setting the copy's flags", check(unsafe { libc::fchflags(fd, first.st_flags | UF_COMPRESSED) }))?;
    let copy = copying("reading the copy's status", stat(&temp.file))?;
    if copy.st_flags & UF_COMPRESSED == 0 {
        return Err(io::Error::other("macOS didn't accept the compressed copy"));
    }
    if copy.st_blocks >= first.st_blocks {
        return Ok(Outcome::NotWorthIt);
    }

    // Read back from the disk, not from memory, and compared with the original.
    copying("writing the copy to the disk", check(unsafe { libc::fsync(fd) }))?;
    let reread = open_at(scratch.dir.as_raw_fd(), &temp.name, libc::O_RDONLY | libc::O_NOFOLLOW, 0);
    match copying("reading the copy back", reread.and_then(|c| same_contents(file, &c, size, stop)))? {
        Some(true) => {}
        Some(false) if same_file(file, first)? => return Err(io::Error::other("the compressed copy read back differently")),
        Some(false) => return Ok(Outcome::Skipped(Why::Changed)),
        None => return Ok(Outcome::Stopped),
    }
    let dates = set_times(
        &temp.file,
        ATTR_CMN_CRTIME | ATTR_CMN_MODTIME | ATTR_CMN_ACCTIME,
        &mut [
            timespec(first.st_birthtime, first.st_birthtime_nsec),
            timespec(first.st_mtime, first.st_mtime_nsec),
            timespec(first.st_atime, first.st_atime_nsec),
        ],
    );
    copying("setting the copy's dates", dates)?;
    let after = copying("reading the copy's details", Snapshot::of(&temp.file))?;
    if after != before {
        // A save between the first looks at the file isn't the copy's fault.
        if !same_file(file, first)? {
            return Ok(Outcome::Skipped(Why::Changed));
        }
        return Err(io::Error::other(format!("the copy didn't keep everything ({})", difference(&before, &after))));
    }
    copying("writing the note", scratch.write_note(&temp.name, path))?;
    // Asks the drive itself to write everything out; a plain fsync on a Mac doesn't.
    copying("writing everything to the drive", check(unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) }))?;

    // The name has to still stand for the very file that was copied, untouched and unused.
    hook(Step::BeforeCheck);
    // Looked at again after the in-use check: that takes long enough for a save to slip in, and
    // after the swap, programs would get the older version until it's put back.
    let in_place = || -> io::Result<bool> {
        Ok(same_file(file, first)? && id_at(dir, name).ok() == Some(id(first)))
    };
    if !copying("checking the place", in_place())? {
        return Ok(Outcome::Skipped(Why::Changed));
    }
    if copying("checking for use", in_use(file))? {
        return Ok(Outcome::Skipped(Why::InUse));
    }
    hook(Step::BeforeLastLook);
    if !copying("checking the place", in_place())? {
        return Ok(Outcome::Skipped(Why::Changed));
    }
    hook(Step::BeforeSwap);
    match swap_in(scratch, &temp.name, dir, name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Skipped(Why::Changed)),
        other => copying("swapping the files", other)?,
    }
    hook(Step::AfterSwap);

    // The original is safe in the scratch folder now. It's only thrown away when it really is the
    // file that was copied, unchanged, with no program holding on to it.
    let why = match still_original(file, first, &before, scratch, &temp.name, hook) {
        Ok(None) => {
            // Set by the swap, so it can only go back now. No other date is touched here: the file
            // may have been saved again already.
            if let Some(t) = added {
                let _ = set_times(&temp.file, ATTR_CMN_ADDEDTIME, &mut [t]);
            }
            return Ok(Outcome::Compressed { on_disk: copy.st_blocks as u64 * 512 });
        }
        Ok(Some(why)) => Ok(Outcome::Skipped(why)),
        Err(e) => copying("checking the original after the swap", Err(e)),
    };
    put_back(&mut temp, &copy, &before, dir, name, path, hook)?;
    why
}

fn still_original(
    file: &File,
    first: &libc::stat,
    before: &Snapshot,
    scratch: &Scratch,
    name: &CStr,
    hook: &dyn Fn(Step),
) -> io::Result<Option<Why>> {
    let changed = || -> io::Result<bool> {
        Ok(id_at(&scratch.dir, name)? != id(first)
            || stat(file)?.st_nlink != 1
            || Snapshot::of(file)? != *before)
    };
    // WARN: changes, then use, then changes again. The first look is quick, so a save that just
    // beat the swap goes back at once, instead of programs getting the older version meanwhile.
    // The last one has to come after the in-use check: nobody can open the original here any more,
    // so once nothing has it open, it can't change again. Without it, a program that had it open
    // could write to it and close it during the check.
    if changed()? {
        return Ok(Some(Why::Changed));
    }
    if in_use(file)? {
        return Ok(Some(Why::InUse));
    }
    hook(Step::AfterUseCheck);
    Ok(changed()?.then_some(Why::Changed))
}

/// How long to wait for programs that opened the copy while it was in place.
const WAIT_FOR_COPY: Duration = Duration::from_secs(5);

/// Undoes the swap. Other programs can save at any moment, so after each exchange it looks at what
/// came out. What programs last saved under the file's name ends up there, and only our own
/// untouched copy, with no program holding on to it, is thrown away. Anything else is kept.
fn put_back(
    temp: &mut Temp,
    copy: &libc::stat,
    before: &Snapshot,
    dir: &File,
    name: &CStr,
    path: &Path,
    hook: &dyn Fn(Step),
) -> io::Result<()> {
    let ours = id(copy);
    let untouched = |t: &Temp| -> io::Result<bool> {
        let s = Snapshot::of(&t.file)?;
        Ok(s.size == before.size && s.modified == before.modified)
    };
    let scratch = temp.scratch;
    // Replaced, deleted or written to since the swap: that's the newest, and it stays.
    if id_at(dir, name).ok() != Some(ours) || !untouched(temp).unwrap_or(false) {
        return Err(temp.keep(path));
    }
    hook(Step::BeforePutBack);
    if let Err(e) = swap_in(scratch, &temp.name, dir, name) {
        let kept = temp.keep(path);
        return Err(io::Error::other(format!("{kept} ({e})")));
    }
    // From here on, an error must never throw away what came out.
    if id_at(&scratch.dir, &temp.name).ok() == Some(ours) && untouched(temp).unwrap_or(false) {
        // As after a swap: the use first, then the last look.
        let started = Instant::now();
        let mut used = true;
        while used && started.elapsed() < WAIT_FOR_COPY {
            used = in_use(&temp.file).unwrap_or(true);
            if !untouched(temp).unwrap_or(false) {
                break;
            }
            if used {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if untouched(temp).unwrap_or(false) {
            // Still open after all that: its program may write to it yet, so it's kept.
            return if used { Err(temp.keep(path)) } else { Ok(()) };
        }
    }
    // A program saved a new file, or wrote to our copy, right as the original went back: what it
    // saved goes back in place, and what comes out this time is kept.
    if let Err(e) = swap_in(scratch, &temp.name, dir, name) {
        let kept = temp.keep(path);
        return Err(io::Error::other(format!("{kept} ({e})")));
    }
    Err(temp.keep(path))
}

/// Untouched since `first`: the change time moves with any write, rename or attribute change.
fn same_file(file: &File, first: &libc::stat) -> io::Result<bool> {
    let now = stat(file)?;
    Ok(id(&now) == id(first)
        && now.st_size == first.st_size
        && (now.st_mtime, now.st_mtime_nsec) == (first.st_mtime, first.st_mtime_nsec)
        && (now.st_ctime, now.st_ctime_nsec) == (first.st_ctime, first.st_ctime_nsec)
        && now.st_nlink == 1)
}

fn difference(a: &Snapshot, b: &Snapshot) -> String {
    let mut out: Vec<String> = [
        ("size", a.size != b.size),
        ("owner", a.owner != b.owner),
        ("permissions", a.mode != b.mode),
        ("flags", a.flags != b.flags),
        ("modified date", a.modified != b.modified),
        ("created date", a.created != b.created),
        ("access rules", a.acl != b.acl),
    ]
    .iter()
    .filter(|(_, differs)| *differs)
    .map(|(n, _)| n.to_string())
    .collect();
    for (name, _) in a.xattrs.iter().filter(|x| !b.xattrs.contains(x)).chain(b.xattrs.iter().filter(|x| !a.xattrs.contains(x))) {
        let name = String::from_utf8_lossy(name).into_owned();
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out.join(", ")
}

enum Written {
    Done,
    NotWorthIt,
    /// The file is shorter than it was.
    Short,
    Stopped,
}

fn write_compressed(from: &File, to: &File, size: u64, stop: &dyn Fn() -> bool) -> io::Result<Written> {
    let mut compressor = Kind::Lzfse.compressor().ok_or_else(|| io::Error::other("no LZFSE"))?;
    let mut writer = Writer::new(Kind::Lzfse, size, || BufWriter::new(ResourceFork::new(to)))?;
    let mut input = vec![0u8; BLOCK_SIZE];
    let mut output = vec![0u8; BLOCK_SIZE + 1024];
    let limit = (size as f64 * GIVE_UP_ABOVE) as u64;
    let (mut at, mut total) = (0u64, 0u64);
    while at < size {
        if stop() {
            return Ok(Written::Stopped);
        }
        let n = (size - at).min(BLOCK_SIZE as u64) as usize;
        match from.read_exact_at(&mut input[..n], at) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(Written::Short),
            other => original("reading the file", other)?,
        }
        let packed = compressor.compress(&mut output, &input[..n], 0)?;
        total += packed as u64;
        if total > limit {
            return Ok(Written::NotWorthIt);
        }
        writer.add_block(&output[..packed])?;
        at += n as u64;
    }
    let mut value = Vec::with_capacity(decmpfs::MAX_XATTR_SIZE);
    writer.finish_decmpfs_data(&mut value)?;
    check(unsafe {
        libc::fsetxattr(
            to.as_raw_fd(),
            decmpfs::XATTR_NAME.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            XATTR_SHOWCOMPRESSION,
        )
    })?;
    Ok(Written::Done)
}

/// `None` when stopped.
fn same_contents(a: &File, b: &File, size: u64, stop: &dyn Fn() -> bool) -> io::Result<Option<bool>> {
    check(unsafe { libc::fcntl(b.as_raw_fd(), libc::F_NOCACHE, 1) })?;
    let mut left = vec![0u8; 1 << 20];
    let mut right = vec![0u8; 1 << 20];
    let mut at = 0u64;
    while at < size {
        if stop() {
            return Ok(None);
        }
        let n = (size - at).min(left.len() as u64) as usize;
        b.read_exact_at(&mut right[..n], at)?;
        match a.read_exact_at(&mut left[..n], at) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(Some(false)),
            other => original("comparing with the file", other)?,
        }
        if left[..n] != right[..n] {
            return Ok(Some(false));
        }
        at += n as u64;
    }
    // Neither may go on past the end.
    Ok(Some(original("comparing with the file", a.read_at(&mut left[..1], size))? == 0 && b.read_at(&mut right[..1], size)? == 0))
}

#[cfg(test)]
#[path = "replace_tests.rs"]
mod tests;
