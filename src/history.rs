//! Memory between runs. Every scan saves a snapshot of folder sizes; later
//! scans compare against it, and `--hot` uses all snapshots to find the
//! places that are usually big or keep growing, and re-measures just those.
//!
//! Stored as plain TSV in $HOG_HOME or ~/.local/share/hog/snapshots:
//!   #hog1<TAB>unix-seconds<TAB>root
//!   size<TAB>absolute-path

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Folders smaller than this are not recorded.
pub const RECORD_MIN: u64 = 10 << 20;
const KEEP_PER_ROOT: usize = 60;

pub struct Snap {
    pub ts: u64,
    pub root: String,
    pub sizes: HashMap<String, u64>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn dir() -> PathBuf {
    let base = std::env::var_os("HOG_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/hog")
    });
    base.join("snapshots")
}

fn root_key(root: &str) -> String {
    // FNV-1a: stable across runs and Rust versions, unlike DefaultHasher.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in root.bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); }
    format!("{h:016x}")
}

pub fn save(root: &str, ts: u64, entries: &[(String, u64)]) -> std::io::Result<PathBuf> {
    let d = dir().join(root_key(root));
    fs::create_dir_all(&d)?;
    // File name is just for ordering; bump it if two scans land in one second.
    let mut n = ts;
    while d.join(format!("{n}.tsv")).exists() { n += 1; }
    let p = d.join(format!("{n}.tsv"));
    let mut w = std::io::BufWriter::new(fs::File::create(&p)?);
    writeln!(w, "#hog1\t{ts}\t{root}")?;
    for (path, size) in entries {
        if !path.contains('\n') { writeln!(w, "{size}\t{path}")?; }
    }
    w.flush()?;
    // Prune the oldest snapshots of this root.
    let mut files = list(&d);
    if files.len() > KEEP_PER_ROOT {
        files.sort();
        for f in &files[..files.len() - KEEP_PER_ROOT] { let _ = fs::remove_file(f); }
    }
    Ok(p)
}

fn list(d: &PathBuf) -> Vec<PathBuf> {
    fs::read_dir(d).map(|r| r.flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "tsv")).collect()).unwrap_or_default()
}

fn read(p: &PathBuf) -> Option<Snap> {
    let mut lines = BufReader::new(fs::File::open(p).ok()?).lines();
    let head = lines.next()?.ok()?;
    let mut h = head.splitn(3, '\t');
    if h.next()? != "#hog1" { return None; }
    let ts = h.next()?.parse().ok()?;
    let root = h.next()?.to_string();
    let mut sizes = HashMap::new();
    for l in lines.map_while(Result::ok) {
        if let Some((s, path)) = l.split_once('\t') {
            if let Ok(s) = s.parse() { sizes.insert(path.to_string(), s); }
        }
    }
    Some(Snap { ts, root, sizes })
}

/// The most recent earlier snapshot of exactly this root.
pub fn latest(root: &str) -> Option<Snap> {
    let mut files = list(&dir().join(root_key(root)));
    files.sort_by_key(|p| p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u64>().ok()));
    files.iter().rev().find_map(read)
}

pub fn all() -> Vec<Snap> {
    let mut out: Vec<Snap> = fs::read_dir(dir()).map(|r| r.flatten()
        .flat_map(|e| list(&e.path())).filter_map(|p| read(&p)).collect()).unwrap_or_default();
    out.sort_by_key(|s| s.ts);
    out
}

/// What hog has learned about one folder across every snapshot.
pub struct Spot {
    pub path: String,
    pub first_ts: u64,
    pub first: u64,
    pub last_ts: u64,
    pub last: u64,
    pub peak: u64,
    pub seen: usize,
}

impl Spot {
    pub fn growth(&self) -> i64 { self.last as i64 - self.first as i64 }
    /// Bytes per week over the observed span (0 if seen only once).
    pub fn rate(&self) -> f64 {
        let span = self.last_ts.saturating_sub(self.first_ts) as f64;
        if span < 3600.0 { 0.0 } else { self.growth() as f64 / span * 604800.0 }
    }
}

/// Learned hotspots: folders that are large or growing, deepest first, so a
/// parent is dropped when one of its subfolders explains most of it.
pub fn hotspots(limit: usize, min: u64) -> Vec<Spot> {
    let mut spots: HashMap<String, Spot> = HashMap::new();
    let snaps = all();
    // A scanned root ("~") is never itself a useful hotspot.
    let roots: std::collections::HashSet<&str> = snaps.iter().map(|s| s.root.as_str()).collect();
    for snap in &snaps {
        for (path, &size) in &snap.sizes {
            let s = spots.entry(path.clone()).or_insert(Spot {
                path: path.clone(), first_ts: snap.ts, first: size,
                last_ts: snap.ts, last: size, peak: size, seen: 0,
            });
            if snap.ts >= s.last_ts { s.last_ts = snap.ts; s.last = size; }
            s.peak = s.peak.max(size);
            s.seen += 1;
        }
    }
    let score = |s: &Spot| s.last as f64 + 4.0 * s.growth().max(0) as f64;
    let mut cand: Vec<Spot> = spots.into_values()
        .filter(|s| !roots.contains(s.path.as_str()))
        .filter(|s| s.last >= min || s.growth() >= (min / 2) as i64).collect();
    // Drop a folder when a subfolder holds >= 70% of it (the subfolder is the real spot).
    let sizes: Vec<(String, u64)> = cand.iter().map(|s| (s.path.clone(), s.last)).collect();
    cand.retain(|s| {
        let pre = format!("{}/", s.path.trim_end_matches('/'));
        !sizes.iter().any(|(p, sz)| p.starts_with(&pre) && *sz as f64 >= 0.7 * s.last as f64)
    });
    cand.sort_by(|a, b| score(b).total_cmp(&score(a)));
    cand.truncate(limit);
    cand
}
