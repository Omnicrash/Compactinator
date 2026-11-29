//! The weekly pass: a scheduled task that runs an installed copy of the app.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const TASK_NAME: &str = "Compactinator";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\Program Files"));
    base.join("Compactinator")
}

pub fn installed_exe() -> PathBuf {
    install_dir().join("compactinator.exe")
}

fn schtasks(args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(super::system_folder().join("schtasks.exe")).args(args).creation_flags(CREATE_NO_WINDOW).output()
}

pub fn is_installed() -> bool {
    schtasks(&["/query", "/tn", TASK_NAME]).is_ok_and(|o| o.status.success())
}

/// Copies this exe to Program Files, so the task keeps working after the download is deleted.
pub fn copy_exe() -> std::io::Result<()> {
    let me = std::env::current_exe()?;
    let target = installed_exe();
    if same_file(&me, &target) {
        return Ok(());
    }
    std::fs::create_dir_all(install_dir())?;
    std::fs::copy(&me, &target)?;
    Ok(())
}

fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub fn install() -> Result<(), String> {
    copy_exe().map_err(|e| format!("Couldn't copy the app to {}: {e}", install_dir().display()))?;
    let xml = task_xml(&installed_exe());
    let file = std::env::temp_dir().join("compactinator-task.xml");
    // schtasks reads task XML as UTF-16 with a byte order mark.
    let bytes: Vec<u8> = std::iter::once(0xFEFFu16).chain(xml.encode_utf16()).flat_map(|c| c.to_le_bytes()).collect();
    std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
    let out = schtasks(&["/create", "/tn", TASK_NAME, "/xml", &file.to_string_lossy(), "/f"]).map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&file);
    let out = out?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

pub fn remove() -> Result<(), String> {
    let out = schtasks(&["/delete", "/tn", TASK_NAME, "/f"]).map_err(|e| e.to_string())?;
    if !out.status.success() && is_installed() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let me = std::env::current_exe().unwrap_or_default();
    if !same_file(&me, &installed_exe()) {
        let _ = std::fs::remove_file(installed_exe());
        let _ = std::fs::remove_dir(install_dir());
    }
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Fires each time the PC goes idle, and never wakes it. The app itself skips the run when the
/// last finished pass is recent enough. It stops when the PC is used again and picks up at the
/// next idle stretch. It runs as the system account at priority 7, which also gives it low disk
/// priority.
fn task_xml(exe: &std::path::Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Compresses the folders picked in Compactinator again.</Description>
  </RegistrationInfo>
  <Triggers>
    <IdleTrigger>
      <Enabled>true</Enabled>
    </IdleTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>true</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>true</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <Duration>PT10M</Duration>
      <WaitTimeout>PT23H</WaitTimeout>
      <StopOnIdleEnd>true</StopOnIdleEnd>
      <RestartOnIdle>true</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>true</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{}"</Command>
      <Arguments>--weekly</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        xml_escape(&exe.to_string_lossy()),
    )
}
