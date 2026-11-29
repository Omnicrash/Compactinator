//! Every way replacing a file could go wrong, on throwaway files. The `as_admin` tests only do
//! something when the tests run as admin: `sudo <test program>`.

use super::*;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::process::{Child, Command, Stdio};

struct Sandbox {
    root: PathBuf,
    scratch: Scratch,
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        // Canonical: the temp folder's usual path goes through a link, which passes refuse.
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = base.join(format!("compactinator-test-{}-{name}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("files")).unwrap();
        let scratch = Scratch::open(&root, "scratch").unwrap();
        Sandbox { root, scratch }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join("files").join(name)
    }

    fn file(&self, name: &str) -> PathBuf {
        let p = self.path(name);
        std::fs::write(&p, text("original")).unwrap();
        p
    }

    fn compress(&self, path: &Path) -> io::Result<Outcome> {
        self.compress_with(path, &|_| {})
    }

    fn compress_with(&self, path: &Path, hook: &dyn Fn(Step)) -> io::Result<Outcome> {
        compress(path, &self.scratch, &|_, _| Ok(true), &|| false, hook)
    }

    /// For tests that interfere at `step`. Programs other tests start can hold a file for an
    /// instant, and then it's rightly left alone before `step`: only that is tried again, and only
    /// once it's clear that nothing changed.
    fn compress_reaching(&self, path: &Path, step: Step, hook: &dyn Fn(Step)) -> io::Result<Outcome> {
        for _ in 0..20 {
            let before = (std::fs::metadata(path).unwrap().ino(), std::fs::read(path).unwrap());
            let reached = std::cell::Cell::new(false);
            let r = self.compress_with(path, &|at| {
                reached.set(reached.get() || at == step);
                hook(at);
            });
            if reached.get() || !matches!(r, Ok(Outcome::Skipped(Why::InUse))) {
                return r;
            }
            println!("IN USE before {step:?}: {}", path.display());
            let after = (std::fs::metadata(path).unwrap().ino(), std::fs::read(path).unwrap());
            assert!(before == after, "left alone, but changed");
            assert!(self.left_behind().is_empty());
        }
        panic!("never got to {step:?}");
    }

    fn left_behind(&self) -> Vec<String> {
        self.scratch.entries().unwrap().iter().map(|n| n.to_string_lossy().into_owned()).collect()
    }

    #[track_caller]
    fn assert_untouched(&self, path: &Path, why: Why) {
        let before = std::fs::symlink_metadata(path).unwrap();
        assert_eq!(self.compress(path).unwrap(), Outcome::Skipped(why));
        let after = std::fs::symlink_metadata(path).unwrap();
        assert_eq!((before.ino(), before.ctime_nsec()), (after.ino(), after.ctime_nsec()));
        assert!(self.left_behind().is_empty(), "left behind: {:?}", self.left_behind());
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        run("/usr/bin/chflags", &["-R", "nouchg,nouappnd"], &self.root);
        run("/bin/chmod", &["-RN"], &self.root);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(word: &str) -> String {
    format!("{word}: a line that repeats a lot\n").repeat(20_000)
}

fn run(program: &str, args: &[&str], path: &Path) -> bool {
    Command::new(program).args(args).arg(path).stderr(Stdio::null()).status().unwrap().success()
}

fn compressed(path: &Path) -> bool {
    std::fs::symlink_metadata(path).unwrap().st_flags() & UF_COMPRESSED != 0
}

/// A program that keeps the file open until it's killed.
struct Holder(Child);

impl Holder {
    fn new(path: &Path) -> Holder {
        Holder(Command::new("/bin/sleep").arg("60").stdin(File::open(path).unwrap()).spawn().unwrap())
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn keeps_everything() {
    let s = Sandbox::new("keeps");
    for (name, size) in [("small", 5_000), ("one-block", 65_536), ("block-and-a-byte", 65_537), ("large", 9_000_001)] {
        let p = s.path(name);
        let contents: Vec<u8> = text("contents").bytes().cycle().take(size).collect();
        std::fs::write(&p, &contents).unwrap();
        assert!(run("/usr/bin/xattr", &["-w", "com.example.tag", "hello"], &p));
        assert!(run("/usr/bin/chflags", &["hidden"], &p));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(run("/usr/bin/touch", &["-t", "202401020304.05"], &p));
        let folder = std::fs::metadata(p.parent().unwrap()).unwrap();
        let open = File::open(&p).unwrap();
        let (before, added) = (Snapshot::of(&open).unwrap(), added_time(&open).unwrap());
        let meta = open.metadata().unwrap();
        drop(open);

        let outcome = s.compress(&p).unwrap();
        // A file of one or two disk blocks may not get smaller; then it has to stay as it was.
        if meta.blocks() > 16 {
            assert!(matches!(outcome, Outcome::Compressed { .. }), "{name}: {outcome:?}");
            assert!(compressed(&p));
            assert!(std::fs::metadata(&p).unwrap().blocks() < meta.blocks());
        }
        let open = File::open(&p).unwrap();
        assert_eq!(Snapshot::of(&open).unwrap(), before, "{name}");
        let now = added_time(&open).unwrap();
        assert_eq!((now.tv_sec, now.tv_nsec), (added.tv_sec, added.tv_nsec), "{name}: date added");
        assert_eq!(std::fs::read(&p).unwrap(), contents, "{name}");
        let after = std::fs::metadata(p.parent().unwrap()).unwrap();
        assert_eq!((after.mtime(), after.mtime_nsec()), (folder.mtime(), folder.mtime_nsec()), "{name}: folder date");
        assert!(s.left_behind().is_empty());
    }
}

#[test]
fn a_compressed_file_can_be_written_again() {
    use std::io::Write;
    let s = Sandbox::new("writable");
    let p = s.file("f");
    assert!(matches!(s.compress(&p).unwrap(), Outcome::Compressed { .. }));
    std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"more").unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("original") + "more");
}

#[test]
fn leaves_untested_kinds_alone() {
    let s = Sandbox::new("kinds");
    let p = s.file("acl");
    assert!(run("/bin/chmod", &["+a", "everyone deny delete"], &p));
    s.assert_untouched(&p, Why::Acl);

    std::fs::create_dir(s.path("inherits")).unwrap();
    assert!(run("/bin/chmod", &["+a", "everyone allow read,file_inherit"], &s.path("inherits")));
    let p = s.file("inherits/f");
    s.assert_untouched(&p, Why::Acl);

    for flag in ["uchg", "uappnd", "nodump"] {
        let p = s.file(flag);
        assert!(run("/usr/bin/chflags", &[flag], &p));
        s.assert_untouched(&p, Why::Flags);
    }
    for mode in [0o4755, 0o2755, 0o1644] {
        let p = s.file(&format!("mode-{mode:o}"));
        // Setgid isn't allowed for every group, and a sticky file only as admin.
        if std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).is_ok()
            && std::fs::metadata(&p).unwrap().mode() & 0o7000 != 0
        {
            s.assert_untouched(&p, Why::SpecialPermissions);
        }
    }
    let p = s.file("linked");
    std::fs::hard_link(&p, s.path("other-name")).unwrap();
    s.assert_untouched(&p, Why::HardLink);

    let p = s.path("tiny");
    std::fs::write(&p, "tiny").unwrap();
    s.assert_untouched(&p, Why::Size);
    let p = s.path("huge");
    File::create(&p).unwrap().set_len(MAX_SIZE).unwrap();
    s.assert_untouched(&p, Why::Size);

    let p = s.file("fork");
    assert!(run("/usr/bin/xattr", &["-w", "com.apple.ResourceFork", "data"], &p));
    s.assert_untouched(&p, Why::ResourceFork);

    let p = s.path("pipe");
    assert!(run("/usr/bin/mkfifo", &[], &p));
    s.assert_untouched(&p, Why::NotAFile);

    let p = s.file("twice");
    assert!(matches!(s.compress(&p).unwrap(), Outcome::Compressed { .. }));
    s.assert_untouched(&p, Why::AlreadyCompressed);
}

/// Another program keeps adding, resizing and removing an attribute: never an error, and the last
/// one is always there.
#[test]
fn survives_changing_attributes() {
    let s = Sandbox::new("attributes");
    let p = s.file("f");
    let script = r#"for i in $(seq 60); do xattr -w com.example.a "$i" "$0"; xattr -w com.example.a "longer value $i" "$0"; xattr -d com.example.a "$0"; done; xattr -w com.example.a last "$0""#;
    let mut child = Command::new("/bin/sh").args(["-c", script]).arg(&p).spawn().unwrap();
    let mut results = Vec::new();
    while child.try_wait().unwrap().is_none() {
        let r = s.compress(&p);
        assert!(r.is_ok(), "{r:?}");
        results.push(r.unwrap());
        // Compressed: nothing left to do.
        if compressed(&p) {
            break;
        }
    }
    let status = child.wait().unwrap();
    println!("ATTRIBUTES: {results:?}");
    let last = xattrs(&File::open(&p).unwrap()).unwrap();
    assert!(status.success());
    assert!(last.contains(&(b"com.example.a".to_vec(), b"last".to_vec())), "{last:?}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("original"));
    assert!(s.left_behind().is_empty());

    // Straight at the reading, where the two meet far more often.
    let open = File::open(&p).unwrap();
    let mut child = Command::new("/bin/sh").args(["-c", script]).arg(&p).spawn().unwrap();
    while child.try_wait().unwrap().is_none() {
        xattrs(&open).unwrap();
    }
}

/// macOS rewrites some download markers when they're copied. Whichever it does with these, a file
/// is either left alone or keeps its marker exactly.
#[test]
fn download_markers_stay_exactly_the_same() {
    let s = Sandbox::new("marker");
    for (i, agent) in ["Safari", "Some App", "Some\\x20App", "com.example.app", "", "A;B"].iter().enumerate() {
        let p = s.file(&format!("f{i}"));
        let value = format!("0081;65a1b2c3;{agent};");
        if !run("/usr/bin/xattr", &["-w", "com.apple.quarantine", &value], &p) {
            continue;
        }
        let before = xattrs(&File::open(&p).unwrap()).unwrap();
        let inode = std::fs::metadata(&p).unwrap().ino();
        match s.compress(&p).unwrap() {
            Outcome::Compressed { .. } => {}
            Outcome::Skipped(Why::Attributes) => assert_eq!(std::fs::metadata(&p).unwrap().ino(), inode),
            other => panic!("{agent:?}: {other:?}"),
        }
        println!("MARKER: {agent:?} compressed: {}", compressed(&p));
        assert_eq!(xattrs(&File::open(&p).unwrap()).unwrap(), before, "{agent:?}");
        assert!(s.left_behind().is_empty());
    }
}

#[test]
fn leaves_what_does_not_shrink() {
    let s = Sandbox::new("noise");
    let p = s.path("noise");
    let mut x = 1u64;
    let noise: Vec<u8> = (0..500_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    std::fs::write(&p, &noise).unwrap();
    let before = std::fs::metadata(&p).unwrap().ino();
    assert_eq!(s.compress(&p).unwrap(), Outcome::NotWorthIt);
    assert_eq!(std::fs::metadata(&p).unwrap().ino(), before);
    assert!(s.left_behind().is_empty());
}

#[test]
fn stops_halfway_without_a_trace() {
    let s = Sandbox::new("stop");
    let p = s.file("f");
    for after in [0, 1, 3, 11] {
        let asked = std::cell::Cell::new(0);
        let stop = || asked.replace(asked.get() + 1) >= after;
        assert_eq!(compress(&p, &s.scratch, &|_, _| Ok(true), &stop, &|_| {}).unwrap(), Outcome::Stopped);
        assert!(!compressed(&p));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text("original"));
        assert!(s.left_behind().is_empty());
    }
}

#[test]
fn refuses_links() {
    let s = Sandbox::new("links");
    let target = s.file("target");
    symlink(&target, s.path("link")).unwrap();
    assert_eq!(s.compress(&s.path("link")).unwrap(), Outcome::Skipped(Why::NotAFile));
    // Anywhere in the path, not only at its end.
    symlink(s.root.join("files"), s.root.join("way-in")).unwrap();
    assert!(s.compress(&s.root.join("way-in/target")).is_err());
    assert!(!compressed(&target));
}

/// The attack on an admin pass: the folder is swapped for a link to another one mid-way.
#[test]
fn a_folder_swapped_for_a_link_leads_nowhere() {
    for step in [Step::BeforeCheck, Step::BeforeSwap, Step::AfterSwap] {
        let s = Sandbox::new(&format!("attack-{step:?}"));
        let victims = s.root.join("victims");
        std::fs::create_dir(&victims).unwrap();
        std::fs::write(victims.join("f"), "victim").unwrap();
        let victim = std::fs::metadata(victims.join("f")).unwrap();
        let p = s.file("f");
        let moved = s.root.join("moved");
        let _ = s.compress_reaching(&p, step, &|at| {
            if at == step {
                std::fs::rename(s.root.join("files"), &moved).unwrap();
                symlink(&victims, s.root.join("files")).unwrap();
            }
        });
        let now = std::fs::metadata(victims.join("f")).unwrap();
        assert_eq!((victim.ino(), victim.ctime_nsec()), (now.ino(), now.ctime_nsec()), "{step:?}");
        assert_eq!(std::fs::read_to_string(victims.join("f")).unwrap(), "victim");
        assert_eq!(std::fs::read_to_string(moved.join("f")).unwrap(), text("original"));
    }
}

#[test]
fn a_newer_save_always_wins() {
    for step in [Step::BeforeCheck, Step::BeforeLastLook, Step::BeforeSwap, Step::AfterSwap, Step::AfterUseCheck] {
        // Saved the way most apps do: a new file moved over the old one.
        let s = Sandbox::new(&format!("save-{step:?}"));
        let p = s.file("f");
        let r = s.compress_reaching(&p, step, &|at| {
            if at == step {
                std::fs::write(s.path("new"), text("newer")).unwrap();
                std::fs::rename(s.path("new"), &p).unwrap();
            }
        });
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text("newer"), "{step:?}: {r:?}");
        assert!(s.left_behind().is_empty(), "{step:?}: {r:?} {:?}", s.left_behind());

        // Written into the file itself.
        let s = Sandbox::new(&format!("write-{step:?}"));
        let p = s.file("f");
        let r = s.compress_reaching(&p, step, &|at| {
            if at == step {
                use std::io::Write;
                std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"newer").unwrap();
            }
        });
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text("original") + "newer", "{step:?}: {r:?}");
        assert!(s.left_behind().is_empty(), "{step:?}: {r:?} {:?}", s.left_behind());

        // Same size, and the modified date put back.
        let s = Sandbox::new(&format!("sneaky-{step:?}"));
        let p = s.file("f");
        let r = s.compress_reaching(&p, step, &|at| {
            if at == step && step == Step::BeforeCheck {
                let date = std::fs::metadata(&p).unwrap().modified().unwrap();
                let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.write_all_at(b"ORIGINAL", 0).unwrap();
                f.set_modified(date).unwrap();
            }
        });
        if step == Step::BeforeCheck {
            assert_eq!(r.unwrap(), Outcome::Skipped(Why::Changed));
            assert!(std::fs::read_to_string(&p).unwrap().starts_with("ORIGINAL"));
        }

        // Deleted: it has to stay deleted.
        let s = Sandbox::new(&format!("delete-{step:?}"));
        let p = s.file("f");
        let r = s.compress_reaching(&p, step, &|at| {
            if at == step {
                std::fs::remove_file(&p).unwrap();
            }
        });
        assert!(!p.exists(), "{step:?}: {r:?}");
        assert!(s.left_behind().is_empty(), "{step:?}: {r:?} {:?}", s.left_behind());
    }
}

