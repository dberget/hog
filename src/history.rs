//! Memory between runs. Every scan saves a snapshot of folder sizes; later
//! scans compare against it, and `--hot` uses all snapshots + cleanup history
//! to find the places that are usually big, keep growing, or keep regrowing
//! after cleanup, and re-measures just those.
//!
//! Stored as plain TSV in $HOG_HOME or ~/.local/share/hog/:
//!   snapshots/<root-hash>/<ts>.tsv:
//!     #hog1<TAB>unix-seconds<TAB>root
//!     size<TAB>absolute-path
//!     #dir<TAB>inode<TAB>mtime-ns<TAB>file-count<TAB>newest-seconds<TAB>absolute-path
//!   events.tsv:
//!     ts<TAB>kind<TAB>bytes<TAB>rule_id<TAB>path

use crate::rules::{self, Action, Rule};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Folders smaller than this are not recorded.
pub const RECORD_MIN: u64 = 10 << 20;
const KEEP_PER_ROOT: usize = 60;

/// Optional scan metadata. Older readers skip these non-numeric TSV rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedDir {
    pub ino: u64,
    pub mtime_ns: u64,
    pub count: u64,
    pub newest: u64,
}

pub struct Snap {
    pub ts: u64,
    pub root: String,
    pub sizes: HashMap<String, u64>,
    pub cache: HashMap<String, CachedDir>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn hog_home() -> PathBuf {
    std::env::var_os("HOG_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/hog")
    })
}

fn dir() -> PathBuf {
    hog_home().join("snapshots")
}

fn events_path() -> PathBuf {
    hog_home().join("events.tsv")
}

fn root_key(root: &str) -> String {
    // FNV-1a: stable across runs and Rust versions, unlike DefaultHasher.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in root.bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); }
    format!("{h:016x}")
}

pub fn save(root: &str, ts: u64, entries: &[(String, u64)]) -> std::io::Result<PathBuf> {
    save_scan(root, ts, entries, &HashMap::new())
}

pub fn save_scan(root: &str, ts: u64, entries: &[(String, u64)], cache: &HashMap<String, CachedDir>) -> std::io::Result<PathBuf> {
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
    for (path, c) in cache {
        if !path.contains('\n') {
            writeln!(w, "#dir\t{}\t{}\t{}\t{}\t{path}", c.ino, c.mtime_ns, c.count, c.newest)?;
        }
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

pub fn record_clean(path: &str, reclaimed: u64, rule_id: &str) -> std::io::Result<()> {
    let p = events_path();
    if let Some(parent) = p.parent() { fs::create_dir_all(parent)?; }
    let mut f = OpenOptions::new().create(true).append(true).open(p)?;
    let ts = now();
    let clean_path = path.replace(['\t', '\n'], " ");
    let clean_id = rule_id.replace(['\t', '\n'], " ");
    writeln!(f, "{ts}\tclean\t{reclaimed}\t{clean_id}\t{clean_path}")
}

#[derive(Default, Clone)]
pub struct CleanStats {
    pub count: usize,
    pub reclaimed_total: u64,
    pub last_ts: u64,
}

pub fn load_clean_stats() -> HashMap<String, CleanStats> {
    let mut out: HashMap<String, CleanStats> = HashMap::new();
    let Ok(f) = fs::File::open(events_path()) else { return out; };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let mut parts = line.splitn(5, '\t');
        let (Some(ts), Some(kind), Some(bytes), Some(_rule), Some(path)) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) else { continue; };
        if kind != "clean" { continue; }
        let (Ok(ts), Ok(bytes)) = (ts.parse::<u64>(), bytes.parse::<u64>()) else { continue; };
        let st = out.entry(path.to_string()).or_default();
        st.count += 1;
        st.reclaimed_total = st.reclaimed_total.saturating_add(bytes);
        st.last_ts = st.last_ts.max(ts);
    }
    out
}

