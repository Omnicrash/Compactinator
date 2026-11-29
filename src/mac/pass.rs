//! One compression pass on a Mac: APFS transparent compression with LZFSE. `replace` does the one
//! thing that changes files. Files go in small batches, and every batch leaves out files that some
//! app has open.

use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use super::replace::{self, Outcome, Scratch};
use crate::pass::{Progress, Target};
use crate::store::{RootStats, SkipList, path_key};

const MAX_LISTED_ERRORS: usize = 1000;
/// A batch ends at this many files or bytes, whichever comes first: it bounds how long Stop waits.
const BATCH_FILES: usize = 64;
const BATCH_BYTES: u64 = 256 << 20;
/// A file is worth compressing when its samples predict at least 5% savings, or at least 1 GB.
const WORTH_IT: f64 = 0.95;
const WORTH_IT_BYTES: f64 = (1u64 << 30) as f64;
/// Above this size a file is test-compressed in samples first.
const SAMPLE_ABOVE: u64 = 16 << 20;
const CHECKPOINT_EVERY: Duration = Duration::from_secs(60);

/// Folders skipped anywhere: iCloud and cloud-drive folders (compressing would upload everything
/// again), and the volume's own bookkeeping.
const SKIPPED_DIRS: [&str; 7] = [
    "Mobile Documents",
    "CloudStorage",
    ".Trashes",
    ".Spotlight-V100",
    ".fseventsd",
    ".DocumentRevisions-V100",
    ".MobileBackups",
];
/// Disk images and virtual machine disks: compressing them breaks mounting or the VM.
const SKIPPED_EXTENSIONS: [&str; 11] =
    ["dmg", "sparseimage", "sparsebundle", "vmdk", "vdi", "qcow2", "vhd", "vhdx", "hdd", "utm", "pvm"];
/// A database next to one of these is in use: skipped even when no app shows it open.
const DATABASE_COMPANIONS: [&str; 3] = ["-wal", "-shm", "-journal"];

struct Job {
    path: PathBuf,
    root: usize,
    size: u64,
    time: u64,
}

pub fn run(
    targets: &[Target],
    threads: usize,
    background: bool,
    progress: &Progress,
    skip: &Mutex<SkipList>,
    checkpoint: &mut dyn FnMut(),
) {
    if background {
        super::priority::background_thread();
    }
    never_download();
    unsafe { libc::signal(libc::SIGTERM, terminate as *const () as libc::sighandler_t) };
    let skipped_types = crate::store::Config::load().skipped_types();
    let roots: Vec<String> = targets.iter().map(|t| t.path.to_string_lossy().to_lowercase()).collect();
    let tally: Vec<(AtomicU64, AtomicU64)> = roots.iter().map(|_| Default::default()).collect();
    let workers = Workers { threads, background };
    let mut last_checkpoint = Instant::now();
    let mut complete = vec![true; targets.len()];
    let mut batch: Vec<Job> = Vec::new();
    let mut batch_bytes = 0u64;

    'roots: for (i, t) in targets.iter().enumerate() {
        // Batches never span two targets, so each has one volume and one scratch folder.
        let scratch = match open_scratch(&t.path, progress) {
            Ok(s) => s,
            Err(e) => {
                error(progress, &t.path, &format!("can't be compressed safely: {e}"));
                complete[i] = false;
                continue;
            }
        };
        let mut stack = vec![t.path.clone()];
        while let Some(dir) = stack.pop() {
            if progress.pause.load(Relaxed) {
                progress.cancel.store(true, Relaxed);
            }
            if cancelled(progress) {
                complete[i] = false;
                break 'roots;
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                // Folders macOS protects (Mail, Messages...) without Full Disk Access: skipped quietly.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
                Err(e) => {
                    error(progress, &dir, &e.to_string());
                    continue;
                }
            };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if super::is_link(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    if !SKIPPED_DIRS.iter().any(|n| entry.file_name() == *n) {
                        stack.push(entry.path());
                    }
                    continue;
                }
                progress.checked.fetch_add(1, Relaxed);
                let size = meta.len();
                let path = entry.path();
                let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                if size <= replace::MIN_SIZE
                    || size >= replace::MAX_SIZE
                    || super::is_cloud_only(&meta)
                    || meta.nlink() > 1
                    || SKIPPED_EXTENSIONS.contains(&ext.as_str())
                    || skipped_types.iter().any(|t| *t == ext)
                    || has_database_companion(&path)
                {
                    continue;
                }
                if super::is_compressed(&meta) {
                    tally[i].0.fetch_add(meta.blocks() * 512, Relaxed);
                    tally[i].1.fetch_add(size.saturating_sub(meta.blocks() * 512), Relaxed);
                    continue;
                }
                batch_bytes += size;
                batch.push(Job { path, root: i, size, time: meta.mtime() as u64 });
                if batch.len() >= BATCH_FILES || batch_bytes >= BATCH_BYTES {
                    compress_batch(&workers, &scratch, &mut batch, &roots, &tally, progress, skip);
                    batch_bytes = 0;
                    if last_checkpoint.elapsed() >= CHECKPOINT_EVERY {
                        checkpoint();
                        last_checkpoint = Instant::now();
                    }
                    // Stop is a pause: a batch in work is finished, then the pass ends, unless the
                    // stop was taken back meanwhile.
                    if progress.pause.load(Relaxed) {
                        progress.cancel.store(true, Relaxed);
                    }
                    if cancelled(progress) {
                        complete[i] = false;
                        break 'roots;
                    }
                }
            }
        }
        compress_batch(&workers, &scratch, &mut batch, &roots, &tally, progress, skip);
        batch_bytes = 0;
        if cancelled(progress) {
            complete[i] = false;
            break;
        }
    }

    let mut skip = skip.lock().unwrap();
    let mut stats = crate::store::load_stats();
    for (i, root) in roots.iter().enumerate() {
        if complete[i] && !cancelled(progress) {
            skip.finish_root(root);
            stats.insert(root.clone(), RootStats { on_disk: tally[i].0.load(Relaxed), saved: tally[i].1.load(Relaxed) });
        }
    }
    let _ = crate::store::save_stats(&stats);
}