/// A write through a handle that was open before the swap, landing in the original after it.
#[test]
fn a_write_to_the_swapped_out_original_is_put_back() {
    let s = Sandbox::new("late-write");
    let p = s.file("f");
    let inode = std::fs::metadata(&p).unwrap().ino();
    let handle = std::cell::RefCell::new(None);
    let r = s.compress_reaching(&p, Step::AfterSwap, &|at| match at {
        Step::BeforeSwap => *handle.borrow_mut() = Some(std::fs::OpenOptions::new().write(true).open(&p).unwrap()),
        Step::AfterSwap => handle.borrow().as_ref().unwrap().write_all_at(b"CHANGED!", 0).unwrap(),
        _ => {}
    });
    assert_eq!(r.unwrap(), Outcome::Skipped(Why::Changed));
    assert_eq!(std::fs::metadata(&p).unwrap().ino(), inode);
    assert!(std::fs::read_to_string(&p).unwrap().starts_with("CHANGED!"));
    assert!(s.left_behind().is_empty());
}

/// A save during the first in-use check never gets as far as a swap: after one, programs would see
/// the older version for a moment.
#[test]
fn a_save_before_the_last_look_prevents_the_swap() {
    let s = Sandbox::new("last-look");
    let p = s.file("f");
    let r = s.compress_reaching(&p, Step::BeforeLastLook, &|at| match at {
        Step::BeforeLastLook => std::fs::write(&p, text("newer")).unwrap(),
        Step::BeforeSwap | Step::AfterSwap => panic!("got to {at:?}"),
        _ => {}
    });
    assert_eq!(r.unwrap(), Outcome::Skipped(Why::Changed));
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("newer"));
}

