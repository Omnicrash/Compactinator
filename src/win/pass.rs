//! One compression pass over a set of folders on Windows: `compact /c /s /a /i /exe:lzx`, skipping files
//! that are already compressed or that didn't shrink last time.

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::pass::{Progress, Target};
use crate::store::{RootStats, SkipList, path_key};
use super::wof::{self, Outcome, State};

const ATTR_COMPRESSED: u32 = 0x800;
const ATTR_ENCRYPTED: u32 = 0x4000;
const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_REPARSE: u32 = 0x400;
const ATTR_SPARSE: u32 = 0x200;
const ATTR_RECALL_ON_OPEN: u32 = 0x4_0000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

/// Files this small can't get smaller on disk.
const MIN_SIZE: u64 = 4096;
const MAX_LISTED_ERRORS: usize = 1000;

/// Folders at a drive's root that hold system or boot data, on any drive.
const SKIPPED_ROOT_DIRS: [&str; 5] = ["System Volume Information", "Boot", "EFI", "Recovery", "$WINDOWS.~BT"];
/// Files at a drive's root that boot Windows or that Windows keeps open.
const SKIPPED_ROOT_FILES: [&str; 6] = ["bootmgr", "BOOTNXT", "pagefile.sys", "swapfile.sys", "hiberfil.sys", "DumpStack.log.tmp"];
/// Folders skipped anywhere: Store apps, which Windows checks file by file.
const SKIPPED_DIRS: [&str; 1] = ["WindowsApps"];
/// Virtual machine disks and their saved state: Windows won't mount a compressed virtual disk,
/// and a write would decompress the whole file.
const SKIPPED_EXTENSIONS: [&str; 11] = ["vhdx", "vhd", "avhdx", "vmdk", "vdi", "qcow2", "vmem", "vmsn", "vmss", "vmrs", "vmgs"];

/// How often a running pass saves what it has learned, so a hard stop loses little.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(60);

struct Job {
    /// Compressed with the old NTFS compression: taken back to plain and compressed with LZX.
    ntfs: bool,
    path: PathBuf,
    root: usize,
    size: u64,
    time: u64,
}

