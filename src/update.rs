//! Updates from GitHub releases. Uses the system's own `curl` (Windows ships one since 2018, macOS
//! always has), so the app carries no network library. A download is only installed when it carries
//! a valid signature from the release key, which is kept off GitHub: someone who gets into the
//! GitHub account still can't push an update, which matters for a program that runs as admin.

use std::path::Path;
use std::process::Command;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};

/// The public half of the release key (Ed25519). The private half is in
/// `~/.config/compactinator/release-key.pem` on the release machine, backed up to the backup share.
const RELEASE_KEY: [u8; 32] = hex32("9803728c753f7fd31150631f510375b8c81bb483eb49dd3da2102165b9099a97");

const fn hex32(s: &str) -> [u8; 32] {
    let b = s.as_bytes();
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (nibble(b[2 * i]) << 4) | nibble(b[2 * i + 1]);
        i += 1;
    }
    out
}

const fn nibble(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => panic!("bad hex"),
    }
}

const LATEST: &str = "https://api.github.com/repos/Omnicrash/Compactinator/releases/latest";

/// What this platform downloads from a release.
#[cfg(windows)]
pub const ASSET: &str = "Compactinator.exe";
#[cfg(target_os = "macos")]
pub const ASSET: &str = "Compactinator-mac.zip";

pub struct Release {
    pub version: String,
    asset_url: String,
    sig_url: String,
}

fn curl() -> Command {
    #[cfg(windows)]
    let mut c = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("curl.exe");
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(windows))]
    let mut c = Command::new("/usr/bin/curl");
    c.args(["-fsSL", "--max-time", "120", "-H", "User-Agent: Compactinator"]);
    c
}

/// The latest release, if it's newer than this build and has a download for this platform.
pub fn check() -> Result<Option<Release>, String> {
    let out = curl().arg(LATEST).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let tag = json["tag_name"].as_str().unwrap_or_default().trim_start_matches('v').to_string();
    if !newer(&tag, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let assets = json["assets"].as_array().cloned().unwrap_or_default();
    let url = |name: &str| {
        assets.iter().find(|a| a["name"] == name).and_then(|a| a["browser_download_url"].as_str()).map(String::from)
    };
    match (url(ASSET), url(&format!("{ASSET}.sig"))) {
        (Some(asset_url), Some(sig_url)) => Ok(Some(Release { version: tag, asset_url, sig_url })),
        _ => Ok(None),
    }
}

/// `0.10.0` is newer than `0.9.2`: compared number by number.
fn newer(candidate: &str, current: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parts(candidate) > parts(current)
}

/// Downloads the release to `into` and checks its signature; removes it again when that fails.
pub fn download(release: &Release, into: &Path) -> Result<(), String> {
    let out = curl().arg("-o").arg(into).arg(&release.asset_url).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("Download failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let sig = curl().arg(&release.sig_url).output().map_err(|e| e.to_string())?;
    let bytes = std::fs::read(into).map_err(|e| e.to_string())?;
    if !signed(&bytes, &sig.stdout) {
        let _ = std::fs::remove_file(into);
        return Err("The download isn't signed by Compactinator's release key.".into());
    }
    Ok(())
}

fn signed(bytes: &[u8], sig: &[u8]) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(&RELEASE_KEY) else { return false };
    let Ok(sig) = <[u8; 64]>::try_from(sig) else { return false };
    key.verify(bytes, &Signature::from_bytes(&sig)).is_ok()
}

/// Downloads the release, swaps it in for this program and starts it. Only returns on failure.
pub fn install(release: &Release) -> Result<(), String> {
    crate::platform::install_update(release)
}

/// Removes what an earlier update left behind (the replaced program).
pub fn clean_up() {
    crate::platform::clean_up_update();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Signed with the release key by `openssl pkeyutl -sign -rawin`, as `release.sh` does.
    const SIG: &str = "0611129503d233ee8f42a9b18e6001f0a0edf84eae5b1d657daa4ec4fea0deae85e4db85cbfb84934a5eb470eb9de245c34a9b396335bf8d0a0402a7c6c22807";

    fn sig() -> Vec<u8> {
        (0..64).map(|i| u8::from_str_radix(&SIG[2 * i..2 * i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn accepts_a_release_signature() {
        assert!(signed(b"compactinator signature test", &sig()));
    }

    #[test]
    fn refuses_a_changed_file_or_a_bad_signature() {
        assert!(!signed(b"compactinator signature test!", &sig()));
        assert!(!signed(b"compactinator signature test", &[0u8; 64]));
        assert!(!signed(b"compactinator signature test", b"not a signature"));
    }

    #[test]
    fn compares_versions_by_number() {
        assert!(newer("0.10.0", "0.9.2"));
        assert!(newer("0.2.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.1.0"));
    }
}