fn list(d: &Path) -> Vec<PathBuf> {
    fs::read_dir(d).map(|r| r.flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "tsv")).collect()).unwrap_or_default()
}

fn snapshot_rows(text: &str) -> Option<(u64, &str, std::str::Lines<'_>)> {
    let mut lines = text.lines();
    let mut h = lines.next()?.splitn(3, '\t');
    if h.next()? != "#hog1" { return None; }
    Some((h.next()?.parse().ok()?, h.next()?, lines))
}

fn size_row(line: &str) -> Option<(&str, u64)> {
    let (size, path) = line.split_once('\t')?;
    Some((path, size.parse().ok()?))
}

fn read(p: &Path, load_cache: bool) -> Option<Snap> {
    let text = fs::read_to_string(p).ok()?;
    let (ts, root, lines) = snapshot_rows(&text)?;
    let mut sizes = HashMap::new();
    let mut cache = HashMap::new();
    for l in lines {
        if load_cache && let Some(rest) = l.strip_prefix("#dir\t") {
            let mut fields = rest.splitn(5, '\t');
            let info = CachedDir {
                ino: fields.next()?.parse().ok()?,
                mtime_ns: fields.next()?.parse().ok()?,
                count: fields.next()?.parse().ok()?,
                newest: fields.next()?.parse().ok()?,
            };
            cache.insert(fields.next()?.to_string(), info);
            continue;
        }
        if let Some((path, size)) = size_row(l) {
            sizes.insert(path.to_owned(), size);
        }
    }
    Some(Snap { ts, root: root.to_owned(), sizes, cache })
}

/// The most recent earlier snapshot of exactly this root.
pub fn latest(root: &str, load_cache: bool) -> Option<Snap> {
    let mut files = list(&dir().join(root_key(root)));
    files.sort_by_key(|p| p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u64>().ok()));
    files.iter().rev().filter_map(|p| read(p, load_cache)).find(|s| s.root == root)
}

/// Strict ancestors of an absolute snapshot path, including the filesystem root.
pub fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/')
        .filter(move |_| path != "/")
        .map(move |(i, _)| &path[..i.max(1)])
}

/// Days since a file or directory was last modified.
pub fn age_days(path: &str) -> Option<u64> {
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    let ts = mtime.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(now().saturating_sub(ts) / 86400)
}

/// What hog has learned about one folder across every snapshot + cleanup history.
pub struct Spot {
    pub path: String,
    pub first_ts: u64,
    pub first: u64,
    pub last_ts: u64,
    pub last: u64,
    pub peak: u64,
    pub seen: usize,
    pub clean_count: usize,
    pub reclaimed_total: u64,
}

impl Spot {
    pub fn growth(&self) -> i64 { self.last as i64 - self.first as i64 }
    /// Bytes per week over the observed span (0 if seen only once).
    pub fn rate(&self) -> f64 {
        let span = self.last_ts.saturating_sub(self.first_ts) as f64;
        if span < 3600.0 { 0.0 } else { self.growth() as f64 / span * 604800.0 }
    }
}