/// Calls `checkpoint` about once a minute while the pass runs.
pub fn run(
    targets: &[Target],
    threads: usize,
    background: bool,
    progress: &Progress,
    skip: &Mutex<SkipList>,
    checkpoint: &mut dyn FnMut(),
) {
    let roots: Vec<String> = targets.iter().map(|t| t.path.to_string_lossy().to_lowercase()).collect();
    let tally: Vec<(AtomicU64, AtomicU64)> = roots.iter().map(|_| Default::default()).collect();
    let (tx, rx) = crossbeam_channel::bounded::<Job>(threads * 64);
    let mut complete = vec![true; targets.len()];

    let busy_workers = AtomicUsize::new(threads.max(1));
    *progress.working.lock().unwrap() = vec![None; threads.max(1)];
    std::thread::scope(|s| {
        for worker in 0..threads.max(1) {
            let rx = rx.clone();
            let roots = &roots;
            let tally = &tally;
            let busy_workers = &busy_workers;
            s.spawn(move || {
                if background {
                    super::priority::background_thread();
                }
                for job in rx {
                    // Paused by Stop: this worker holds on to its next file until the stop is
                    // taken back, or ends the pass once no file is in work any more.
                    while progress.hold() {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if progress.cancel.load(Relaxed) {
                        continue;
                    }
                    progress.in_flight.fetch_add(1, Relaxed);
                    progress.working.lock().unwrap()[worker] = Some((job.path.to_string_lossy().into_owned(), job.size));
                    handle(&job, &roots[job.root], &tally[job.root], progress, skip);
                    progress.working.lock().unwrap()[worker] = None;
                    progress.in_flight.fetch_sub(1, Relaxed);
                }
                busy_workers.fetch_sub(1, Relaxed);
            });
        }
        drop(rx);
        let every = std::env::var("COMPACTINATOR_CHECKPOINT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(Duration::from_secs)
            .unwrap_or(CHECKPOINT_EVERY);
        let mut ticker = Ticker { last: Instant::now(), every, checkpoint };
        for (i, t) in targets.iter().enumerate() {
            if !walk(&t.path, i, t.on_system_drive, &tx, progress, &mut ticker) {
                complete[i] = false;
            }
        }
        drop(tx);
        // The last queued files can be large: keep saving until the workers are done.
        while busy_workers.load(Relaxed) > 0 {
            progress.hold();
            std::thread::sleep(Duration::from_millis(250));
            ticker.tick();
        }
    });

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

/// `tally` adds up, for the root, the on-disk size of its compressed files and what they saved.
fn handle(job: &Job, root: &str, tally: &(AtomicU64, AtomicU64), progress: &Progress, skip: &Mutex<SkipList>) {
    let key = path_key(&job.path);
    if skip.lock().unwrap().contains(root, key, job.size, job.time) {
        return;
    }
    let count = |on_disk: u64| {
        tally.0.fetch_add(on_disk, Relaxed);
        tally.1.fetch_add(job.size.saturating_sub(on_disk), Relaxed);
    };
    let mut recompress = false;
    match wof::state(&job.path) {
        Ok(State::Plain) if !job.ntfs => {}
        Ok(State::Wof(wof::LZX)) => {
            if let Some(on_disk) = wof::size_on_disk(&job.path) {
                count(on_disk);
            }
            return;
        }
        // A weaker algorithm (XPRESS) or the old NTFS compression: plain again, then LZX below.
        Ok(State::Wof(_)) | Ok(State::Plain) => {
            if let Err(e) = wof::uncompress(&job.path, job.ntfs) {
                return error(progress, &job.path, &e);
            }
            recompress = true;
        }
        Ok(State::OtherProvider) => return,
        Err(e) => return error(progress, &job.path, &e),
    }
    // A file that was compressed already is known to shrink: no sample test.
    if job.size > wof::SAMPLE_ABOVE && !recompress {
        match wof::looks_compressible(&job.path, job.size) {
            Ok(true) => {}
            Ok(false) => return skip.lock().unwrap().insert(root, key, job.size, job.time),
            Err(e) => return error(progress, &job.path, &e),
        }
    }
    match wof::compress(&job.path) {
        Ok(Outcome::Compressed) => {
            progress.compressed.fetch_add(1, Relaxed);
            if let Some(on_disk) = wof::size_on_disk(&job.path) {
                progress.add_saved(root, job.size.saturating_sub(on_disk));
                count(on_disk);
            }
        }
        Ok(Outcome::NotBeneficial) => skip.lock().unwrap().insert(root, key, job.size, job.time),
        Err(e) => error(progress, &job.path, &e),
    }
}

fn error(progress: &Progress, path: &Path, e: &std::io::Error) {
    progress.error_count.fetch_add(1, Relaxed);
    let mut list = progress.errors.lock().unwrap();
    if list.len() < MAX_LISTED_ERRORS {
        list.push(format!("{} - {e}", path.display()));
    }
}

/// Goes through one folder tree and queues every file worth trying. Returns false when stopped.
fn walk(
    root: &Path,
    root_index: usize,
    on_system_drive: bool,
    tx: &crossbeam_channel::Sender<Job>,
    progress: &Progress,
    ticker: &mut Ticker,
) -> bool {
    let is_drive_root = root.parent().is_none();
    let skipped_types = crate::store::Config::load().skipped_types();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        while progress.hold() {
            std::thread::sleep(Duration::from_millis(100));
            ticker.tick();
        }
        if progress.cancel.load(Relaxed) {
            return false;
        }
        ticker.tick();
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                error(progress, &dir, &e);
                continue;
            }
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let attrs = meta.file_attributes();
            // Links and junctions are never followed: they could lead outside the allowed folders.
            if attrs & ATTR_REPARSE != 0 {
                continue;
            }
            let at_root = is_drive_root && dir == root;
            if meta.is_dir() {
                if at_root && SKIPPED_ROOT_DIRS.iter().any(|n| entry.file_name().eq_ignore_ascii_case(n)) {
                    continue;
                }
                if at_root && on_system_drive && !super::drives::allowed_root_dir(&entry.file_name().to_string_lossy(), attrs) {
                    continue;
                }
                if SKIPPED_DIRS.iter().any(|n| entry.file_name().eq_ignore_ascii_case(n)) {
                    continue;
                }
                stack.push(entry.path());
                continue;
            }
            // On the Windows drive, nothing lying in the root itself: boot and paging files live there.
            if at_root && (on_system_drive || SKIPPED_ROOT_FILES.iter().any(|n| entry.file_name().eq_ignore_ascii_case(n))) {
                continue;
            }
            progress.checked.fetch_add(1, Relaxed);
            let size = meta.len();
            if size <= MIN_SIZE
                || attrs & (ATTR_ENCRYPTED | ATTR_SPARSE | ATTR_OFFLINE | ATTR_RECALL_ON_OPEN | ATTR_RECALL_ON_DATA_ACCESS) != 0
            {
                continue;
            }
            let path = entry.path();
            let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            if (on_system_drive && ext == "sys")
                || SKIPPED_EXTENSIONS.contains(&ext.as_str())
                || skipped_types.iter().any(|t| *t == ext)
            {
                continue;
            }
            let mut job = Job { path, root: root_index, size, time: meta.last_write_time(), ntfs: attrs & ATTR_COMPRESSED != 0 };
            // Waits for a free worker, still saving progress and noticing Stop meanwhile.
            loop {
                match tx.send_timeout(job, Duration::from_secs(1)) {
                    Ok(()) => break,
                    Err(crossbeam_channel::SendTimeoutError::Timeout(j)) => {
                        if progress.cancel.load(Relaxed) {
                            return false;
                        }
                        ticker.tick();
                        job = j;
                    }
                    Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return false,
                }
            }
        }
    }
    true
}