/// The save beat the swap: it goes back before the slow in-use check, not after it.
#[test]
fn a_save_right_before_the_swap_goes_back_at_once() {
    let s = Sandbox::new("at-once");
    let p = s.file("f");
    let r = s.compress_reaching(&p, Step::BeforeSwap, &|at| match at {
        Step::BeforeSwap => std::fs::write(&p, text("newer")).unwrap(),
        Step::AfterUseCheck => panic!("only noticed after the in-use check"),
        _ => {}
    });
    assert_eq!(r.unwrap(), Outcome::Skipped(Why::Changed));
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("newer"));
    assert!(s.left_behind().is_empty());
}

/// The original has to go back, and right then a program saves under its name. What it saved has to
/// end up in place, and the other version has to be kept.
#[test]
fn a_save_while_the_original_goes_back_stays_in_place() {
    for how in ["write", "replace", "late"] {
        let s = Sandbox::new(&format!("put-back-{how}"));
        let p = s.file("f");
        let handle = std::cell::RefCell::new(None);
        let child = std::cell::RefCell::new(None);
        let r = s.compress_reaching(&p, Step::BeforePutBack, &|at| match at {
            Step::BeforeSwap => *handle.borrow_mut() = Some(std::fs::OpenOptions::new().write(true).open(&p).unwrap()),
            Step::AfterSwap => handle.borrow_mut().take().unwrap().write_all_at(b"HANDLE!!", 0).unwrap(),
            Step::BeforePutBack => match how {
                "write" => std::fs::write(&p, text("newer")).unwrap(),
                "replace" => {
                    std::fs::write(s.path("new"), text("newer")).unwrap();
                    std::fs::rename(s.path("new"), &p).unwrap();
                }
                // Another program opens it now and only writes later.
                _ => {
                    let file = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
                    let script = "sleep 0.5; echo late";
                    *child.borrow_mut() = Some(Command::new("/bin/sh").args(["-c", script]).stdout(file).spawn().unwrap());
                }
            },
            _ => {}
        });
        if let Some(mut c) = child.take() {
            c.wait().unwrap();
        }
        assert!(r.is_err(), "{how}: {r:?}");
        let expected = if how == "late" { text("original") + "late\n" } else { text("newer") };
        assert!(std::fs::read_to_string(&p).unwrap() == expected, "{how}: {r:?}");
        let left = s.left_behind();
        let kept: Vec<&String> = left.iter().filter(|n| !n.ends_with(NOTE)).collect();
        assert!(kept.len() == 1 && kept[0].starts_with(KEPT), "{how}: {left:?}");
        let kept = std::fs::read_to_string(s.root.join("scratch").join(kept[0])).unwrap();
        assert!(kept.starts_with("HANDLE!!"), "{how}");
    }
}

