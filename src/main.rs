#![windows_subsystem = "windows"]

#[cfg(target_os = "macos")]
mod mac;
mod pass;
mod platform;
mod scope;
mod store;
mod survey;
mod ui;
#[cfg(windows)]
mod win;

use std::sync::Mutex;

use pass::Progress;
use platform::priority::{self, PassLock};
use platform::schedule;
use store::{Config, LastRun, SkipList};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--weekly") => weekly(),
        Some("--pass") => std::process::exit(pass_folders(&args[1..])),
        // Read-only: what a file's samples compress to, to check the skip test against reality.
        #[cfg(windows)]
        Some("--sample") => {
            for f in &args[1..] {
                let p = std::path::Path::new(f);
                let len = std::fs::metadata(p).map_or(0, |m| m.len());
                match win::wof::sample_ratio(p, len) {
                    Ok(r) => println!("{:.1}%\t{f}", r * 100.0),
                    Err(e) => println!("error {e}\t{f}"),
                }
            }
        }
        Some("--weekly-on") => std::process::exit(report(schedule::install())),
        Some("--weekly-off") => std::process::exit(report(schedule::remove())),
        Some("--preview") => {
            if let Some(name) = args.get(2) {
                ui::use_scheme(name);
            }
            if let Some(name) = args.get(3) {
                ui::use_bar_colors(name);
            }
            ui::run(Some(ui::Preview { out: args.get(1).map(Into::into).unwrap_or_else(|| "preview.bmp".into()) }))
        }
        _ => ui::run(None),
    }
}

fn report(r: Result<(), String>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => {
            println!("{e}");
            1
        }
    }
}

pub fn worker_threads(background: bool) -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    if background { (cores / 4).max(1) } else { cores.saturating_sub(1).max(1) }
}

/// What the scheduled task runs each time the PC goes idle: a pass over the ticked rows at the
/// lowest priority, unless the last finished pass is more recent than the chosen frequency.
fn weekly() {
    let config = Config::load();
    if let Some(last) = LastRun::load()
        && last.finished
        && store::now_secs().saturating_sub(last.ended_at) < config.frequency.interval_secs()
    {
        return;
    }
    priority::background_process();
    let Some(_lock) = PassLock::try_take() else { return };
    let targets = scope::targets(&config.weekly, &scope::drives());
    let progress = Progress::default();
    let skip = Mutex::new(SkipList::load());
    // The task gets stopped hard when the PC is used again, so progress is saved as it goes.
    let mut checkpoint = || {
        let _ = skip.lock().unwrap().save();
        let mut s = summary(&progress);
        s.finished = false;
        let _ = s.save();
    };
    pass::run(&targets, worker_threads(true), true, &progress, &skip, &mut checkpoint);
    let _ = skip.into_inner().unwrap().save();
    let _ = summary(&progress).save();
}

/// `--pass [--background] <folder>...`: one pass, for testing. Prints a summary line.
fn pass_folders(args: &[String]) -> i32 {
    let background = args.first().is_some_and(|a| a == "--background");
    let folders = if background { &args[1..] } else { args };
    if background {
        priority::background_process();
    }
    let drives = scope::drives();
    let mut targets = Vec::new();
    for f in folders {
        match scope::allowed_folder(std::path::Path::new(f), &drives) {
            Some(t) => targets.push(t),
            None => {
                println!("not allowed: {f}");
                return 2;
            }
        }
    }
    let Some(_lock) = PassLock::try_take() else {
        println!("another pass is running");
        return 3;
    };
    let progress = Progress::default();
    let skip = Mutex::new(SkipList::load());
    let mut checkpoint = || {
        let _ = skip.lock().unwrap().save();
    };
    pass::run(&targets, worker_threads(background), background, &progress, &skip, &mut checkpoint);
    let _ = skip.into_inner().unwrap().save();
    let s = summary(&progress);
    println!("checked {} compressed {} saved {} errors {}", s.checked, s.compressed, s.saved, s.errors);
    for e in progress.errors.lock().unwrap().iter() {
        println!("error: {e}");
    }
    0
}

pub fn summary(p: &Progress) -> LastRun {
    use std::sync::atomic::Ordering::Relaxed;
    LastRun {
        ended: store::local_time(),
        ended_at: store::now_secs(),
        checked: p.checked.load(Relaxed),
        compressed: p.compressed.load(Relaxed),
        saved: p.saved.load(Relaxed),
        errors: p.error_count.load(Relaxed),
        finished: !p.cancel.load(Relaxed),
    }
}