struct Ticker<'a> {
    last: Instant,
    every: Duration,
    checkpoint: &'a mut dyn FnMut(),
}

impl Ticker<'_> {
    fn tick(&mut self) {
        if self.last.elapsed() >= self.every {
            (self.checkpoint)();
            self.last = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    const XPRESS: [u32; 3] = [0, 2, 3];
    const NTFS: u32 = u32::MAX;

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("compactinator-test-{}-{name}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Sandbox(dir)
        }

        /// A file that shrinks, compressed the weaker way, and its contents.
        fn weak(&self, size: usize, kind: u32) -> (PathBuf, Vec<u8>) {
            let path = self.0.join(format!("{kind}-{size}.txt"));
            let data: Vec<u8> = (0u64..).flat_map(|i| format!("line {i} {}\n", i.wrapping_mul(2_654_435_761) % 997).into_bytes()).take(size).collect();
            std::fs::write(&path, &data).unwrap();
            wof::compress_weaker(&path, (kind != NTFS).then_some(kind)).unwrap();
            assert!(wof::size_on_disk(&path).unwrap() < size as u64, "{path:?} isn't compressed to begin with");
            if kind != NTFS {
                assert_eq!(wof::state(&path).unwrap(), State::Wof(kind));
            }
            (path, data)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn job(path: &Path) -> Job {
        let meta = std::fs::metadata(path).unwrap();
        Job {
            ntfs: meta.file_attributes() & ATTR_COMPRESSED != 0,
            path: path.into(),
            root: 0,
            size: meta.len(),
            time: meta.last_write_time(),
        }
    }

    fn run_one(job: &Job) -> Progress {
        let progress = Progress::default();
        handle(job, "test", &(AtomicU64::new(0), AtomicU64::new(0)), &progress, &Mutex::new(SkipList::default()));
        progress
    }

    /// Weaker compression is removed and replaced with LZX; the contents and dates stay the same.
    /// 40 MB is above the size where a file is normally sampled first.
    #[test]
    fn weaker_compression_becomes_lzx() {
        let s = Sandbox::new("lzx");
        for kind in XPRESS.into_iter().chain([NTFS]) {
            for size in [20_000, 3 << 20, 40 << 20] {
                let (path, data) = s.weak(size, kind);
                let job = job(&path);
                assert_eq!(job.ntfs, kind == NTFS);
                let created = std::fs::metadata(&path).unwrap().creation_time();
                let p = run_one(&job);
                assert_eq!(p.errors.lock().unwrap().as_slice(), &[] as &[String]);
                assert_eq!(p.compressed.load(Relaxed), 1);
                assert_eq!(wof::state(&path).unwrap(), State::Wof(wof::LZX));
                assert!(std::fs::read(&path).unwrap() == data, "contents changed: {path:?}");
                let meta = std::fs::metadata(&path).unwrap();
                assert_eq!((meta.last_write_time(), meta.creation_time()), (job.time, created), "dates changed: {path:?}");
                assert_eq!(meta.file_attributes() & ATTR_COMPRESSED, 0);
            }
        }
    }

    /// Removing the compression leaves a plain file with the same contents.
    #[test]
    fn uncompressing_gives_a_plain_file() {
        let s = Sandbox::new("plain");
        for kind in XPRESS.into_iter().chain([NTFS]) {
            let (path, data) = s.weak(3 << 20, kind);
            wof::uncompress(&path, kind == NTFS).unwrap();
            assert_eq!(wof::state(&path).unwrap(), State::Plain);
            assert_eq!(std::fs::metadata(&path).unwrap().file_attributes() & ATTR_COMPRESSED, 0);
            assert!(wof::size_on_disk(&path).unwrap() >= data.len() as u64);
            assert!(std::fs::read(&path).unwrap() == data, "contents changed: {path:?}");
        }
    }

    /// Nothing left to remove (error 342) still counts as removed.
    #[test]
    fn uncompressing_a_plain_file_works() {
        let s = Sandbox::new("342");
        let path = s.0.join("plain.txt");
        std::fs::write(&path, "plain ".repeat(5000)).unwrap();
        wof::uncompress(&path, false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "plain ".repeat(5000));
    }

    /// A file another program has open for writing is reported, and stays as it was.
    #[test]
    fn a_file_open_elsewhere_is_left_alone() {
        let s = Sandbox::new("open");
        let (path, data) = s.weak(3 << 20, NTFS);
        let job = job(&path);
        let on_disk = wof::size_on_disk(&path);
        let other = std::fs::OpenOptions::new().read(true).write(true).share_mode(0x7).open(&path).unwrap();
        let p = run_one(&job);
        assert_eq!((p.compressed.load(Relaxed), p.error_count.load(Relaxed)), (0, 1));
        drop(other);
        assert_eq!(wof::size_on_disk(&path), on_disk);
        assert_ne!(std::fs::metadata(&path).unwrap().file_attributes() & ATTR_COMPRESSED, 0);
        assert!(std::fs::read(&path).unwrap() == data);
    }
}