/// A program only reads the copy while it's in place: once it's done, nothing is left behind.
#[test]
fn a_reader_while_the_original_goes_back_leaves_nothing() {
    let s = Sandbox::new("put-back-reader");
    let p = s.file("f");
    let handle = std::cell::RefCell::new(None);
    let child = std::cell::RefCell::new(None);
    let r = s.compress_reaching(&p, Step::BeforePutBack, &|at| match at {
        Step::BeforeSwap => *handle.borrow_mut() = Some(std::fs::OpenOptions::new().write(true).open(&p).unwrap()),
        Step::AfterSwap => handle.borrow_mut().take().unwrap().write_all_at(b"HANDLE!!", 0).unwrap(),
        Step::BeforePutBack => {
            *child.borrow_mut() =
                Some(Command::new("/bin/sleep").arg("0.5").stdin(File::open(&p).unwrap()).spawn().unwrap())
        }
        _ => {}
    });
    child.borrow_mut().as_mut().unwrap().wait().unwrap();
    assert_eq!(r.unwrap(), Outcome::Skipped(Why::Changed));
    assert!(std::fs::read_to_string(&p).unwrap().starts_with("HANDLE!!"));
    assert!(s.left_behind().is_empty(), "{:?}", s.left_behind());
}

/// A program has the original open when the in-use check looks, or writes and closes it right
/// after: both have to end with its write in place.
#[test]
fn a_write_between_the_last_two_checks_is_put_back() {
    let s = Sandbox::new("last-write");
    let p = s.file("f");
    let handle = std::cell::RefCell::new(None);
    let r = s.compress_reaching(&p, Step::AfterUseCheck, &|at| match at {
        Step::BeforeSwap => *handle.borrow_mut() = Some(std::fs::OpenOptions::new().write(true).open(&p).unwrap()),
        Step::AfterUseCheck => handle.borrow_mut().take().unwrap().write_all_at(b"CHANGED!", 0).unwrap(),
        _ => {}
    });
    assert_eq!(r.unwrap(), Outcome::Skipped(Why::Changed));
    assert!(std::fs::read_to_string(&p).unwrap().starts_with("CHANGED!"));
    assert!(s.left_behind().is_empty());

    // For real: another program that writes after the swap, then closes the file.
    for wait in ["0", "0.02", "0.05", "0.1", "0.15", "0.3"] {
        let p = s.file(&format!("real-{wait}"));
        let child = std::cell::RefCell::new(None);
        let r = s.compress_with(&p, &|at| match at {
            Step::BeforeSwap => {
                let file = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
                let script = format!("sleep {wait}; echo late");
                *child.borrow_mut() = Some(Command::new("/bin/sh").args(["-c", &script]).stdout(file).spawn().unwrap());
            }
            _ => {}
        });
        child.borrow_mut().as_mut().unwrap().wait().unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text("original") + "late\n", "{wait}: {r:?}");
        assert!(s.left_behind().is_empty());
    }
}