/// Learned hotspots: folders that are large, growing, or chronically regrowing
/// after cleanup, deepest first, filtered by ignore rules and augmented with
/// concrete rule targets.
pub fn hotspots(limit: usize, min: u64, active_rules: &[Rule]) -> Vec<Spot> {
    let mut spots: HashMap<String, Spot> = HashMap::new();
    let clean_stats = load_clean_stats();
    // Hold one snapshot at a time. Directory iteration isn't chronological,
    // so compare timestamps explicitly. Numeric filename breaks same-second ties.
    let mut files: Vec<_> = fs::read_dir(dir()).map(|entries| {
        entries.flatten().flat_map(|e| list(&e.path())).collect()
    }).unwrap_or_default();
    files.sort_by_key(|p| p.file_stem().and_then(|s| s.to_str()?.parse::<u64>().ok()));
    let mut roots = HashSet::new();
    for file in files {
        let Ok(text) = fs::read_to_string(file) else { continue; };
        let Some((ts, root, rows)) = snapshot_rows(&text) else { continue; };
        roots.insert(root.to_owned());
        // Borrow each path from this snapshot. Duplicate rows count once,
        // with the last size winning, as in the normal snapshot reader.
        let sizes: HashMap<_, _> = rows.filter_map(size_row).collect();
        for (path, size) in sizes {
            let Some(s) = spots.get_mut(path) else {
                spots.insert(path.to_owned(), Spot {
                    path: path.to_owned(), first_ts: ts, first: size,
                    last_ts: ts, last: size, peak: size, seen: 1,
                    clean_count: 0, reclaimed_total: 0,
                });
                continue;
            };
            if ts < s.first_ts { s.first_ts = ts; s.first = size; }
            if ts >= s.last_ts { s.last_ts = ts; s.last = size; }
            s.peak = s.peak.max(size);
            s.seen += 1;
        }
    }
    // Attach cleanup/regrowth stats so chronic hogs rank higher.
    for (path, st) in &clean_stats {
        if let Some(s) = spots.get_mut(path) {
            s.clean_count = st.count;
            s.reclaimed_total = st.reclaimed_total;
        }
    }
    // Also seed concrete rule targets (clean/run/ask) that exist on disk.
    let mut rule_targets: HashSet<String> = HashSet::new();
    for r in active_rules {
        if matches!(r.action, Action::Clean | Action::Run | Action::Ask | Action::Vault) {
            if let Some(p) = r.concrete_path() {
                if Path::new(&p).exists() {
                    rule_targets.insert(p.clone());
                    if !spots.contains_key(&p) {
                        let st = clean_stats.get(&p);
                        spots.insert(p.clone(), Spot {
                            path: p, first_ts: now(), first: 0, last_ts: now(), last: 0, peak: 0, seen: 0,
                            clean_count: st.map(|x| x.count).unwrap_or(0),
                            reclaimed_total: st.map(|x| x.reclaimed_total).unwrap_or(0),
                        });
                    }
                }
            }
        }
    }

    let score = |s: &Spot| {
        s.last as f64
            + 4.0 * s.growth().max(0) as f64
            + 0.5 * s.reclaimed_total as f64
            + (s.clean_count as f64) * (256.0 * 1024.0 * 1024.0)
    };
    let mut cand: Vec<Spot> = spots.into_values()
        .filter(|s| !roots.contains(s.path.as_str()))
        .filter(|s| {
            // Drop explicitly ignored spots.
            !matches!(rules::match_best(active_rules, &s.path).map(|r| r.action), Some(Action::Ignore))
        })
        .filter(|s| {
            s.last >= min
                || s.growth() >= (min / 2) as i64
                || s.clean_count > 0
                || rule_targets.contains(&s.path)
        })
        .collect();
    // Drop a folder when a subfolder holds >= 70% of it (the subfolder is the real spot).
    let sizes: HashMap<_, _> = cand.iter().map(|s| (s.path.as_str(), s.last)).collect();
    let mut redundant = HashSet::new();
    for child in &cand {
        for parent in parents(&child.path) {
            if let Some(&size) = sizes.get(parent)
                && child.last as f64 >= 0.7 * size as f64
            {
                redundant.insert(parent.to_string());
            }
        }
    }
    cand.retain(|s| rule_targets.contains(&s.path) || !redundant.contains(&s.path));
    // Never truncate concrete rule targets behind the top-N learned hotspots.
    let (mut pinned, mut learned): (Vec<Spot>, Vec<Spot>) =
        cand.into_iter().partition(|s| rule_targets.contains(&s.path));
    learned.sort_by(|a, b| score(b).total_cmp(&score(a)));
    learned.truncate(limit);
    pinned.sort_by(|a, b| score(b).total_cmp(&score(a)));
    pinned.extend(learned);
    pinned
}
