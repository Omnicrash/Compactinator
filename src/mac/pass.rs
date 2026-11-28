//! One compression pass on a Mac: APFS transparent compression with LZFSE, through applesauce.
//! Files go in small batches so Stop and the idle check get a say between batches, and every batch
//! leaves out files that some app has open.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use applesauce::compressor::Kind;
use applesauce::progress::{Progress as SauceProgress, SkipReason, Task};

use crate::pass::{Progress, Target};
use crate::store::{RootStats, SkipList, path_key};

/// Files this small can't get smaller on disk.
const MIN_SIZE: u64 = 4096;
const MAX_LISTED_ERRORS: usize = 1000;
/// A batch ends at this many files or bytes, whichever comes first: it bounds how long Stop waits.
const BATCH_FILES: usize = 64;
const BATCH_BYTES: u64 = 256 << 20;
/// A file is worth compressing when its samples predict at least 5% savings, or at least 1 GB.
const WORTH_IT: f64 = 0.95;
const WORTH_IT_BYTES: f64 = (1u64 << 30) as f64;
/// applesauce gives up on a file that ends up above this fraction of its size. Looser than
/// `WORTH_IT`, so a big file the samples approved for its 1 GB isn't dropped halfway.
const GIVE_UP_ABOVE: f64 = 0.995;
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
    _threads: usize,
    background: bool,
    progress: &Progress,
    skip: &Mutex<SkipList>,
    checkpoint: &mut dyn FnMut(),
) {
    if background {
        super::priority::background_thread();
    }
    let skipped_types = crate::store::Config::load().skipped_types();
    let roots: Vec<String> = targets.iter().map(|t| t.path.to_string_lossy().to_lowercase()).collect();
    let tally: Vec<(AtomicU64, AtomicU64)> = roots.iter().map(|_| Default::default()).collect();
    let mut compressor = applesauce::FileCompressor::new();
    let mut last_checkpoint = Instant::now();
    let mut complete = vec![true; targets.len()];
    let mut batch: Vec<Job> = Vec::new();
    let mut batch_bytes = 0u64;

    'roots: for (i, t) in targets.iter().enumerate() {
        let mut stack = vec![t.path.clone()];
        while let Some(dir) = stack.pop() {
            if progress.pause.load(Relaxed) {
                progress.cancel.store(true, Relaxed);
            }
            if progress.cancel.load(Relaxed) {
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
                if size <= MIN_SIZE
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
                    compress_batch(&mut compressor, &mut batch, &roots, &tally, progress, skip);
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
                    if progress.cancel.load(Relaxed) {
                        complete[i] = false;
                        break 'roots;
                    }
                }
            }
        }
    }
    if !progress.cancel.load(Relaxed) {
        compress_batch(&mut compressor, &mut batch, &roots, &tally, progress, skip);
    }

    let mut skip = skip.lock().unwrap();
    let mut stats = crate::store::load_stats();
    for (i, root) in roots.iter().enumerate() {
        if complete[i] && !progress.cancel.load(Relaxed) {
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

fn compress_batch(
    compressor: &mut applesauce::FileCompressor,
    batch: &mut Vec<Job>,
    roots: &[String],
    tally: &[(AtomicU64, AtomicU64)],
    progress: &Progress,
    skip: &Mutex<SkipList>,
) {
    if batch.is_empty() {
        return;
    }
    let open = super::openfiles::open_files();
    let mut go: Vec<Job> = Vec::new();
    for job in batch.drain(..) {
        let root = &roots[job.root];
        let key = path_key(&job.path);
        if open.contains(&job.path) || skip.lock().unwrap().contains(root, key, job.size, job.time) {
            continue;
        }
        if job.size > SAMPLE_ABOVE {
            match sample_ratio(&job.path, job.size) {
                Ok(r) if r < WORTH_IT || (1.0 - r) * job.size as f64 >= WORTH_IT_BYTES => {}
                Ok(_) => {
                    skip.lock().unwrap().insert(root, key, job.size, job.time);
                    continue;
                }
                Err(e) => {
                    error(progress, &job.path, &e.to_string());
                    continue;
                }
            }
        }
        go.push(job);
    }
    if go.is_empty() {
        return;
    }
    let reporter = Reporter { working: progress.working.clone(), ..Default::default() };
    let paths: Vec<&Path> = go.iter().map(|j| j.path.as_path()).collect();
    compressor.recursive_compress(paths, Kind::Lzfse, GIVE_UP_ABOVE, 5, &reporter, true);
    for (path, message) in reporter.errors.lock().unwrap().drain(..) {
        // A file that didn't shrink enough is reported as an error too: not one for the person.
        if !reporter.not_worth_it.lock().unwrap().contains(&path) {
            error(progress, &path, &message);
        }
    }
    let not_worth_it = reporter.not_worth_it.lock().unwrap().clone();
    for job in go {
        if not_worth_it.contains(&job.path) {
            skip.lock().unwrap().insert(&roots[job.root], path_key(&job.path), job.size, job.time);
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&job.path) else { continue };
        if super::is_compressed(&meta) {
            let on_disk = meta.blocks() * 512;
            progress.compressed.fetch_add(1, Relaxed);
            progress.add_saved(&roots[job.root], job.size.saturating_sub(on_disk));
            tally[job.root].0.fetch_add(on_disk, Relaxed);
            tally[job.root].1.fetch_add(job.size.saturating_sub(on_disk), Relaxed);
        }
    }
}

fn error(progress: &Progress, path: &Path, e: &str) {
    progress.error_count.fetch_add(1, Relaxed);
    let mut list = progress.errors.lock().unwrap();
    if list.len() < MAX_LISTED_ERRORS {
        list.push(format!("{} - {e}", path.display()));
    }
}

/// Feeds applesauce's progress into ours: the files in work, errors, and files that didn't shrink.
/// applesauce wants its callbacks to own what they touch, hence the shared lists.
#[derive(Clone, Default)]
struct Reporter {
    working: Arc<Mutex<Vec<Option<(String, u64)>>>>,
    errors: Arc<Mutex<Vec<(PathBuf, String)>>>,
    not_worth_it: Arc<Mutex<HashSet<PathBuf>>>,
}

struct FileTask {
    reporter: Reporter,
    path: PathBuf,
}

impl SauceProgress for Reporter {
    type Task = FileTask;

    fn error(&self, path: &Path, message: &str) {
        self.errors.lock().unwrap().push((path.to_path_buf(), message.to_string()));
    }

    fn file_skipped(&self, _path: &Path, _why: SkipReason) {}

    fn file_task(&self, path: &Path, size: u64) -> FileTask {
        self.working.lock().unwrap().push(Some((path.to_string_lossy().into_owned(), size)));
        FileTask { reporter: self.clone(), path: path.to_path_buf() }
    }
}

impl Task for FileTask {
    fn increment(&self, _amt: u64) {}

    fn error(&self, message: &str) {
        self.reporter.errors.lock().unwrap().push((self.path.clone(), message.to_string()));
    }

    fn not_compressible_enough(&self, path: &Path) {
        self.reporter.not_worth_it.lock().unwrap().insert(path.to_path_buf());
    }
}

impl Drop for FileTask {
    fn drop(&mut self) {
        let name = self.path.to_string_lossy();
        let mut working = self.reporter.working.lock().unwrap();
        if let Some(i) = working.iter().position(|w| w.as_ref().is_some_and(|(p, _)| *p == name)) {
            working.remove(i);
        }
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

/// What fraction of their size eight 1 MB samples compress to (1.0 = no gain).
pub fn sample_ratio(path: &Path, len: u64) -> std::io::Result<f64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let mut input = vec![0u8; SAMPLE_SIZE];
    let mut output = vec![0u8; CHUNK + 4096];
    let (mut raw, mut packed) = (0usize, 0usize);
    let last = len.saturating_sub(SAMPLE_SIZE as u64);
    for i in 0..SAMPLES {
        file.seek(SeekFrom::Start(last * i / (SAMPLES - 1)))?;
        let n = file.read(&mut input)?;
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