#[test]
fn a_permission_change_after_the_swap_is_put_back() {
    let s = Sandbox::new("late-chmod");
    let p = s.file("f");
    let handle = File::open(&p).unwrap();
    let r = s.compress_reaching(&p, Step::AfterSwap, &|at| {
        if at == Step::AfterSwap {
            handle.set_permissions(std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    });
    assert_eq!(r.unwrap(), Outcome::Skipped(Why::Changed));
    assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
}

/// Both versions changed at once: the newest stays in place and the other one is kept.
#[test]
fn two_changes_at_once_lose_nothing() {
    let s = Sandbox::new("both");
    let p = s.file("f");
    let handle = std::cell::RefCell::new(None);
    let r = s.compress_reaching(&p, Step::AfterSwap, &|at| match at {
        Step::BeforeSwap => *handle.borrow_mut() = Some(std::fs::OpenOptions::new().write(true).open(&p).unwrap()),
        Step::AfterSwap => {
            handle.borrow().as_ref().unwrap().write_all_at(b"HANDLE!!", 0).unwrap();
            std::fs::write(&p, text("newer")).unwrap();
        }
        _ => {}
    });
    assert!(r.is_err());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("newer"));
    let left = s.left_behind();
    let kept: Vec<&String> = left.iter().filter(|n| !n.ends_with(NOTE)).collect();
    assert!(left.len() == 2 && kept.len() == 1 && kept[0].starts_with(KEPT), "{left:?}");
    assert!(std::fs::read_to_string(s.root.join("scratch").join(kept[0])).unwrap().starts_with("HANDLE!!"));
    s.scratch.clear().unwrap();
    assert_eq!(s.left_behind(), left);
}

#[test]
fn leaves_files_in_use() {
    let s = Sandbox::new("in-use");
    let p = s.file("open");
    let holder = Holder::new(&p);
    s.assert_untouched(&p, Why::InUse);
    drop(holder);
    assert!(matches!(s.compress(&p).unwrap(), Outcome::Compressed { .. }));

    // Opened between the checks and the swap: noticed afterwards, and the original goes back.
    for step in [Step::BeforeCheck, Step::BeforeSwap] {
        let p = s.file(&format!("late-{step:?}"));
        let inode = std::fs::metadata(&p).unwrap().ino();
        let holder = std::cell::RefCell::new(None);
        let r = s.compress_with(&p, &|at| {
            if at == step {
                *holder.borrow_mut() = Some(Holder::new(&p));
            }
        });
        assert_eq!(r.unwrap(), Outcome::Skipped(Why::InUse), "{step:?}");
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), inode, "{step:?}");
        assert!(s.left_behind().is_empty());
    }
}

/// Run by `leaves_running_programs` from a copy of this test program.
#[test]
#[ignore]
fn sleeper() {
    std::thread::sleep(std::time::Duration::from_secs(30));
}