fn has_database_companion(path: &Path) -> bool {
    DATABASE_COMPANIONS.iter().any(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        Path::new(&name).exists()
    })
}

/// macOS asked this program to end, as it does when shutting down.
static TERMINATED: AtomicBool = AtomicBool::new(false);

extern "C" fn terminate(_: i32) {
    TERMINATED.store(true, Relaxed);
}

fn cancelled(progress: &Progress) -> bool {
    if TERMINATED.load(Relaxed) {
        progress.cancel.store(true, Relaxed);
    }
    progress.cancel.load(Relaxed)
}

struct Workers {
    threads: usize,
    background: bool,
}

/// Opening a cloud file that isn't on this Mac fails instead of downloading it, for this whole
/// process: a file can be taken off the Mac between the check and the opening.
pub(super) fn never_download() {
    const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: i32 = 3;
    const IOPOL_SCOPE_PROCESS: i32 = 0;
    const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: i32 = 1;
    unsafe extern "C" {
        fn setiopolicy_np(kind: i32, scope: i32, policy: i32) -> i32;
    }
    unsafe {
        setiopolicy_np(
            IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
            IOPOL_SCOPE_PROCESS,
            IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
        );
    }
}

/// The private folder for copies on the target's volume, emptied of what a killed pass left there.
/// Only called while holding the pass lock.
fn open_scratch(target: &Path, progress: &Progress) -> std::io::Result<Scratch> {
    let volume = std::fs::symlink_metadata(target)?.dev();
    let home = if super::is_admin() {
        super::ensure_state_dir()?;
        super::state_dir()
    } else {
        // Only for tests: the person's own temp folder.
        std::fs::canonicalize(std::env::temp_dir())?
    };
    let (parent, name) = if std::fs::symlink_metadata(&home)?.dev() == volume {
        (home, "copies")
    } else {
        let root = target.ancestors().filter(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.dev() == volume)).last();
        (root.unwrap_or(target).to_path_buf(), ".Compactinator")
    };
    let scratch = Scratch::open(&parent, name)?;
    if scratch.volume() != volume as i64 {
        return Err(std::io::Error::other("no place for temporary copies on this volume"));
    }
    for message in scratch.clear()? {
        error(progress, &parent.join(name), &message);
    }
    scratch.can_swap()?;
    Ok(scratch)
}

fn compress_batch(
    workers: &Workers,
    scratch: &Scratch,
    batch: &mut Vec<Job>,
    roots: &[String],
    tally: &[(AtomicU64, AtomicU64)],
    progress: &Progress,
    skip: &Mutex<SkipList>,
) {
    if batch.is_empty() || cancelled(progress) {
        batch.clear();
        return;
    }
    let open = super::openfiles::open_files();
    let jobs: Vec<Job> = batch
        .drain(..)
        .filter(|job| {
            !open.contains(&job.path)
                && !skip.lock().unwrap().contains(&roots[job.root], path_key(&job.path), job.size, job.time)
        })
        .collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers.threads.min(jobs.len()) {
            scope.spawn(|| {
                if workers.background {
                    super::priority::background_thread();
                }
                loop {
                    // Stop is a pause: files in work are finished, unless it's taken back.
                    while progress.hold() {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if cancelled(progress) {
                        return;
                    }
                    let Some(job) = jobs.get(next.fetch_add(1, Relaxed)) else { return };
                    let _working = Working::start(progress, job);
                    compress_one(job, scratch, roots, tally, progress, skip);
                }
            });
        }
    });
}

