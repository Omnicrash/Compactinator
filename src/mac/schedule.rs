//! Auto-compress on a Mac: a launchd job that checks every 15 minutes. The pass itself decides
//! whether to run (the Mac idle long enough, the last finished pass old enough) and stops as soon as
//! the Mac is used again: launchd has no idle trigger of its own.

use std::path::{Path, PathBuf};

const LABEL: &str = "net.omnicrash.compactinator";

fn plist_path() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchDaemons/{LABEL}.plist"))
}

pub fn install_dir() -> PathBuf {
    PathBuf::from("/Library/Application Support/Compactinator")
}

pub fn installed_exe() -> PathBuf {
    install_dir().join("compactinator")
}

pub fn is_installed() -> bool {
    plist_path().exists()
}

/// Keeping the job's copy current needs admin rights; it's refreshed whenever the job is set up.
pub fn copy_exe() -> std::io::Result<()> {
    Ok(())
}

/// From the window: sets up the job as admin (the password prompt).
pub fn install() -> Result<(), String> {
    super::helper::run_as_admin(&format!("{} --schedule-on", super::helper::quoted_exe()))
}

pub fn remove() -> Result<(), String> {
    super::helper::run_as_admin(&format!("{} --schedule-off", super::helper::quoted_exe()))
}

/// `--schedule-on`, as admin: copies the app's program next to the job and loads the job.
pub fn install_as_admin() -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(install_dir()).map_err(|e| e.to_string())?;
    let target = installed_exe();
    let tmp = install_dir().join("compactinator.new");
    std::fs::copy(&me, &tmp).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
    let _ = std::process::Command::new("/bin/launchctl").args(["bootout", &format!("system/{LABEL}")]).output();
    std::fs::write(plist_path(), plist(&target)).map_err(|e| e.to_string())?;
    let out = std::process::Command::new("/bin/launchctl")
        .args(["bootstrap", "system", &plist_path().to_string_lossy()])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

/// `--schedule-off`, as admin.
pub fn remove_as_admin() -> Result<(), String> {
    let _ = std::process::Command::new("/bin/launchctl").args(["bootout", &format!("system/{LABEL}")]).output();
    let _ = std::fs::remove_file(plist_path());
    // Only the program: the state folder next to it keeps what passes learned.
    let _ = std::fs::remove_file(installed_exe());
    Ok(())
}

/// Every 15 minutes, as the system, with launchd's background treatment: lowest CPU priority and
/// throttled disk access.
fn plist(exe: &Path) -> String {
    let exe = exe.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--weekly</string>
    </array>
    <key>StartInterval</key>
    <integer>900</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
    <key>Nice</key>
    <integer>20</integer>
</dict>
</plist>
"#
    )
}

/// How often the scheduled job looks for an update.
const UPDATE_CHECK_EVERY: u64 = 86_400;

/// Run by the scheduled job, as admin: keeps its own copy of the program current, so scheduled
/// passes don't go on running an old version after the app was updated. At most once a day, only
/// when update checks are on, and only a download signed with the release key. When it updates,
/// it starts the new program in its place and doesn't return.
pub fn update_self(args: &[String]) {
    if !crate::store::Config::load().check_updates.unwrap_or(true) {
        return;
    }
    let stamp = super::state_dir().join("update-check");
    let last = std::fs::read_to_string(&stamp).ok().and_then(|t| t.trim().parse::<u64>().ok()).unwrap_or(0);
    let now = crate::store::now_secs();
    if now.saturating_sub(last) < UPDATE_CHECK_EVERY || super::ensure_state_dir().is_err() {
        return;
    }
    let _ = std::fs::write(&stamp, now.to_string());
    let Ok(Some(release)) = crate::update::check() else { return };
    let zip = super::state_dir().join("update.zip");
    let unpacked = super::state_dir().join("update");
    if crate::update::download(&release, &zip).is_err() {
        return;
    }
    let _ = std::fs::remove_dir_all(&unpacked);
    let ok = std::process::Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(&zip).arg(&unpacked).status();
    let _ = std::fs::remove_file(&zip);
    let new_exe = unpacked.join("Compactinator.app/Contents/MacOS/compactinator");
    if !ok.is_ok_and(|s| s.success()) || !new_exe.is_file() {
        let _ = std::fs::remove_dir_all(&unpacked);
        return;
    }
    let tmp = install_dir().join("compactinator.new");
    let replaced = std::fs::copy(&new_exe, &tmp).is_ok() && std::fs::rename(&tmp, installed_exe()).is_ok();
    let _ = std::fs::remove_dir_all(&unpacked);
    if replaced {
        use std::os::unix::process::CommandExt;
        // Only returns when starting the new program failed; then this one carries on.
        let _ = std::process::Command::new(installed_exe()).args(args).exec();
    }
}