/// A running program has its file loaded, not open.
#[test]
fn leaves_running_programs() {
    let s = Sandbox::new("running");
    let p = s.path("program");
    std::fs::copy(std::env::current_exe().unwrap(), &p).unwrap();
    // Intel test programs aren't signed by themselves.
    assert!(run("/usr/bin/codesign", &["--force", "--sign", "-"], &p));
    assert!(run("/usr/bin/codesign", &["--verify", "--strict"], &p), "signature before");
    let child = Command::new(&p)
        .args(["--ignored", "--exact", "mac::replace::tests::sleeper"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut running = Holder(child);
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(running.0.try_wait().unwrap().is_none(), "the program should still be running");
    s.assert_untouched(&p, Why::InUse);
    drop(running);
    assert!(matches!(s.compress(&p).unwrap(), Outcome::Compressed { .. }));
    assert!(run("/usr/bin/codesign", &["--verify", "--strict"], &p), "signature after");
}

#[test]
fn scratch_is_private_and_cleans_up() {
    let s = Sandbox::new("scratch");
    let dir = s.root.join("scratch");
    assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    s.scratch.can_swap().unwrap();
    assert!(s.left_behind().is_empty());
    let mut copy = s.scratch.temp().unwrap();
    copy.keep = true;
    drop(copy);
    std::fs::write(dir.join("new-1-1"), "").unwrap();
    assert_eq!(s.left_behind().len(), 2);
    std::fs::write(dir.join("kept-1-2"), "kept").unwrap();
    assert!(s.scratch.clear().unwrap().is_empty());
    assert_eq!(s.left_behind(), ["kept-1-2"]);

    std::fs::create_dir(s.root.join("open")).unwrap();
    std::fs::set_permissions(s.root.join("open"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Scratch::open(&s.root, "open").is_err());
    symlink(&dir, s.root.join("link")).unwrap();
    assert!(Scratch::open(&s.root, "link").is_err());

    // Its parent's access rules don't reach the copies.
    let parent = s.root.join("rules");
    std::fs::create_dir(&parent).unwrap();
    assert!(run("/bin/chmod", &["+a", "everyone allow read,file_inherit,directory_inherit"], &parent));
    let inner = Scratch::open(&parent, "scratch").unwrap();
    assert!(!has_acl(&inner.temp().unwrap().file).unwrap());
}

/// Run by `a_kill_after_the_swap_loses_nothing`: compresses the file and dies right after the swap.
#[test]
#[ignore]
fn killed_after_the_swap() {
    let Some(root) = std::env::var_os("COMPACTINATOR_KILL_TEST").map(PathBuf::from) else { return };
    let scratch = Scratch::open(&root, "scratch").unwrap();
    let path = root.join("files/f");
    let _ = compress(&path, &scratch, &|_, _| Ok(true), &|| false, &|at| match at {
        // A newer save that the swap takes out of the folder: the only copy of it.
        Step::BeforeSwap if std::env::var_os("COMPACTINATOR_KILL_SAVE").is_some() => {
            std::fs::write(root.join("files/new"), text("newer")).unwrap();
            std::fs::rename(root.join("files/new"), &path).unwrap();
        }
        Step::AfterSwap => {
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            // The signal can take a moment to reach this thread: nothing more may happen meanwhile.
            loop {
                std::thread::park();
            }
        }
        _ => {}
    });
    unreachable!();
}

/// Has another copy of this program killed right after its swap.
fn kill_after_swap(s: &Sandbox, newer_save: bool) {
    use std::os::unix::process::ExitStatusExt;
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--ignored", "--exact", "mac::replace::tests::killed_after_the_swap"])
        .env("COMPACTINATOR_KILL_TEST", &s.root)
        .stdout(Stdio::null());
    if newer_save {
        child.env("COMPACTINATOR_KILL_SAVE", "1");
    }
    assert_eq!(child.status().unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn a_kill_after_the_swap_loses_nothing() {
    let s = Sandbox::new("kill");
    let p = s.file("f");
    kill_after_swap(&s, true);
    let in_place = std::fs::read_to_string(&p).unwrap().lines().next().unwrap().to_string();
    let found = s.left_behind();
    let messages = s.scratch.clear().unwrap();
    assert_eq!(messages.len(), 1, "in place: {in_place}; scratch had {found:?}");
    // It says which file it is.
    assert!(messages[0].starts_with(&*p.to_string_lossy()), "{messages:?}");
    let left = s.left_behind();
    let kept = left.iter().find(|n| n.starts_with(KEPT) && !n.ends_with(NOTE)).unwrap();
    assert_eq!(std::fs::read_to_string(s.root.join("scratch").join(kept)).unwrap(), text("newer"));
    assert!(s.scratch.clear().unwrap().is_empty());
    assert_eq!(s.left_behind(), left);
}

#[test]
fn a_kill_after_the_swap_leaves_no_duplicate() {
    let s = Sandbox::new("kill-same");
    let p = s.file("f");
    kill_after_swap(&s, false);
    assert!(compressed(&p));
    assert_eq!(s.left_behind().len(), 2);
    // A program still has the original open and may write to it: not yet.
    let original = s.left_behind().into_iter().find(|n| !n.ends_with(NOTE)).unwrap();
    let holder = Holder::new(&s.root.join("scratch").join(&original));
    assert!(s.scratch.clear().unwrap().is_empty());
    assert_eq!(s.left_behind().len(), 2);
    drop(holder);
    assert!(s.scratch.clear().unwrap().is_empty());
    assert!(s.left_behind().is_empty(), "{:?}", s.left_behind());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("original"));
}

/// The compressed file was saved again after the kill: what's left isn't a duplicate any more.
#[test]
fn a_kill_then_a_save_keeps_both() {
    let s = Sandbox::new("kill-save");
    let p = s.file("f");
    kill_after_swap(&s, false);
    std::fs::write(&p, text("newer")).unwrap();
    assert_eq!(s.scratch.clear().unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("newer"));
    let left = s.left_behind();
    let kept = left.iter().find(|n| n.starts_with(KEPT) && !n.ends_with(NOTE)).unwrap();
    assert_eq!(std::fs::read_to_string(s.root.join("scratch").join(kept)).unwrap(), text("original"));
}

/// Run by hand on real files: everything up to the swap, which it never gets to. Prints totals
/// only, no file names. `COMPACTINATOR_DRY_RUN` is the folders, with `:` in between.
#[test]
#[ignore]
fn dry_run() {
    struct NoSwap;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    let Some(roots) = std::env::var_os("COMPACTINATOR_DRY_RUN") else { return };
    crate::mac::pass::never_download();
    std::panic::set_hook(Box::new(|info| {
        if !info.payload().is::<NoSwap>() {
            eprintln!("{info}");
        }
    }));
    let s = Sandbox::new("dry");
    let mut files = Vec::new();
    let mut stack: Vec<PathBuf> = std::env::split_paths(&roots).collect();
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() && !["Mobile Documents", "CloudStorage"].iter().any(|n| e.file_name() == *n) {
                stack.push(e.path());
            } else if meta.is_file() && meta.len() > MIN_SIZE && meta.len() <= 64 << 20 {
                files.push(e.path());
            }
        }
    }
    let tally: Mutex<BTreeMap<String, usize>> = Default::default();
    let count = |what: String| *tally.lock().unwrap().entry(what).or_default() += 1;
    let next = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(f) = files.get(next.fetch_add(1, Relaxed) as usize) {
                    let run = std::panic::AssertUnwindSafe(|| {
                        s.compress_with(f, &|_| std::panic::panic_any(NoSwap))
                    });
                    let result = match std::panic::catch_unwind(run) {
                        Ok(Ok(outcome)) => format!("{outcome:?}"),
                        Ok(Err(e)) => format!("ERROR {e}"),
                        Err(p) if p.is::<NoSwap>() => "would be swapped in".into(),
                        Err(_) => "PANIC".into(),
                    };
                    count(result);
                    if let Ok(open) = open_at(
                        libc::AT_FDCWD,
                        &cstring(f.as_os_str().as_bytes()).unwrap(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                        0,
                    ) {
                        for (name, _) in xattrs(&open).unwrap_or_default() {
                            count(format!("xattr {}", String::from_utf8_lossy(&name)));
                        }
                    }
                }
            });
        }
    });
    println!("DRY: {} files", files.len());
    for (what, n) in tally.into_inner().unwrap() {
        println!("DRY: {n:6}  {what}");
    }
    assert!(s.left_behind().is_empty());
}

