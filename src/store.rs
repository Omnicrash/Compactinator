//! Settings, the last weekly pass and the list of files that don't shrink, in ProgramData.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub use crate::platform::{local_time, shared_dir, state_dir};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Frequency {
    Daily,
    #[default]
    Weekly,
    Monthly,
}

impl Frequency {
    /// The least time between two finished scheduled passes.
    pub fn interval_secs(self) -> u64 {
        match self {
            Frequency::Daily => 86_400,
            Frequency::Weekly => 7 * 86_400,
            Frequency::Monthly => 30 * 86_400,
        }
    }

}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    /// How often the scheduled pass runs.
    #[serde(default)]
    pub frequency: Frequency,
    /// Rows the scheduled pass covers, as `scope::Row::id` values (`D:\\`, `C:\\AppData`).
    pub weekly: Vec<String>,
    /// Rows ticked in the window, kept for next time.
    #[serde(default)]
    pub picks: Vec<String>,
    /// Check GitHub for a newer version when the window opens. Unset: yes.
    #[serde(default)]
    pub check_updates: Option<bool>,
    /// File types passes skip by choice, without reading them (lowercase, no dot). Unset: videos.
    #[serde(default)]
    pub skipped_types: Option<Vec<String>>,
}

impl Config {
    /// The file types to skip: the person's list, or videos when they never changed it.
    pub fn skipped_types(&self) -> Vec<String> {
        self.skipped_types.clone().unwrap_or_else(|| crate::pass::VIDEO_EXTENSIONS.iter().map(|e| e.to_string()).collect())
    }
}

