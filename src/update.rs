//! Updates from GitHub releases. Uses the system's own `curl` (Windows ships one since 2018, macOS
//! always has), so the app carries no network library. A download is only installed when it carries
//! a valid signature from the release key, which is kept off GitHub: someone who gets into the
//! GitHub account still can't push an update, which matters for a program that runs as admin.

use std::path::Path;
use std::process::Command;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};

/// The public half of the release key (Ed25519). The private half is in
/// `~/.config/compactinator/release-key.pem` on the release machine, backed up to the backup share.
#[cfg(not(feature = "update-test"))]
const RELEASE_KEY: [u8; 32] = hex32("9803728c753f7fd31150631f510375b8c81bb483eb49dd3da2102165b9099a97");
/// Only in builds for `update-test.py`: a throwaway key, and a server on this computer.
#[cfg(feature = "update-test")]
const RELEASE_KEY: [u8; 32] = hex32(env!("COMPACTINATOR_TEST_KEY"));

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

#[cfg(not(feature = "update-test"))]
const LATEST: &str = "https://api.github.com/repos/Omnicrash/Compactinator/releases/latest";
#[cfg(feature = "update-test")]
const LATEST: &str = env!("COMPACTINATOR_TEST_URL");

#[cfg(not(feature = "update-test"))]
const VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(feature = "update-test")]
const VERSION: &str = env!("COMPACTINATOR_TEST_VERSION");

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
        // WARN: by its full path. By name alone, a `curl.exe` next to this program (say, in
        // Downloads) could be started instead, as admin.
        let mut c = Command::new(crate::platform::system_folder().join("curl.exe"));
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
    if !is_version(&tag) || !newer(&tag, VERSION) {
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

/// Only numbers and dots: the version is part of what's signed.
fn is_version(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.')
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
        let _ = std::fs::remove_file(into);
        return Err(format!("Download failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let sig = curl().arg(&release.sig_url).output().map_err(|e| e.to_string())?;
    let bytes = std::fs::read(into).map_err(|e| e.to_string())?;
    if !signed(&message(ASSET, &release.version, &bytes), &sig.stdout) {
        let _ = std::fs::remove_file(into);
        return Err("The download isn't signed by Compactinator's release key.".into());
    }
    Ok(())
}

/// What a release signature covers, as `sign.sh` builds it. With the version and name in it, an old
/// release can't be passed off as a newer one, nor one platform's download as the other's.
fn message(asset: &str, version: &str, bytes: &[u8]) -> Vec<u8> {
    [format!("Compactinator update\n{asset}\n{version}\n").as_bytes(), bytes].concat()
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

/// The whole program in a test build: what it would do with an update, without the window, the
/// schedule or a pass. Writes what happened next to itself.
#[cfg(feature = "update-test")]
pub fn test_main(args: &[String]) {
    use std::io::Write;
    let log = |line: String| {
        let exe = std::env::current_exe().unwrap();
        let bundle = exe.ancestors().find(|a| a.extension().is_some_and(|e| e == "app"));
        let dir = bundle.unwrap_or(&exe).parent().unwrap();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("update-log.txt")).unwrap();
        writeln!(f, "{line}").unwrap();
    };
    clean_up();
    log(format!("started {VERSION}"));
    #[cfg(target_os = "macos")]
    if args.first().is_some_and(|a| a == "--scheduled") {
        crate::mac::schedule::update_self(args);
        log(format!("carried on as {VERSION}"));
        return;
    }
    let _ = args;
    match check() {
        Ok(Some(release)) => {
            log(format!("found {}", release.version));
            if let Err(e) = install(&release) {
                log(format!("refused: {e}"));
            }
        }
        Ok(None) => log("nothing newer".into()),
        Err(e) => log(format!("check failed: {e}")),
    }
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
    fn a_signature_is_for_one_version_and_file() {
        use ed25519_dalek::{Signer, SigningKey};
        let key = SigningKey::from_bytes(&[7; 32]);
        let signed_for = message("Compactinator.exe", "0.2.0", b"program");
        let sig = key.sign(&signed_for);
        let ok = |asset, version, bytes: &[u8]| key.verifying_key().verify(&message(asset, version, bytes), &sig).is_ok();
        assert_eq!(signed_for, b"Compactinator update\nCompactinator.exe\n0.2.0\nprogram");
        assert!(ok("Compactinator.exe", "0.2.0", b"program"));
        assert!(!ok("Compactinator.exe", "0.3.0", b"program"));
        assert!(!ok("Compactinator-mac.zip", "0.2.0", b"program"));
        assert!(!ok("Compactinator.exe", "0.2.0", b"programs"));
    }

    #[test]
    fn a_version_is_numbers_and_dots() {
        assert!(is_version("0.2.0"));
        for v in ["", "0.2.0-beta", "0.2.0\n", "latest"] {
            assert!(!is_version(v), "{v:?}");
        }
    }

    #[test]
    fn compares_versions_by_number() {
        assert!(newer("0.10.0", "0.9.2"));
        assert!(newer("0.2.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.1.0"));
    }
}