/// Run by `survives_constant_saving`, as a program of its own: the in-use check leaves out the
/// program it runs in. Saves a file over and over, and checks each save before the next one.
#[test]
#[ignore]
fn saver() {
    let Some(root) = std::env::var_os("COMPACTINATOR_SAVER").map(PathBuf::from) else { return };
    let micros: u64 = std::env::var("COMPACTINATOR_SAVER_PAUSE").unwrap().parse().unwrap();
    let one = std::time::Duration::from_micros(micros);
    let (p, new) = (root.join("files/f"), root.join("files/new"));
    let mut stale = 0;
    for i in 0..300u32 {
        let contents = text(&format!("save {i}"));
        if i % 2 == 0 {
            std::fs::write(&new, &contents).unwrap();
            std::fs::rename(&new, &p).unwrap();
        } else {
            std::fs::write(&p, &contents).unwrap();
        }
        std::thread::sleep(one * (i % 41) / 20);
        let started = std::time::Instant::now();
        let mut first = true;
        loop {
            let seen = std::fs::read_to_string(&p).unwrap();
            if seen == contents {
                break;
            }
            if first {
                first = false;
                stale += 1;
                println!("STALE: save {i} read as {:?}", seen.lines().next());
            }
            assert!(started.elapsed().as_secs() < 10, "save {i} was lost");
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        if !first {
            println!("STALE: save {i} back after {:?}", started.elapsed());
        }
    }
    std::fs::write(root.join("stale"), stale.to_string()).unwrap();
}

/// Another program keeps saving a file, by replacing it and by writing into it, while it's
/// compressed over and over. Whatever was saved last has to be there, every time.
#[test]
fn survives_constant_saving() {
    let s = Sandbox::new("busy");
    let p = s.file("f");
    // Saves are spread over twice the time a compression takes, so they land at every point of one.
    let started = std::time::Instant::now();
    assert!(matches!(s.compress(&p).unwrap(), Outcome::Compressed { .. }));
    let one = started.elapsed();
    let mut saver = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--nocapture", "mac::replace::tests::saver"])
        .env("COMPACTINATOR_SAVER", &s.root)
        .env("COMPACTINATOR_SAVER_PAUSE", one.as_micros().to_string())
        .spawn()
        .unwrap();
    let (mut compressions, mut changed, mut in_use, mut other) = (0, 0, 0, 0);
    let mut errors = Vec::new();
    let status = loop {
        match s.compress(&p) {
            Ok(Outcome::Compressed { .. }) => compressions += 1,
            Ok(Outcome::Skipped(Why::Changed)) => changed += 1,
            Ok(Outcome::Skipped(Why::InUse)) => in_use += 1,
            Ok(_) => other += 1,
            Err(e) => errors.push(e.to_string()),
        }
        if let Some(status) = saver.try_wait().unwrap() {
            break status;
        }
    };
    errors.sort();
    errors.dedup();
    println!("BUSY: one takes {one:?}, compressed {compressions}, changed {changed}, in use {in_use}, other {other}");
    println!("BUSY: errors {errors:?}, left {:?}", s.left_behind());
    assert!(status.success(), "a save was lost");
    assert!(errors.iter().all(|e| e.contains("changed twice at once")), "{errors:?}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text("save 299"));
    let stale: u32 = std::fs::read_to_string(s.root.join("stale")).unwrap().parse().unwrap();
    println!("BUSY: the older version was seen {stale} times");
    assert!(compressions >= 10 && changed >= 10, "the two never met: {compressions}, {changed}");
    // A save can land between the last look and the swap, but those are next to each other.
    assert!(stale <= 3, "the older version was seen {stale} times");
}

#[test]
fn as_admin_keeps_the_owner() {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("SKIPPED: not admin");
        return;
    }
    let s = Sandbox::new("owner");
    for (i, (uid, gid)) in [(501, 20), (502, 80), (0, 0), (4242, 4343)].into_iter().enumerate() {
        let p = s.file(&format!("f{i}"));
        std::os::unix::fs::chown(&p, Some(uid), Some(gid)).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(s.compress(&p).unwrap(), Outcome::Compressed { .. }));
        let m = std::fs::metadata(&p).unwrap();
        assert_eq!((m.uid(), m.gid(), m.mode() & 0o7777), (uid, gid, 0o600));
        assert!(compressed(&p));
    }
}

#[test]
fn as_admin_protected_folders_leave_nothing_behind() {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("SKIPPED: not admin");
        return;
    }
    let s = Sandbox::new("protected");
    let p = s.file("f");
    let dir = p.parent().unwrap();
    for (on, off) in [(["chflags", "uchg"], ["chflags", "nouchg"]), (["chmod", "+a"], ["chmod", "-N"])] {
        let ok = if on[0] == "chflags" {
            run("/usr/bin/chflags", &[on[1]], dir)
        } else {
            run("/bin/chmod", &[on[1], "everyone deny delete_child"], dir)
        };
        assert!(ok);
        let r = s.compress(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text("original"), "{r:?}");
        assert!(s.left_behind().is_empty(), "{r:?}");
        assert!(run(if off[0] == "chflags" { "/usr/bin/chflags" } else { "/bin/chmod" }, &[off[1]], dir));
    }
}

/// How long small files take, most of it waiting for the drive: run by hand.
#[test]
#[ignore]
fn speed() {
    let s = Sandbox::new("speed");
    let files: Vec<PathBuf> = (0..300).map(|i| s.path(&format!("f{i}"))).collect();
    for f in &files {
        std::fs::write(f, &text("small")[..40_000]).unwrap();
    }
    let mut sync = std::time::Duration::ZERO;
    let started = std::time::Instant::now();
    for f in &files {
        assert!(matches!(s.compress(f).unwrap(), Outcome::Compressed { .. }));
    }
    let all = started.elapsed();
    let more: Vec<PathBuf> = (0..300).map(|i| s.path(&format!("p{i}"))).collect();
    for f in &more {
        std::fs::write(f, &text("small")[..40_000]).unwrap();
    }
    let folder = std::fs::metadata(s.root.join("files")).unwrap();
    let next = AtomicU64::new(0);
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(f) = more.get(next.fetch_add(1, Relaxed) as usize) {
                    assert!(matches!(s.compress(f).unwrap(), Outcome::Compressed { .. }));
                }
            });
        }
    });
    println!("SPEED: {:?} per file, 4 at once", started.elapsed() / 300);
    let after = std::fs::metadata(s.root.join("files")).unwrap();
    assert_eq!((after.mtime(), after.mtime_nsec()), (folder.mtime(), folder.mtime_nsec()));
    let started = std::time::Instant::now();
    let open = File::open(&more[0]).unwrap();
    for _ in 0..20 {
        in_use(&open).unwrap();
    }
    println!("SPEED: one in-use check {:?}", started.elapsed() / 20);
    for i in 0..100 {
        let f = File::create(s.path(&format!("sync{i}"))).unwrap();
        f.write_all_at(&[b'x'; 20_000], 0).unwrap();
        let t = std::time::Instant::now();
        check(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_FULLFSYNC) }).unwrap();
        sync += t.elapsed();
    }
    println!("SPEED: {:?} per file, of which a full sync is about {:?}", all / 300, sync / 100);
}

