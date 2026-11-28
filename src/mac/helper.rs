//! Passes with admin rights. macOS doesn't run windows as admin, so the window (running as the
//! person) starts the pass through the system's password prompt, and the two talk through files in
//! the shared data folder: the request, the progress, and a stop request.

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::pass::{Progress, Snapshot};
use crate::scope::Drive;
use crate::store::SkipList;

#[derive(Serialize, Deserialize)]
struct Request {
    ids: Vec<String>,
    /// Ties the pass's reports to this request.
    run: u64,
}

/// Written by the window, read by the pass.
fn request_file() -> PathBuf {
    super::shared_dir().join("request.json")
}

/// Written by the pass in its own folder, read by the window.
fn progress_file() -> PathBuf {
    super::state_dir().join("progress.json")
}

/// Left by the window to ask the pass to stop. The pass only checks that it's there.
fn stop_file() -> PathBuf {
    super::shared_dir().join("stop")
}

/// Runs a shell command as admin through macOS' password prompt. Blocks until it ends.
pub fn run_as_admin(command: &str) -> Result<(), String> {
    let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("do shell script \"{escaped}\" with administrator privileges");
    let out = std::process::Command::new("/usr/bin/osascript").args(["-e", &script]).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr);
        // -128: the person pressed Cancel in the password prompt.
        Err(if msg.contains("-128") { "No admin rights were given.".into() } else { msg.trim().to_string() })
    }
}

pub fn quoted_exe() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    format!("'{}'", exe.to_string_lossy().replace('\'', "'\\''"))
}

/// From the window: starts a pass over the picked rows as admin and mirrors its progress.
pub fn start_pass(ids: Vec<String>, _drives: &[Drive], progress: Arc<Progress>) {
    let _ = super::ensure_shared_dir();
    let _ = std::fs::remove_file(stop_file());
    let run = crate::store::now_secs();
    let tmp = super::shared_dir().join("request.json.tmp");
    let _ = std::fs::remove_file(&tmp);
    if std::fs::write(&tmp, serde_json::to_vec(&Request { ids, run }).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, request_file());
    }
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (progress, finished) = (progress.clone(), finished.clone());
        std::thread::spawn(move || {
            while !finished.load(Relaxed) {
                if let Some(s) = read_snapshot(run) {
                    progress.apply(&s);
                }
                // Stop and taking it back: the stop request comes and goes with the pause.
                let wanted = progress.pause.load(Relaxed);
                if wanted != stop_file().exists() {
                    if wanted {
                        let _ = std::fs::write(stop_file(), b"");
                    } else {
                        let _ = std::fs::remove_file(stop_file());
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
    }
    std::thread::spawn(move || {
        let r = run_as_admin(&format!("{} --helper", quoted_exe()));
        finished.store(true, Relaxed);
        if let Some(s) = read_snapshot(run) {
            progress.apply(&s);
        }
        if let Err(e) = r {
            progress.error_count.fetch_add(1, Relaxed);
            progress.errors.lock().unwrap().push(e);
        }
        progress.done.store(true, Relaxed);
    });
}

/// The pass's latest report, if it answers this request.
fn read_snapshot(run: u64) -> Option<Snapshot> {
    let s: Snapshot = serde_json::from_slice(&std::fs::read(progress_file()).ok()?).ok()?;
    (s.run == run).then_some(s)
}

/// As admin, into the state folder only.
fn write_snapshot(s: &Snapshot) {
    let tmp = super::state_dir().join("progress.json.tmp");
    let _ = std::fs::remove_file(&tmp);
    if std::fs::write(&tmp, serde_json::to_vec(s).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(tmp, progress_file());
    }
}

/// Whether the window asked to stop. A link or anything else under that name counts too: the pass
/// only looks, it never opens or follows it.
fn stop_requested() -> bool {
    std::fs::symlink_metadata(stop_file()).is_ok()
}

/// `--helper`, running as admin: the pass the window asked for. Reports progress every quarter
/// second and stops when the window leaves a stop request.
pub fn helper() -> i32 {
    if super::ensure_state_dir().is_err() {
        return 4;
    }
    // The request comes from a folder anyone can write: read as plain data, and its rows are
    // checked against the allowed ones below (`scope::targets` drops anything else).
    let Ok(bytes) = std::fs::read(request_file()) else { return 2 };
    let Ok(req) = serde_json::from_slice::<Request>(&bytes) else { return 2 };
    let Some(_lock) = super::priority::PassLock::try_take() else {
        let mut s = Snapshot { done: true, error_count: 1, run: req.run, ..Default::default() };
        s.errors.push("A scheduled pass is running right now.".into());
        write_snapshot(&s);
        return 3;
    };
    let run = req.run;
    let targets = crate::scope::targets(&req.ids, &super::drives());
    let progress = Arc::new(Progress::default());
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reporter = {
        let (progress, done) = (progress.clone(), done.clone());
        std::thread::spawn(move || {
            while !done.load(Relaxed) {
                write_snapshot(&Snapshot { run, ..progress.snapshot() });
                progress.pause.store(stop_requested(), Relaxed);
                std::thread::sleep(Duration::from_millis(250));
            }
        })
    };
    let skip = Mutex::new(SkipList::load());
    let mut checkpoint = || {
        let _ = skip.lock().unwrap().save();
    };
    crate::pass::run(&targets, crate::worker_threads(false), true, &progress, &skip, &mut checkpoint);
    let _ = skip.into_inner().unwrap().save();
    let _ = crate::summary(&progress).save();
    done.store(true, Relaxed);
    let _ = reporter.join();
    progress.done.store(true, Relaxed);
    write_snapshot(&Snapshot { run, ..progress.snapshot() });
    0
}