fn compress_one(
    job: &Job,
    scratch: &Scratch,
    roots: &[String],
    tally: &[(AtomicU64, AtomicU64)],
    progress: &Progress,
    skip: &Mutex<SkipList>,
) {
    let root = &roots[job.root];
    let worth_it = |file: &File, size: u64| -> std::io::Result<bool> {
        if size <= SAMPLE_ABOVE {
            return Ok(true);
        }
        let r = sample_ratio(file, size)?;
        Ok(r < WORTH_IT || (1.0 - r) * size as f64 >= WORTH_IT_BYTES)
    };
    // A scheduled pass stops halfway through a file when the Mac is used again.
    let stop = || cancelled(progress);
    match replace::compress(&job.path, scratch, &worth_it, &stop, &|_| {}) {
        Ok(Outcome::Compressed { on_disk }) => {
            let saved = job.size.saturating_sub(on_disk);
            progress.compressed.fetch_add(1, Relaxed);
            progress.add_saved(root, saved);
            tally[job.root].0.fetch_add(on_disk, Relaxed);
            tally[job.root].1.fetch_add(saved, Relaxed);
        }
        Ok(Outcome::NotWorthIt) => {
            skip.lock().unwrap().insert(root, path_key(&job.path), job.size, job.time);
        }
        // Never remembered: what's in use or changing now may not be next time, and the rest
        // takes no time to check again.
        Ok(Outcome::Skipped(_) | Outcome::Stopped) => {}
        // Deleted since it was found.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => error(progress, &job.path, &e.to_string()),
    }
}

/// A file in the window's list of files in work, for as long as this lives.
struct Working<'a> {
    progress: &'a Progress,
    name: String,
}

impl<'a> Working<'a> {
    fn start(progress: &'a Progress, job: &Job) -> Working<'a> {
        let name = job.path.to_string_lossy().into_owned();
        progress.in_flight.fetch_add(1, Relaxed);
        progress.working.lock().unwrap().push(Some((name.clone(), job.size)));
        Working { progress, name }
    }
}

impl Drop for Working<'_> {
    fn drop(&mut self) {
        let mut working = self.progress.working.lock().unwrap();
        if let Some(i) = working.iter().position(|w| w.as_ref().is_some_and(|(p, _)| *p == self.name)) {
            working.remove(i);
        }
        self.progress.in_flight.fetch_sub(1, Relaxed);
    }
}

fn error(progress: &Progress, path: &Path, e: &str) {
    progress.error_count.fetch_add(1, Relaxed);
    let mut list = progress.errors.lock().unwrap();
    if list.len() < MAX_LISTED_ERRORS {
        list.push(format!("{} - {e}", path.display()));
    }
}

#[link(name = "compression")]
unsafe extern "C" {
    fn compression_encode_buffer(
        dst: *mut u8,
        dst_size: usize,
        src: *const u8,
        src_size: usize,
        scratch: *mut std::ffi::c_void,
        algorithm: u32,
    ) -> usize;
}

const COMPRESSION_LZFSE: u32 = 0x801;
const SAMPLES: u64 = 8;
const SAMPLE_SIZE: usize = 1 << 20;
/// APFS compresses a file in independent 64 KB pieces; samples are tested the same way.
const CHUNK: usize = 64 << 10;

/// What fraction of their size eight 1 MB samples compress to (1.0 = no gain). Enough for any file
/// here: they're all smaller than 4 GB.
fn sample_ratio(file: &File, len: u64) -> std::io::Result<f64> {
    let mut input = vec![0u8; SAMPLE_SIZE];
    let mut output = vec![0u8; CHUNK + 4096];
    let (mut raw, mut packed) = (0usize, 0usize);
    let last = len.saturating_sub(SAMPLE_SIZE as u64);
    for i in 0..SAMPLES {
        let n = file.read_at(&mut input, last * i / (SAMPLES - 1))?;
        for piece in input[..n].chunks(CHUNK) {
            let out = unsafe {
                compression_encode_buffer(
                    output.as_mut_ptr(),
                    output.len(),
                    piece.as_ptr(),
                    piece.len(),
                    std::ptr::null_mut(),
                    COMPRESSION_LZFSE,
                )
            };
            raw += piece.len();
            // 0 means it didn't fit: stored as it is.
            packed += if out == 0 { piece.len() } else { out.min(piece.len()) };
        }
    }
    Ok(if raw == 0 { 0.0 } else { packed as f64 / raw as f64 })
}