/// Reads a typed list of file types: separated by spaces or commas, a leading dot or `*.` allowed.
pub fn parse_types(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let t = t.trim().trim_start_matches('*').trim_start_matches('.').to_lowercase();
        if !t.is_empty() && t.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct LastRun {
    /// Local time the pass ended, `YYYY-MM-DD HH:MM`.
    pub ended: String,
    /// The same moment in seconds since 1970, to tell when the next scheduled pass is due.
    #[serde(default)]
    pub ended_at: u64,
    pub checked: u64,
    pub compressed: u64,
    pub saved: u64,
    pub errors: u64,
    pub finished: bool,
}

fn load_json<T: for<'a> Deserialize<'a> + Default>(dir: &Path, name: &str) -> T {
    std::fs::read(dir.join(name)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Writes through a temporary file and a rename, so a reader never sees half a file.
fn save_json<T: Serialize>(dir: &Path, name: &str, v: &T) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(&tmp, serde_json::to_vec_pretty(v)?)?;
    std::fs::rename(tmp, dir.join(name))
}

impl Config {
    pub fn load() -> Self {
        load_json(&shared_dir(), "config.json")
    }

    pub fn save(&self) -> std::io::Result<()> {
        save_json(&shared_dir(), "config.json", self)
    }
}

impl LastRun {
    pub fn load() -> Option<Self> {
        let r: LastRun = load_json(&state_dir(), "last-run.json");
        (!r.ended.is_empty()).then_some(r)
    }

    pub fn save(&self) -> std::io::Result<()> {
        save_json(&state_dir(), "last-run.json", self)
    }
}

/// Per pass root, from the last pass that went through it completely: the space its compressed
/// files take on disk, and how much compressing them saved.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct RootStats {
    pub on_disk: u64,
    pub saved: u64,
}

/// What passes recorded, overlaid with the window's background checks of whole drives, which are
/// newer and cover everything on a drive.
pub fn load_stats() -> HashMap<String, RootStats> {
    let mut stats: HashMap<String, RootStats> = load_json(&state_dir(), "stats.json");
    if shared_dir() != state_dir() {
        let checked: HashMap<String, RootStats> = load_json(&shared_dir(), "drive-checks.json");
        stats.extend(checked);
    }
    stats
}

/// Written by passes.
pub fn save_stats(stats: &HashMap<String, RootStats>) -> std::io::Result<()> {
    save_json(&state_dir(), "stats.json", stats)
}

/// Written by the window's background check of a whole drive.
pub fn save_drive_check(key: String, s: RootStats) -> std::io::Result<()> {
    if shared_dir() == state_dir() {
        let mut stats = load_stats();
        stats.insert(key, s);
        return save_stats(&stats);
    }
    let mut checked: HashMap<String, RootStats> = load_json(&shared_dir(), "drive-checks.json");
    checked.insert(key, s);
    save_json(&shared_dir(), "drive-checks.json", &checked)
}

/// Files that compressing didn't shrink, per pass root, keyed by a hash of the path.
/// A file is tried again once its size or last write time changes.
#[derive(Default)]
pub struct SkipList {
    roots: HashMap<String, HashMap<u64, (u64, u64)>>,
    /// Entries seen during the current pass, per root, to drop files that are gone.
    seen: HashMap<String, HashMap<u64, (u64, u64)>>,
}

const SKIP_FILE: &str = "skip.bin";
const SKIP_MAGIC: &[u8; 8] = b"CMPSKIP1";

pub fn path_key(path: &Path) -> u64 {
    // FNV-1a over the lowercased path: stable across builds, unlike std's hasher.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in path.to_string_lossy().to_lowercase().bytes() {
        h ^= c as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

impl SkipList {
    pub fn load() -> Self {
        let mut s = SkipList::default();
        let Ok(mut f) = std::fs::File::open(state_dir().join(SKIP_FILE)) else { return s };
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() || !buf.starts_with(SKIP_MAGIC) {
            return s;
        }
        let mut r = Reader(&buf[8..]);
        let mut parse = || -> Option<()> {
            let roots = r.u32()?;
            for _ in 0..roots {
                let len = r.u16()? as usize;
                let root = String::from_utf8(r.take(len)?.to_vec()).ok()?;
                let n = r.u64()?;
                let mut m = HashMap::with_capacity(n.min(1 << 24) as usize);
                for _ in 0..n {
                    let (k, size, time) = (r.u64()?, r.u64()?, r.u64()?);
                    m.insert(k, (size, time));
                }
                s.roots.insert(root, m);
            }
            Some(())
        };
        if parse().is_none() {
            return SkipList::default();
        }
        s
    }

    pub fn contains(&mut self, root: &str, key: u64, size: u64, time: u64) -> bool {
        let hit = self.roots.get(root).and_then(|m| m.get(&key)) == Some(&(size, time));
        if hit {
            self.seen.entry(root.to_string()).or_default().insert(key, (size, time));
        }
        hit
    }

    pub fn insert(&mut self, root: &str, key: u64, size: u64, time: u64) {
        self.roots.entry(root.to_string()).or_default().insert(key, (size, time));
        self.seen.entry(root.to_string()).or_default().insert(key, (size, time));
    }

    /// After a root was gone through completely, keep only the files seen in it.
    pub fn finish_root(&mut self, root: &str) {
        let seen = self.seen.remove(root).unwrap_or_default();
        self.roots.insert(root.to_string(), seen);
    }

    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(state_dir())?;
        let tmp = state_dir().join(format!("{SKIP_FILE}.tmp"));
        let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        w.write_all(SKIP_MAGIC)?;
        w.write_all(&(self.roots.len() as u32).to_le_bytes())?;
        for (root, m) in &self.roots {
            w.write_all(&(root.len() as u16).to_le_bytes())?;
            w.write_all(root.as_bytes())?;
            w.write_all(&(m.len() as u64).to_le_bytes())?;
            for (k, (size, time)) in m {
                w.write_all(&k.to_le_bytes())?;
                w.write_all(&size.to_le_bytes())?;
                w.write_all(&time.to_le_bytes())?;
            }
        }
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        std::fs::rename(tmp, state_dir().join(SKIP_FILE))
    }
}


struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}