/// Run by hand as admin (`macos/admin-test.sh`), on folders made for it: the real place for copies,
/// in the Applications folder and in someone's Documents. Doesn't touch any settings or results.
#[test]
#[ignore]
fn admin_session() {
    let Some(roots) = std::env::var_os("COMPACTINATOR_ADMIN_TEST") else { return };
    assert_eq!(unsafe { libc::geteuid() }, 0, "not admin");
    let _lock = crate::mac::priority::PassLock::try_take().expect("a pass is running");
    crate::mac::pass::never_download();
    let scratch = Scratch::open(&crate::mac::state_dir(), "copies").unwrap();
    scratch.can_swap().unwrap();
    assert!(scratch.entries().unwrap().is_empty(), "the folder for copies isn't empty");
    let mut failed = 0;
    for root in std::env::split_paths(&roots) {
        assert!(root.to_string_lossy().contains("CompactinatorAdminTest"), "{root:?} isn't a test folder");
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap().flatten() {
                let meta = e.metadata().unwrap();
                if meta.is_dir() {
                    stack.push(e.path());
                } else if meta.is_file() {
                    let open = File::open(e.path()).unwrap();
                    let before = (Snapshot::of(&open).unwrap(), std::fs::read(e.path()).unwrap());
                    drop(open);
                    let r = compress(&e.path(), &scratch, &|_, _| Ok(true), &|| false, &|_| {});
                    let open = File::open(e.path()).unwrap();
                    let same = (Snapshot::of(&open).unwrap(), std::fs::read(e.path()).unwrap()) == before;
                    let (uid, gid) = (meta.uid(), meta.gid());
                    println!("ADMIN: {} {uid}:{gid} same: {same} {r:?}", e.path().display());
                    failed += (!same || r.is_err()) as usize;
                }
            }
        }
    }
    println!("ADMIN: left behind {:?}", scratch.entries().unwrap());
    println!("ADMIN: failed {failed}");
    assert!(failed == 0 && scratch.entries().unwrap().is_empty());
}

/// Run by the tests below, as a program of its own: a real pass over `files`, with its copies in a
/// temp folder of its own (`TMPDIR`).
#[test]
#[ignore]
fn pass_child() {
    let Some(root) = std::env::var_os("COMPACTINATOR_PASS_TEST").map(PathBuf::from) else { return };
    let mode = std::env::var("COMPACTINATOR_PASS_MODE").unwrap();
    let target = crate::pass::Target { path: root.join("files"), on_system_drive: false };
    let progress = crate::pass::Progress::default();
    let skip = Mutex::new(crate::store::SkipList::load());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let started = Instant::now();
            while progress.in_flight.load(Relaxed) == 0 {
                assert!(started.elapsed() < Duration::from_secs(60), "nothing started");
                std::thread::sleep(Duration::from_millis(1));
            }
            match mode.as_str() {
                "stop" => progress.pause.store(true, Relaxed),
                "take-back" => {
                    progress.pause.store(true, Relaxed);
                    std::thread::sleep(Duration::from_millis(50));
                    assert!(!progress.cancel.load(Relaxed), "already stopped");
                    progress.pause.store(false, Relaxed);
                }
                // The way macOS does it when shutting down.
                "terminate" => unsafe {
                    libc::kill(libc::getpid(), libc::SIGTERM);
                },
                _ => {}
            }
        });
        crate::mac::pass::run(&[target], 2, false, &progress, &skip, &mut || {});
    });
    let (done, stopped) = (progress.compressed.load(Relaxed), progress.cancel.load(Relaxed));
    let errors = progress.errors.lock().unwrap().clone();
    let busy = (progress.in_flight.load(Relaxed), progress.working.lock().unwrap().len());
    std::fs::write(root.join("result"), format!("{done} {stopped} {errors:?} {busy:?}")).unwrap();
}

/// Runs a pass over eight big files and returns how many it compressed and what it reported. Every
/// file has to be whole afterwards, with nothing left behind.
fn run_pass(s: &Sandbox, mode: &str) -> (usize, String) {
    let tmp = s.root.join("tmp");
    let _ = std::fs::create_dir(&tmp);
    let contents = text("pass").repeat(50);
    let files: Vec<PathBuf> = (0..8).map(|i| s.path(&format!("big{i}"))).collect();
    for f in files.iter().filter(|f| !f.exists()) {
        std::fs::write(f, &contents).unwrap();
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "mac::replace::tests::pass_child"])
        .env("COMPACTINATOR_PASS_TEST", &s.root)
        .env("COMPACTINATOR_PASS_MODE", mode)
        .env("TMPDIR", &tmp)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    // Ended by itself, after finishing up: not killed by the signal.
    assert!(status.success(), "{mode}: {status:?}");
    for f in &files {
        assert!(std::fs::read_to_string(f).unwrap() == contents, "{mode}: {f:?}");
    }
    let left: Vec<_> = std::fs::read_dir(tmp.join("copies")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "{mode}: {left:?}");
    let result = std::fs::read_to_string(s.root.join("result")).unwrap();
    println!("PASS {mode}: {result}");
    (files.iter().filter(|f| compressed(f)).count(), result)
}

#[test]
fn stopping_a_pass() {
    if unsafe { libc::geteuid() } == 0 {
        // As admin, a pass uses the app's own folders.
        eprintln!("SKIPPED: admin");
        return;
    }
    // Stop: the files in work are finished, no new ones start, and the next pass does the rest.
    let s = Sandbox::new("pass-stop");
    let (n, result) = run_pass(&s, "stop");
    assert!((1..=2).contains(&n) && result == format!("{n} true [] (0, 0)"), "{n}: {result}");
    let (all, result) = run_pass(&s, "finish");
    assert!(all == 8 && result == format!("{} false [] (0, 0)", 8 - n), "{all}: {result}");

    // Stop, taken back while files are still in work: the pass carries on to the end.
    let s = Sandbox::new("pass-take-back");
    let (all, result) = run_pass(&s, "take-back");
    assert!(all == 8 && result == "8 false [] (0, 0)", "{all}: {result}");

    // Told to end: stops halfway through the files in work, which stay as they were.
    let s = Sandbox::new("pass-terminate");
    let (n, result) = run_pass(&s, "terminate");
    assert!(n < 8 && result == format!("{n} true [] (0, 0)"), "{n}: {result}");
}
