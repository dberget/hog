//! hog: self-learning, agent-friendly disk space CLI.
//!
//! Walks directory trees in parallel (getattrlistbulk on macOS), remembers
//! folder sizes and cleanup history across runs, learns recurring hotspots,
//! and enforces per-project / per-folder rules that agents can query and
//! update based on user preferences.

use clap::{Args as ClapArgs, Parser, Subcommand};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

mod checks;
mod history;
mod json;
mod mem;
mod rules;
mod scan;
mod vault;

use json::Val;
use rules::{Action, Decision, Rule};
use scan::Kind;

#[derive(Parser)]
#[command(
    version,
    about = "Self-learning disk space CLI with per-folder rules for humans and agents",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    #[command(flatten)]
    scan: ScanArgs,

    /// Output machine-readable JSON (for agents and scripts)
    #[arg(long, global = true)]
    json: bool,
}

#[derive(ClapArgs, Clone)]
struct ScanArgs {
    /// Folders to scan (default: current folder)
    paths: Vec<PathBuf>,
    /// How many folder levels to print
    #[arg(short, long, default_value_t = 2)]
    depth: usize,
    /// Most children to print under each folder
    #[arg(short = 'n', long, default_value_t = 12)]
    top: usize,
    /// Hide entries smaller than this (e.g. 500M, 2G)
    #[arg(short, long, default_value = "100M", value_parser = parse_size)]
    min: u64,
    /// How many of the largest single files to list (0 = none)
    #[arg(short, long, default_value_t = 15)]
    files: usize,
    /// Skip the summary of node_modules / target / .git / cache folders
    #[arg(short = 'K', long = "no-kinds", action = clap::ArgAction::SetFalse)]
    kinds: bool,
    /// Re-measure only the hotspots hog has learned from past scans
    #[arg(long)]
    hot: bool,
    /// Don't record this scan in hog's history
    #[arg(long)]
    no_save: bool,
    /// Cross into other mounted filesystems
    #[arg(short = 'x', long)]
    cross_mounts: bool,
    /// Use apparent size (file length) instead of space allocated on disk
    #[arg(short, long)]
    apparent: bool,
    /// Estimate using dependency folders with unchanged directory mtimes. Deep edits can be missed
    #[arg(long)]
    fast: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Quick disk space, bloat, and rules overview (ideal first call for agents)
    Status {
        /// Minimum size for built-in bloat checks (e.g. 50M, 100M)
        #[arg(short, long, default_value = "100M", value_parser = parse_size)]
        min: u64,
    },
    /// Re-measure learned hotspots and rule targets
    Hot {
        /// Most hotspots to show
        #[arg(short = 'n', long, default_value_t = 20)]
        top: usize,
        /// Minimum size to include (e.g. 256M, 1G)
        #[arg(short, long, default_value = "256M", value_parser = parse_size)]
        min: u64,
        /// Don't record this measurement in hog's history
        #[arg(long)]
        no_save: bool,
        /// Cross into other mounted filesystems
        #[arg(short = 'x', long)]
        cross_mounts: bool,
        /// Use apparent size instead of allocated size
        #[arg(short, long)]
        apparent: bool,
    },
    /// Run built-in checks for common bloat (Chrome Service Worker bug, Xcode, Electron, package caches, etc.)
    Check {
        /// Hide checks smaller than this (e.g. 50M, 500M)
        #[arg(short, long, default_value = "50M", value_parser = parse_size)]
        min: u64,
        /// Filter by category: browser, electron, xcode, packages, containers, ai, system
        #[arg(short, long)]
        category: Option<String>,
        /// Don't record measured sizes in hog's history
        #[arg(long)]
        no_save: bool,
    },
    /// Manage per-project and per-folder rules (for users and agents)
    Rule {
        #[command(subcommand)]
        action: RuleCmd,
    },
    /// Evaluate folders or hotspots against rules and show what can be cleaned vs needs user input
    Plan {
        /// Folders to scan (omit with --hot or --checks)
        paths: Vec<PathBuf>,
        /// Evaluate learned hotspots instead of doing a full scan
        #[arg(long)]
        hot: bool,
        /// Evaluate built-in bloat checks (Chrome, Xcode, Electron, caches, etc.)
        #[arg(long)]
        checks: bool,
        /// Minimum size to consider (e.g. 100M, 500M)
        #[arg(short, long, default_value = "100M", value_parser = parse_size)]
        min: u64,
        /// Maximum hotspots to check when --hot is set
        #[arg(short = 'n', long, default_value_t = 25)]
        top: usize,
        /// Cross into other mounted filesystems
        #[arg(short = 'x', long)]
        cross_mounts: bool,
    },
    /// Clean folders matched by `clean` or `run` rules (dry-run unless --apply is passed)
    Clean {
        /// Folders to scan (omit with --hot or --checks)
        paths: Vec<PathBuf>,
        /// Evaluate learned hotspots instead of doing a full scan
        #[arg(long)]
        hot: bool,
        /// Evaluate built-in bloat checks (Chrome, Xcode, Electron, caches, etc.)
        #[arg(long)]
        checks: bool,
        /// Actually delete / run commands (default is dry-run)
        #[arg(long)]
        apply: bool,
        /// Move deleted items to ~/.Trash instead of permanently removing them
        #[arg(long)]
        trash: bool,
        /// Only apply a specific rule ID
        #[arg(long)]
        id: Option<String>,
        /// Minimum size to consider
        #[arg(short, long, default_value = "100M", value_parser = parse_size)]
        min: u64,
        /// Maximum hotspots to check when --hot is set
        #[arg(short = 'n', long, default_value_t = 25)]
        top: usize,
        /// Cross into other mounted filesystems
        #[arg(short = 'x', long)]
        cross_mounts: bool,
    },
    /// Inspect top memory-consuming processes (true footprint + compressed/swap) and memory bloat hints
    Mem {
        /// Number of top processes (or grouped apps) to show
        #[arg(short = 'n', long, default_value_t = 15)]
        top: usize,
        /// Hide entries smaller than this (e.g. 100M, 500M)
        #[arg(short, long, default_value = "100M", value_parser = parse_size)]
        min: u64,
        /// Group processes by application name
        #[arg(short, long)]
        group: bool,
    },
    /// Quarantine/backup questionable files to a vault (e.g. Google Drive) with auto-expiry
    Vault {
        #[command(subcommand)]
        action: VaultCmd,
    },
}

#[derive(Subcommand)]
enum VaultCmd {
    /// Discover mounted cloud storage (Google Drive, iCloud, Dropbox, OneDrive) and external drives
    Discover,
    /// Configure vault backup directory (e.g. Google Drive folder) and default TTL in days
    Config {
        /// Backup folder path (omit to display current config)
        #[arg(long)]
        path: Option<String>,
        /// Default retention period in days before backups expire (default: 7)
        #[arg(long)]
        ttl: Option<u64>,
    },
    /// Offload a questionable file or folder into the vault
    Put {
        /// Path to offload into the vault
        path: PathBuf,
        /// Override retention TTL in days
        #[arg(long)]
        ttl: Option<u64>,
        /// Optional note explaining why this was offloaded
        #[arg(long, default_value = "")]
        note: String,
    },
    /// List vaulted backups and their remaining days before expiry
    List,
    /// Restore a vaulted item back to its original path (adds a `keep` rule unless --no-keep)
    Restore {
        /// Vault item ID (from `hog vault list`)
        id: String,
        /// Don't automatically add a `keep` rule for the restored path
        #[arg(long)]
        no_keep: bool,
    },
    /// Delete vaulted backups past their TTL (dry-run unless --apply is passed)
    Expire {
        /// Actually delete expired backups from the vault
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum RuleCmd {
    /// List configured rules
    List {
        /// Optional folder path to also include project-local .hogrules.json
        #[arg(long)]
        scope: Option<PathBuf>,
    },
    /// Add or update a rule (agents call this after the user decides how to handle a folder)
    Set {
        /// Project/folder path prefix, or "*" for global
        #[arg(long, default_value = "*")]
        scope: String,
        /// Folder/file name (e.g. target), relative subpath (e.g. web/out/raw), glob (*.tif), or "*"
        #[arg(long)]
        pattern: String,
        /// Action: keep, clean, ask, ignore, run, or vault
        #[arg(long, value_parser = Action::parse)]
        action: Action,
        /// Shell command to execute when --action run (runs with cwd = matched folder)
        #[arg(long)]
        cmd: Option<String>,
        /// Only trigger clean/run when folder is at least this size (e.g. 2G, 500M)
        #[arg(long, value_parser = parse_size)]
        max_size: Option<u64>,
        /// Only trigger clean/run when untouched for at least this many days
        #[arg(long)]
        max_age: Option<u64>,
        /// Reason or user preference (e.g. "User wants to keep raw datasets")
        #[arg(long, default_value = "")]
        note: String,
        /// Optional explicit rule ID (auto-generated from scope+pattern if omitted)
        #[arg(long)]
        id: Option<String>,
        /// Who created this rule: agent, user, learned
        #[arg(long, default_value = "agent")]
        source: String,
        /// Save into <scope>/.hogrules.json instead of global rules.json
        #[arg(long)]
        project: bool,
    },
    /// Remove a rule by ID
    Rm {
        /// Rule ID to remove
        id: String,
        /// Remove from <dir>/.hogrules.json instead of global rules.json
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Seed starter rules for common safe caches (never overwrites existing rules)
    Init {
        /// Preset name (available: dev-mac)
        #[arg(long, default_value = "dev-mac")]
        preset: String,
    },
    /// Test which rule matches a path and what decision it produces
    Match {
        /// Path to test
        path: PathBuf,
        /// Optional simulated size (e.g. 2G)
        #[arg(long, value_parser = parse_size)]
        size: Option<u64>,
        /// Optional simulated age in days
        #[arg(long)]
        age: Option<u64>,
    },
}

struct Node {
    name: String,
    size: u64,
    count: u64,
    children: Vec<Node>, // directories only
}

/// Folder names that are usually build output, dependencies or caches.
const KINDS: &[&str] = &[
    "node_modules", "target", ".git", ".next", ".venv", "venv", "__pycache__",
    "dist", "build", "out", ".cache", "Caches", "DerivedData", ".gradle",
    ".turbo", ".parcel-cache", "Pods", "worktrees", ".terraform", "_build", "deps",
];

const LINK_SHARDS: usize = 64;

/// A set of full clones (files sharing every block, e.g. made by `cp -c` or
/// `clonefile`) as far as one scan has met it.
struct CloneGroup {
    /// Members counted in this scan.
    seen: u32,
    /// Members on the whole volume (1 when a flagged entry has no tracked count,
    /// e.g. HFS-compressed `decmpfs` files, cached to avoid repeated lookups).
    refs: u32,
    /// Exact sum of bytes charged to this group across all members seen so far.
    charged: u64,
}

/// Immutable-ish dependency/object folders eligible for `--fast` cached reuse
/// when their directory mtime hasn't changed since the previous snapshot.
const FAST_CACHE_DIRS: &[&str] = &[
    "node_modules", ".venv", "venv", "Pods", "objects", ".gradle",
];

/// Avoid constructing paths or acquiring a lock once the file cannot
/// make the top N. The cutoff only increases, so a stale read is harmless.
struct LargestFiles {
    limit: usize,
    cutoff: AtomicU64,
    heap: Mutex<BinaryHeap<Reverse<(u64, PathBuf)>>>,
}

impl LargestFiles {
    fn new(limit: usize, min: u64) -> Self {
        Self { limit, cutoff: AtomicU64::new(min), heap: Mutex::new(BinaryHeap::new()) }
    }

    fn consider(&self, size: u64, path: impl FnOnce() -> PathBuf) {
        if self.limit == 0 || size < self.cutoff.load(Ordering::Relaxed) { return; }
        let mut heap = self.heap.lock().unwrap();
        if heap.len() == self.limit {
            let Reverse((smallest, _)) = heap.peek().unwrap();
            if size <= *smallest { return; }
            heap.pop();
        }
        heap.push(Reverse((size, path())));
        if heap.len() == self.limit {
            let Reverse((smallest, _)) = heap.peek().unwrap();
            self.cutoff.store(smallest.saturating_add(1), Ordering::Relaxed);
        }
    }

    fn sorted(self) -> Vec<(u64, PathBuf)> {
        self.heap.into_inner().unwrap().into_sorted_vec().into_iter().map(|v| v.0).collect()
    }
}

struct Ctx<'a> {
    dev: u64,
    cross: bool,
    apparent: bool,
    keep_depth: usize,
    keep_min: u64,
    track_kinds: bool,
    fast_cache: Option<&'a history::Snap>,
    cache_hits: Mutex<HashSet<String>>,
    cache_out: Option<Mutex<HashMap<String, history::CachedDir>>>,
    seen_links: [Mutex<HashSet<(u64, u64)>>; LINK_SHARDS],
    clones: [Mutex<HashMap<(u64, u64), CloneGroup>>; LINK_SHARDS],
    big_files: LargestFiles,
    kinds: Mutex<Vec<(&'static str, u64, u64, PathBuf)>>, // (kind, size, max_mtime, path)
    errors: AtomicU64,
}

impl Ctx<'_> {
    /// Bytes counted in this scan that full clones outside it also hold, so
    /// deleting everything scanned would not free them.
    fn clone_shared_outside(&self) -> u64 {
        self.clones.iter().map(|shard| {
            shard.lock().unwrap().values()
                .filter(|g| g.refs > 1 && g.seen < g.refs)
                .map(|g| g.charged)
                .sum::<u64>()
        }).sum()
    }
}

/// Zero-allocation stack linked-list of path segments, materialized only for
/// big files or matched kind folders.
struct PathSeg<'a> {
    parent: Option<&'a PathSeg<'a>>,
    name: &'a [u8],
}

impl<'a> PathSeg<'a> {
    fn to_path_buf(&self, extra: Option<&[u8]>) -> PathBuf {
        let mut parts: Vec<&[u8]> = Vec::with_capacity(16);
        let mut cur = Some(self);
        while let Some(seg) = cur {
            parts.push(seg.name);
            cur = seg.parent;
        }
        let mut p = PathBuf::new();
        for part in parts.into_iter().rev() {
            p.push(OsStr::from_bytes(part));
        }
        if let Some(e) = extra {
            p.push(OsStr::from_bytes(e));
        }
        p
    }
}

/// Scans the directory open at `fd` (which this function closes).
/// Returns `(size, file_count, max_mtime_secs, kept_children)`.
fn walk(
    fd: RawFd,
    seg: &PathSeg<'_>,
    level: usize,
    in_kind: bool,
    expected: Option<u32>,
    eager_clones: bool,
    sibling_eager: Option<&AtomicBool>,
    ctx: &Ctx,
) -> (u64, u64, u64, Vec<Node>) {
    let mut size = 0u64;
    let mut count = 0u64;
    let mut max_mtime = 0u64;
    let mut dir_buf: Vec<u8> = Vec::new();
    // Offsets into dir_buf, entry count, inode and directory modification time.
    let mut subdirs = Vec::new();
    let eager = eager_clones || sibling_eager.is_some_and(|f| f.load(Ordering::Relaxed));
    let mut regular_files = 0u32;
    let mut uncached_clones = 0u32;
    let ok = scan::list(fd, ctx.apparent, eager, expected, |e| {
        let s = e.size;
        if e.mtime > max_mtime { max_mtime = e.mtime; }
        match e.kind {
            Kind::Dir => {
                size += s;
                if (ctx.cross || e.dev == ctx.dev) && e.dir_entries != Some(0) {
                    let bytes = e.name.to_bytes_with_nul();
                    let start = dir_buf.len();
                    dir_buf.extend_from_slice(bytes);
                    subdirs.push((start, dir_buf.len(), e.dir_entries, e.ino, e.mtime_ns));
                }
            }
            _ => {
                if e.nlink > 1 {
                    let shard = (e.ino as usize) & (LINK_SHARDS - 1);
                    if !ctx.seen_links[shard].lock().unwrap().insert((e.dev, e.ino)) {
                        return;
                    }
                }
                regular_files = regular_files.saturating_add(1);
                // Full clones share one copy of their blocks. Charge each one
                // an equal share, so the copy is counted once across the
                // volume instead of once per clone.
                let mut s = s;
                if s > 0 && e.clone_id != 0 {
                    if e.clone_refs > 1 {
                        let shard = (e.clone_id as usize) & (LINK_SHARDS - 1);
                        let mut map = ctx.clones[shard].lock().unwrap();
                        let entry = map.entry((e.dev, e.clone_id));
                        let is_new = matches!(entry, std::collections::hash_map::Entry::Vacant(_));
                        let g = entry.or_insert(CloneGroup { seen: 0, refs: e.clone_refs, charged: 0 });
                        if g.refs > 1 {
                            s /= g.refs as u64;
                            g.seen += 1;
                            g.charged += s;
                        }
                        if is_new {
                            uncached_clones = uncached_clones.saturating_add(1);
                        }
                    } else if e.shares_all_blocks {
                        let shard = (e.clone_id as usize) & (LINK_SHARDS - 1);
                        let cached = {
                            let mut map = ctx.clones[shard].lock().unwrap();
                            if let Some(g) = map.get_mut(&(e.dev, e.clone_id)) {
                                if g.refs > 1 {
                                    let share = s / g.refs as u64;
                                    g.seen += 1;
                                    g.charged += share;
                                    Some(share)
                                } else {
                                    Some(s)
                                }
                            } else {
                                None
                            }
                        };
                        if let Some(share) = cached {
                            s = share;
                        } else {
                            uncached_clones = uncached_clones.saturating_add(1);
                            let refs = scan::clone_refcnt(fd, e.name);
                            let mut map = ctx.clones[shard].lock().unwrap();
                            let g = map.entry((e.dev, e.clone_id))
                                .or_insert(CloneGroup { seen: 0, refs, charged: 0 });
                            if g.refs > 1 {
                                s /= g.refs as u64;
                                g.seen += 1;
                                g.charged += s;
                            }
                        }
                    }
                }
                size += s;
                count += 1;
                ctx.big_files.consider(s, || seg.to_path_buf(Some(e.name.to_bytes())));
            }
        }
    });
    if !ok { ctx.errors.fetch_add(1, Ordering::Relaxed); }

    // If this directory had many unseen clones, switch its siblings/children to
    // bulk `CMNEXT_CLONE_REFCNT` so dense unique clone trees avoid per-file
    // `getattrlistat` calls; normal directories stay on fast `CMNEXT_EXT_FLAGS`.
    let dense_new_clones = uncached_clones >= 16 && uncached_clones.saturating_mul(4) >= regular_files;
    if dense_new_clones {
        if let Some(flag) = sibling_eager {
            flag.store(true, Ordering::Relaxed);
        }
    }
    let child_eager = if regular_files == 0 { eager } else { dense_new_clones };

    let single = subdirs.len() == 1;
    let sibling_hint = AtomicBool::new(child_eager);
    let visit = |&(start, end, exp, ino, mtime_ns): &(usize, usize, Option<u32>, u64, u64)| {
        let name_bytes = &dir_buf[start..end - 1];
        let child_seg = PathSeg { parent: Some(seg), name: name_bytes };
        let name = std::str::from_utf8(name_bytes).ok();
        let kind = if ctx.track_kinds && !in_kind {
            name.and_then(|n| KINDS.iter().find(|k| **k == n).copied())
        } else { None };
        let cache_path = if (ctx.fast_cache.is_some() || ctx.cache_out.is_some())
            && mtime_ns != 0 && ino != 0 && name.is_some_and(|n| FAST_CACHE_DIRS.contains(&n))
        {
            child_seg.to_path_buf(None).into_os_string().into_string().ok()
        } else { None };
        let hit = cache_path.as_ref().and_then(|path| {
            let snap = ctx.fast_cache?;
            let meta = snap.cache.get(path)?;
            if meta.ino != ino || meta.mtime_ns != mtime_ns { return None; }
            let size = *snap.sizes.get(path)?;
            ctx.cache_hits.lock().unwrap().insert(path.clone());
            Some((size, meta.count, meta.newest, Vec::new()))
        });
        // Don't cache a partial walk. A concurrent failure in another subtree
        // can cause a conservative miss but won't disable the entire snapshot.
        let errors_before = ctx.errors.load(Ordering::Relaxed);
        let (cs, cc, cm, cch) = if let Some(cached) = hit {
            if single { unsafe { libc::close(fd) }; }
            cached
        } else {
            let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&dir_buf[start..end]) };
            let child = scan::open_dir(fd, cstr);
            // Release single-child ancestors before descending down a long chain.
            if single { unsafe { libc::close(fd) }; }
            let Some(child) = child else {
                ctx.errors.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            walk(child, &child_seg, level + 1, in_kind || kind.is_some(),
                exp, child_eager, (!single).then_some(&sibling_hint), ctx)
        };
        let newest = cm.max(mtime_ns / 1_000_000_000);
        if let Some(k) = kind {
            ctx.kinds.lock().unwrap().push((k, cs, newest, child_seg.to_path_buf(None)));
        }
        if cs >= history::RECORD_MIN
            && let (Some(out), Some(path)) = (&ctx.cache_out, cache_path)
            && ctx.errors.load(Ordering::Relaxed) == errors_before
        {
            out.lock().unwrap().insert(path, history::CachedDir { ino, mtime_ns, count: cc, newest });
        }
        let node = (level < ctx.keep_depth || cs >= ctx.keep_min).then(|| Node {
            name: String::from_utf8_lossy(name_bytes).into_owned(),
            size: cs, count: cc, children: cch,
        });
        Some((cs, cc, newest, node))
    };
    let mut children = Vec::new();
    let mut add = |(cs, cc, cm, node)| {
        size += cs;
        count += cc;
        max_mtime = max_mtime.max(cm);
        if let Some(n) = node { children.push(n); }
    };
    match subdirs.as_slice() {
        [] => unsafe { libc::close(fd); },
        [only] => {
            if let Some(item) = visit(only) { add(item); }
        }
        _ => {
            let results: Vec<_> = subdirs.par_iter().filter_map(visit).collect();
            unsafe { libc::close(fd) };
            results.into_iter().for_each(add);
            children.sort_unstable_by_key(|n| Reverse(n.size));
        }
    }
    (size, count, max_mtime, children)
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim().to_uppercase();
    let s = s.strip_suffix('B').unwrap_or(&s);
    let (num, mult) = match s.chars().last() {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        Some('T') => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    num.parse::<f64>().map(|n| (n * mult as f64) as u64).map_err(|e| e.to_string())
}

fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 { v /= 1024.0; i += 1; }
    if i == 0 { format!("{b}B") } else if v >= 100.0 { format!("{v:.0}{}", U[i]) } else { format!("{v:.1}{}", U[i]) }
}

fn bar(frac: f64) -> String {
    let w = 20.0;
    let full = (frac * w).round() as usize;
    format!("{}{}", "█".repeat(full.min(20)), "·".repeat(20 - full.min(20)))
}

fn delta(d: i64) -> String {
    if d.unsigned_abs() < 1 << 20 { return String::new(); }
    format!("{}{}", if d > 0 { "+" } else { "-" }, human(d.unsigned_abs()))
}

fn join(base: &str, name: &str) -> String {
    if base.ends_with('/') { format!("{base}{name}") } else { format!("{base}/{name}") }
}

fn change(prev: Option<&history::Snap>, path: &str, size: u64) -> String {
    match prev {
        Some(p) => delta(size as i64 - *p.sizes.get(path).unwrap_or(&0) as i64),
        None => String::new(),
    }
}

fn print_tree(n: &Node, path: &str, a: &ScanArgs, prev: Option<&history::Snap>, prefix: &str, level: usize) {
    if level >= a.depth { return; }
    let shown: Vec<&Node> = n.children.iter().filter(|c| c.size >= a.min).take(a.top).collect();
    let rest: u64 = n.children.iter().skip(shown.len()).map(|c| c.size).sum::<u64>()
        + n.size - n.children.iter().map(|c| c.size).sum::<u64>();
    let others = n.children.len() - shown.len();
    for (i, c) in shown.iter().enumerate() {
        let last = i == shown.len() - 1 && rest < a.min;
        let frac = if n.size > 0 { c.size as f64 / n.size as f64 } else { 0.0 };
        let cp = join(path, &c.name);
        println!("{:>7} {:>7} {} {:>3.0}% {}{}{}/  ({} files)",
            human(c.size), change(prev, &cp, c.size), bar(frac), frac * 100.0, prefix,
            if last { "└─ " } else { "├─ " }, c.name, c.count);
        let next = format!("{prefix}{}", if last { "   " } else { "│  " });
        print_tree(c, &cp, a, prev, &next, level + 1);
    }
    if rest >= a.min {
        let frac = rest as f64 / n.size.max(1) as f64;
        let what = if others == 0 { "(files here)".to_string() } else { format!("(files here + {others} smaller folders)") };
        println!("{:>7} {:>7} {} {:>3.0}% {}└─ {what}", human(rest), "", bar(frac), frac * 100.0, prefix);
    }
}

fn flatten(n: &Node, path: &str, out: &mut Vec<(String, u64)>) {
    if n.size < history::RECORD_MIN { return; }
    out.push((path.to_string(), n.size));
    for c in &n.children { flatten(c, &join(path, &c.name), out); }
}

fn ago(ts: u64) -> String {
    let s = history::now().saturating_sub(ts);
    match s {
        0..=119 => format!("{s}s ago"),
        120..=7199 => format!("{}m ago", s / 60),
        7200..=172799 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

fn new_ctx(
    dev: u64,
    cross: bool,
    apparent: bool,
    big_files: LargestFiles,
    keep_depth: usize,
    keep_min: u64,
    track_kinds: bool,
    fast_cache: Option<&history::Snap>,
) -> Ctx<'_> {
    Ctx {
        dev, cross, apparent, big_files, keep_depth, keep_min, track_kinds,
        fast_cache,
        cache_hits: Mutex::new(HashSet::new()),
        cache_out: None,
        seen_links: std::array::from_fn(|_| Mutex::new(HashSet::new())),
        clones: std::array::from_fn(|_| Mutex::new(HashMap::new())),
        kinds: Mutex::new(Vec::new()),
        errors: AtomicU64::new(0),
    }
}

fn open_root(root: &Path) -> Option<(RawFd, u64)> {
    let c = CString::new(root.as_os_str().as_bytes()).ok()?;
    let fd = scan::open_dir(libc::AT_FDCWD, &c)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd, &mut st) };
    Some((fd, st.st_dev as u32 as u64))
}

fn mtime_to_age_days(mtime: u64) -> Option<u64> {
    if mtime == 0 { None } else { Some(history::now().saturating_sub(mtime) / 86400) }
}

/// Returns `(size_bytes, max_mtime_secs)` using deep traversal so staleness
/// reflects the most recently modified file inside a directory.
/// When `apparent` is false, the size is what deleting `path` would free:
/// blocks that full clones outside `path` also hold are left out.
fn measure_path(path: &Path, cross: bool, apparent: bool) -> Option<(u64, u64)> {
    if path.is_file() {
        let md = std::fs::metadata(path).ok()?;
        let mt = md.modified().ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if apparent {
            return Some((md.len(), mt));
        }
        let alloc = md.blocks().saturating_mul(512);
        let freeable = if alloc > 0 {
            if let Ok(c) = CString::new(path.as_os_str().as_bytes()) {
                if scan::clone_refcnt(libc::AT_FDCWD, &c) > 1 { 0 } else { alloc }
            } else {
                alloc
            }
        } else {
            0
        };
        return Some((freeable, mt));
    }
    let (fd, dev) = open_root(path)?;
    let ctx = new_ctx(dev, cross, apparent, LargestFiles::new(0, 0), 0, u64::MAX, false, None);
    let seg = PathSeg { parent: None, name: path.as_os_str().as_bytes() };
    let (sz, _, max_mt, _) = walk(fd, &seg, 0, true, None, false, None, &ctx);
    Some((sz.saturating_sub(ctx.clone_shared_outside()), max_mt))
}

fn suggest_rule_cmd(path: &str) -> String {
    let p = Path::new(path);
    let parent = p.parent().map(|x| x.display().to_string()).unwrap_or_else(|| "*".into());
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("*");
    format!("hog rule set --scope '{}' --pattern '{}' --action <keep|clean|ask|ignore> --note '<why>'", parent, name)
}

/// Quick disk space, bloat, and rules overview (ideal first call for agents).
fn run_status(min: u64, as_json: bool) {
    let t = Instant::now();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    let disk = scan::disk_space(&home);
    let all_rules = rules::load_global();
    let discovered = checks::discover_all();
    let apfs_snaps = checks::apfs_local_snapshots();

    let measured: Vec<(checks::ResolvedCheck, u64, Option<u64>)> = discovered
        .into_par_iter()
        .filter_map(|rc| {
            let (sz, mt) = measure_path(&rc.path, false, false)?;
            if sz < min { return None; }
            let age = mtime_to_age_days(mt).or_else(|| history::age_days(&rc.path.display().to_string()));
            Some((rc, sz, age))
        })
        .collect();

    let mut bloat_total = 0u64;
    let mut safe_reclaimable = 0u64;
    let mut ready_by_rules = 0u64;
    let mut needs_decision = 0usize;
    for (rc, sz, age) in &measured {
        let ps = rc.path.display().to_string();
        let ev = rules::evaluate(&all_rules, &ps, *sz, *age);
        if ev.decision == Decision::Ignored { continue; }
        bloat_total += *sz;
        if rc.def.safety == "safe" && ev.decision != Decision::Protected { safe_reclaimable += *sz; }
        match ev.decision {
            Decision::ReadyToClean => ready_by_rules += *sz,
            Decision::NeedsDecision => needs_decision += 1,
            _ => {}
        }
    }
    let learned_spots = history::hotspots(50, min, &all_rules).len();
    let vstate = vault::load();
    let now_ts = history::now();
    let vault_bytes: u64 = vstate.items.iter().map(|i| i.size).sum();
    let vault_expired: Vec<&vault::VaultItem> = vstate.items.iter().filter(|i| i.is_expired(now_ts)).collect();
    let vault_expired_bytes: u64 = vault_expired.iter().map(|i| i.size).sum();
    let (swap_total, swap_used, _) = mem::read_swap();
    let elapsed = t.elapsed().as_secs_f64();

    if as_json {
        let disk_val = match disk {
            Some((tot, avail)) => Val::obj(vec![
                ("total_bytes", Val::UInt(tot)),
                ("total_human", Val::Str(human(tot))),
                ("available_bytes", Val::UInt(avail)),
                ("available_human", Val::Str(human(avail))),
                ("used_percent", Val::Num(if tot > 0 { ((tot - avail) as f64 / tot as f64 * 1000.0).round() / 10.0 } else { 0.0 })),
            ]),
            None => Val::Null,
        };
        println!("{}", Val::obj(vec![
            ("elapsed_secs", Val::Num((elapsed * 1000.0).round() / 1000.0)),
            ("disk", disk_val),
            ("swap_total_bytes", Val::UInt(swap_total)),
            ("swap_used_bytes", Val::UInt(swap_used)),
            ("swap_used_human", Val::Str(human(swap_used))),
            ("rules_count", Val::UInt(all_rules.len() as u64)),
            ("learned_hotspots", Val::UInt(learned_spots as u64)),
            ("known_bloat_bytes", Val::UInt(bloat_total)),
            ("known_bloat_human", Val::Str(human(bloat_total))),
            ("safe_reclaimable_bytes", Val::UInt(safe_reclaimable)),
            ("safe_reclaimable_human", Val::Str(human(safe_reclaimable))),
            ("ready_by_rules_bytes", Val::UInt(ready_by_rules)),
            ("ready_by_rules_human", Val::Str(human(ready_by_rules))),
            ("needs_decision_count", Val::UInt(needs_decision as u64)),
            ("apfs_local_snapshots", Val::UInt(apfs_snaps.len() as u64)),
            ("vault_dir", vstate.vault_dir.clone().map(Val::Str).unwrap_or(Val::Null)),
            ("vault_items", Val::UInt(vstate.items.len() as u64)),
            ("vault_bytes", Val::UInt(vault_bytes)),
            ("vault_human", Val::Str(human(vault_bytes))),
            ("vault_expired_count", Val::UInt(vault_expired.len() as u64)),
            ("vault_expired_bytes", Val::UInt(vault_expired_bytes)),
        ]).to_json_pretty());
        return;
    }

    println!("\nhog status ({:.2}s):", elapsed);
    if let Some((tot, avail)) = disk {
        let pct = if tot > 0 { (tot - avail) as f64 / tot as f64 * 100.0 } else { 0.0 };
        println!("  Disk:            {} available of {} ({:.1}% used)", human(avail), human(tot), pct);
    }
    if swap_total > 0 {
        println!("  Swap:            {} used of {} (run `hog mem` for top memory processes)", human(swap_used), human(swap_total));
    }
    println!("  Known bloat:     {} ({} safe to clean, {} ready via rules)", human(bloat_total), human(safe_reclaimable), human(ready_by_rules));
    println!("  Rules:           {} configured ({} checks need decision)", all_rules.len(), needs_decision);
    println!("  Learned spots:   {} tracked hotspots", learned_spots);
    if vstate.vault_dir.is_some() || !vstate.items.is_empty() {
        println!("  Vault:           {} items ({}, {} expired / {} purgeable)",
            vstate.items.len(), human(vault_bytes), vault_expired.len(), human(vault_expired_bytes));
    }
    if !apfs_snaps.is_empty() {
        println!("  APFS snapshots:  {} local Time Machine snapshots (run `hog check` for details)", apfs_snaps.len());
    }
}

/// Built-in smart bloat checks (Chrome Service Worker bug, Xcode, Electron, caches, etc.).
fn run_check(min: u64, category: Option<&str>, no_save: bool, as_json: bool) {
    let t = Instant::now();
    let discovered: Vec<checks::ResolvedCheck> = checks::discover_all()
        .into_iter()
        .filter(|c| category.is_none_or(|cat| c.def.category.eq_ignore_ascii_case(cat)))
        .collect();
    let all_rules = rules::load_global();
    let apfs_snaps = if category.is_none_or(|c| c.eq_ignore_ascii_case("system")) {
        checks::apfs_local_snapshots()
    } else {
        Vec::new()
    };

    let mut measured: Vec<(checks::ResolvedCheck, u64, Option<u64>)> = discovered
        .into_par_iter()
        .filter_map(|rc| {
            let (sz, mt) = measure_path(&rc.path, false, false)?;
            if sz < min { return None; }
            let ps = rc.path.display().to_string();
            let age = mtime_to_age_days(mt).or_else(|| history::age_days(&ps));
            Some((rc, sz, age))
        })
        .collect();
    measured.sort_by(|a, b| b.1.cmp(&a.1));
    let elapsed = t.elapsed().as_secs_f64();

    let mut save = Vec::new();
    let mut json_items = Vec::new();
    let mut total = 0u64;
    let mut safe_total = 0u64;

    if !as_json {
        if measured.is_empty() && apfs_snaps.is_empty() {
            println!("No known bloat spots >= {} found ({:.2}s).", human(min), elapsed);
        } else if !measured.is_empty() {
            println!("\nBuilt-in bloat checks, measured in {:.2}s:", elapsed);
            println!("{:>7} {:<8} {:<10} {:<24} {}", "size", "safety", "category", "check", "path");
        }
    }

    for (rc, sz, age) in &measured {
        let ps = rc.path.display().to_string();
        let ev = rules::evaluate(&all_rules, &ps, *sz, *age);
        if ev.decision == Decision::Ignored { continue; }
        total += *sz;
        if rc.def.safety == "safe" && ev.decision != Decision::Protected {
            safe_total += *sz;
        }
        save.push((ps.clone(), *sz));

        if as_json {
            json_items.push(Val::obj(vec![
                ("id", Val::Str(rc.def.id.into())),
                ("category", Val::Str(rc.def.category.into())),
                ("path", Val::Str(ps.clone())),
                ("size", Val::UInt(*sz)),
                ("size_human", Val::Str(human(*sz))),
                ("age_days", age.map(Val::UInt).unwrap_or(Val::Null)),
                ("safety", Val::Str(rc.def.safety.into())),
                ("why", Val::Str(rc.def.why.into())),
                ("clean_cmd", rc.def.clean_cmd.map(|c| Val::Str(c.into())).unwrap_or(Val::Null)),
                ("decision", Val::Str(ev.decision.as_str().into())),
                ("rule_id", ev.rule.map(|r| Val::Str(r.id.clone())).unwrap_or(Val::Null)),
                ("suggested_rule_cmd", Val::Str(suggest_rule_cmd(&ps))),
            ]));
        } else {
            let rule_tag = match ev.rule {
                Some(r) => format!(" [rule:{}:{}]", r.action.as_str(), r.id),
                None => String::new(),
            };
            println!("{:>7} {:<8} {:<10} {:<24} {}{}", human(*sz), rc.def.safety, rc.def.category, rc.def.id, ps, rule_tag);
            if let Some(cmd) = rc.def.clean_cmd {
                println!("        {}  (cmd: `{}`)", rc.def.why, cmd);
            } else {
                println!("        {}", rc.def.why);
            }
        }
    }

    if as_json {
        println!("{}", Val::obj(vec![
            ("elapsed_secs", Val::Num((elapsed * 1000.0).round() / 1000.0)),
            ("total_bytes", Val::UInt(total)),
            ("total_human", Val::Str(human(total))),
            ("safe_reclaimable_bytes", Val::UInt(safe_total)),
            ("safe_reclaimable_human", Val::Str(human(safe_total))),
            ("apfs_local_snapshots", Val::Arr(apfs_snaps.iter().map(|s| Val::Str(s.clone())).collect())),
            ("checks", Val::Arr(json_items)),
        ]).to_json_pretty());
    } else {
        if !apfs_snaps.is_empty() {
            println!("\nAPFS local Time Machine snapshots ({} found — can hold 10–50+ GB of purgeable space):", apfs_snaps.len());
            for s in apfs_snaps.iter().take(5) { println!("  {s}"); }
            if apfs_snaps.len() > 5 { println!("  ... and {} more", apfs_snaps.len() - 5); }
            println!("  Reclaim with: `tmutil thinlocalsnapshots / 20000000000 4`");
        }
        if !measured.is_empty() {
            println!("\nTotal across known bloat spots: {} ({} marked safe to clean).", human(total), human(safe_total));
        }
    }

    if !no_save && !save.is_empty() {
        let _ = history::save("(check)", history::now(), &save);
    }
}

/// Re-measure learned hotspots + concrete rule targets.
fn run_hot(top: usize, min: u64, no_save: bool, cross: bool, apparent: bool, as_json: bool) {
    let all_rules = rules::load_global();
    let spots = history::hotspots(top.max(20), min.max(256 << 20), &all_rules);
    if spots.is_empty() {
        if as_json {
            println!("{}", Val::obj(vec![("hotspots", Val::Arr(vec![]))]).to_json_pretty());
        } else {
            println!("hog has nothing learned yet: run a normal scan first (e.g. `hog ~`).");
        }
        return;
    }
    // Also load any project-local .hogrules.json for the hotspot paths.
    let spot_paths: Vec<PathBuf> = spots.iter().map(|s| PathBuf::from(&s.path)).collect();
    let all_rules = rules::load_for_paths(&spot_paths);

    let t = Instant::now();
    let results: Vec<(usize, Option<u64>, Option<u64>)> = spots.par_iter().enumerate().map(|(i, s)| {
        let p = Path::new(&s.path);
        match measure_path(p, cross, apparent) {
            Some((sz, mt)) => (i, Some(sz), mtime_to_age_days(mt).or_else(|| history::age_days(&s.path))),
            None => (i, None, None),
        }
    }).collect();
    let elapsed = t.elapsed().as_secs_f64();

    let mut save = Vec::new();
    let mut json_items = Vec::new();
    if !as_json {
        println!("\nLearned hotspots, re-measured in {:.2}s:", elapsed);
        println!("{:>7} {:>8} {:>11} {:>5} {:>14}  {}", "now", "vs last", "trend/week", "age", "rule", "folder");
    }
    for (i, now_sz, age) in results {
        let s = &spots[i];
        let eval = now_sz.map(|n| rules::evaluate(&all_rules, &s.path, n, age));
        let rule_label = match &eval {
            Some(ev) => match ev.rule {
                Some(r) => format!("{}:{}", r.action.as_str(), ev.decision.as_str()),
                None => "unruled".into(),
            },
            None => "gone".into(),
        };
        if let Some(n) = now_sz {
            save.push((s.path.clone(), n));
            if !as_json {
                let age_s = age.map(|d| format!("{d}d")).unwrap_or_else(|| "-".into());
                let chronic = if s.clean_count > 0 { format!("  [cleaned {}x]", s.clean_count) } else { String::new() };
                println!("{:>7} {:>8} {:>11} {:>5} {:>14}  {}{}",
                    human(n), delta(n as i64 - s.last as i64),
                    delta(s.rate() as i64), age_s, rule_label, s.path, chronic);
            }
        } else if !as_json {
            println!("{:>7} {:>8} {:>11} {:>5} {:>14}  {}  (gone, last seen {})",
                "-", "", "", "-", "gone", s.path, ago(s.last_ts));
        }
        if as_json {
            json_items.push(Val::obj(vec![
                ("path", Val::Str(s.path.clone())),
                ("exists", Val::Bool(now_sz.is_some())),
                ("size", now_sz.map(Val::UInt).unwrap_or(Val::Null)),
                ("size_human", now_sz.map(|n| Val::Str(human(n))).unwrap_or(Val::Null)),
                ("prev_size", Val::UInt(s.last)),
                ("delta", now_sz.map(|n| Val::Int(n as i64 - s.last as i64)).unwrap_or(Val::Null)),
                ("trend_per_week", Val::Int(s.rate() as i64)),
                ("age_days", age.map(Val::UInt).unwrap_or(Val::Null)),
                ("seen", Val::UInt(s.seen as u64)),
                ("clean_count", Val::UInt(s.clean_count as u64)),
                ("reclaimed_total", Val::UInt(s.reclaimed_total)),
                ("decision", eval.as_ref().map(|e| Val::Str(e.decision.as_str().into())).unwrap_or(Val::Null)),
                ("rule_id", eval.as_ref().and_then(|e| e.rule).map(|r| Val::Str(r.id.clone())).unwrap_or(Val::Null)),
                ("rule_action", eval.as_ref().and_then(|e| e.rule).map(|r| Val::Str(r.action.as_str().into())).unwrap_or(Val::Null)),
                ("rule_note", eval.as_ref().and_then(|e| e.rule).map(|r| Val::Str(r.note.clone())).unwrap_or(Val::Null)),
            ]));
        }
    }
    if as_json {
        println!("{}", Val::obj(vec![
            ("elapsed_secs", Val::Num((elapsed * 1000.0).round() / 1000.0)),
            ("hotspots", Val::Arr(json_items)),
        ]).to_json_pretty());
    }
    if !no_save && !apparent { let _ = history::save("(hot)", history::now(), &save); }
}

/// Candidate folder for `hog plan` / `hog clean`.
struct Candidate {
    path: String,
    size: u64,
    age_days: Option<u64>,
    kind: Option<String>,
    clean_count: usize,
}

/// Drop any candidate whose ancestor directory is already in the list
/// (prevents deleting `.next` and then trying to delete `.next/dev/...`).
fn dedup_nested_candidates(cands: &mut Vec<Candidate>) {
    cands.sort_by(|a, b| a.path.len().cmp(&b.path.len()).then_with(|| a.path.cmp(&b.path)));
    let mut kept = HashSet::with_capacity(cands.len());
    cands.retain(|c| {
        if history::parents(&c.path).any(|p| kept.contains(p)) {
            return false;
        }
        let key = c.path.trim_end_matches('/');
        kept.insert(if key.is_empty() { "/".into() } else { key.to_owned() })
    });
    cands.sort_by_key(|c| Reverse(c.size));
}

fn collect_candidates(paths: &[PathBuf], hot: bool, use_checks: bool, min: u64, top: usize, cross: bool) -> (Vec<Candidate>, Vec<Rule>) {
    if use_checks {
        let all_rules = rules::load_global();
        let clean_stats = history::load_clean_stats();
        let discovered = checks::discover_all();
        let mut cands: Vec<Candidate> = discovered.into_par_iter().filter_map(|rc| {
            let (sz, mt) = measure_path(&rc.path, cross, false)?;
            if sz < min { return None; }
            let ps = rc.path.display().to_string();
            let cc = clean_stats.get(&ps).map(|x| x.count).unwrap_or(0);
            Some(Candidate {
                age_days: mtime_to_age_days(mt).or_else(|| history::age_days(&ps)),
                path: ps,
                size: sz,
                kind: Some(rc.def.id.to_string()),
                clean_count: cc,
            })
        }).collect();
        dedup_nested_candidates(&mut cands);
        return (cands, all_rules);
    }

    if hot || (paths.is_empty() && !Path::new(".").exists()) {
        let base_rules = rules::load_global();
        let spots = history::hotspots(top.max(25), min, &base_rules);
        let spot_paths: Vec<PathBuf> = spots.iter().map(|s| PathBuf::from(&s.path)).collect();
        let all_rules = rules::load_for_paths(&spot_paths);
        let mut cands: Vec<Candidate> = spots.par_iter().filter_map(|s| {
            let (sz, mt) = measure_path(Path::new(&s.path), cross, false)?;
            if sz < min && s.seen > 0 { return None; }
            let age = mtime_to_age_days(mt).or_else(|| history::age_days(&s.path));
            Some(Candidate {
                path: s.path.clone(),
                size: sz,
                age_days: age,
                kind: None,
                clean_count: s.clean_count,
            })
        }).collect();
        dedup_nested_candidates(&mut cands);
        return (cands, all_rules);
    }

    let scan_paths = if paths.is_empty() { vec![PathBuf::from(".")] } else { paths.to_vec() };
    let all_rules = rules::load_for_paths(&scan_paths);
    let clean_stats = history::load_clean_stats();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cands = Vec::new();

    for root in &scan_paths {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let Some((fd, dev)) = open_root(&root) else { continue; };
        let ctx = new_ctx(dev, cross, false, LargestFiles::new(0, 0), 2, min, true, None);
        let seg = PathSeg { parent: None, name: root.as_os_str().as_bytes() };
        let (size, count, _, children) = walk(fd, &seg, 0, false, None, false, None, &ctx);
        let tree = Node { name: root.display().to_string(), size, count, children };

        // 1. Add all detected build/cache/dependency kind folders >= min (with deep mtime!)
        for (k, sz, mt, p) in ctx.kinds.into_inner().unwrap() {
            if sz < min { continue; }
            let ps = p.display().to_string();
            if seen.insert(ps.clone()) {
                let cc = clean_stats.get(&ps).map(|x| x.count).unwrap_or(0);
                cands.push(Candidate {
                    age_days: mtime_to_age_days(mt).or_else(|| history::age_days(&ps)),
                    path: ps,
                    size: sz,
                    kind: Some(k.to_string()),
                    clean_count: cc,
                });
            }
        }
        // 2. Also add any large direct/top-level folders that match an explicit rule
        let mut flat = Vec::new();
        flatten(&tree, &root.display().to_string(), &mut flat);
        for (ps, sz) in flat {
            if sz < min || ps == root.display().to_string() { continue; }
            if rules::match_best(&all_rules, &ps).is_some() && seen.insert(ps.clone()) {
                let cc = clean_stats.get(&ps).map(|x| x.count).unwrap_or(0);
                cands.push(Candidate {
                    age_days: history::age_days(&ps),
                    path: ps,
                    size: sz,
                    kind: None,
                    clean_count: cc,
                });
            }
        }
    }
    dedup_nested_candidates(&mut cands);
    (cands, all_rules)
}

fn candidate_to_json(c: &Candidate, ev: &rules::EvalResult<'_>) -> Val {
    Val::obj(vec![
        ("path", Val::Str(c.path.clone())),
        ("size", Val::UInt(c.size)),
        ("size_human", Val::Str(human(c.size))),
        ("age_days", c.age_days.map(Val::UInt).unwrap_or(Val::Null)),
        ("kind", c.kind.as_ref().map(|k| Val::Str(k.clone())).unwrap_or(Val::Null)),
        ("clean_count", Val::UInt(c.clean_count as u64)),
        ("decision", Val::Str(ev.decision.as_str().into())),
        ("reason", Val::Str(ev.reason.clone())),
        ("rule_id", ev.rule.map(|r| Val::Str(r.id.clone())).unwrap_or(Val::Null)),
        ("action", ev.rule.map(|r| Val::Str(r.action.as_str().into())).unwrap_or(Val::Null)),
        ("cmd", ev.rule.and_then(|r| r.cmd.clone()).map(Val::Str).unwrap_or(Val::Null)),
        ("suggested_rule_cmd", if ev.decision == Decision::NeedsDecision {
            Val::Str(suggest_rule_cmd(&c.path))
        } else { Val::Null }),
    ])
}

fn run_plan(paths: &[PathBuf], hot: bool, use_checks: bool, min: u64, top: usize, cross: bool, as_json: bool) {
    let (cands, all_rules) = collect_candidates(paths, hot, use_checks, min, top, cross);
    let mut ready = Vec::new();
    let mut ask = Vec::new();
    let mut below = Vec::new();
    let mut protected = Vec::new();

    for c in &cands {
        let ev = rules::evaluate(&all_rules, &c.path, c.size, c.age_days);
        match ev.decision {
            Decision::ReadyToClean => ready.push((c, ev)),
            Decision::NeedsDecision => ask.push((c, ev)),
            Decision::BelowThreshold => below.push((c, ev)),
            Decision::Protected => protected.push((c, ev)),
            Decision::Ignored => {}
        }
    }

    let reclaimable: u64 = ready.iter().map(|(c, _)| c.size).sum();
    if as_json {
        println!("{}", Val::obj(vec![
            ("reclaimable_bytes", Val::UInt(reclaimable)),
            ("reclaimable_human", Val::Str(human(reclaimable))),
            ("ready_to_clean", Val::Arr(ready.iter().map(|(c, e)| candidate_to_json(c, e)).collect())),
            ("needs_decision", Val::Arr(ask.iter().map(|(c, e)| candidate_to_json(c, e)).collect())),
            ("below_threshold", Val::Arr(below.iter().map(|(c, e)| candidate_to_json(c, e)).collect())),
            ("protected", Val::Arr(protected.iter().map(|(c, e)| candidate_to_json(c, e)).collect())),
        ]).to_json_pretty());
        return;
    }

    println!("\nReady to clean ({} reclaimable across {} items):", human(reclaimable), ready.len());
    for (c, ev) in &ready {
        let r = ev.rule.unwrap();
        let how = match r.action {
            Action::Run => format!("run `{}`", r.cmd.as_deref().unwrap_or("")),
            Action::Vault => "vault (offload to backup)".into(),
            _ => "delete".into(),
        };
        println!("{:>7}  [{:<18}]  {}  ({})", human(c.size), r.id, c.path, how);
    }
    if !ask.is_empty() {
        println!("\nNeeds user decision ({} items — ask the user, then run `hog rule set ...`):", ask.len());
        for (c, ev) in ask.iter().take(top) {
            let age_s = c.age_days.map(|d| format!("{d}d")).unwrap_or_else(|| "-".into());
            println!("{:>7}  {:>4}  {}  ({})", human(c.size), age_s, c.path, ev.reason);
        }
    }
    if !below.is_empty() {
        println!("\nBelow rule threshold ({} items):", below.len());
        for (c, ev) in &below {
            println!("{:>7}  {}  ({})", human(c.size), c.path, ev.reason);
        }
    }
    if !protected.is_empty() {
        println!("\nProtected by `keep` rules ({} items):", protected.len());
        for (c, ev) in &protected {
            println!("{:>7}  {}  ({})", human(c.size), c.path, ev.reason);
        }
    }
}

fn run_clean(paths: &[PathBuf], hot: bool, use_checks: bool, apply: bool, use_trash: bool, only_id: Option<&str>, min: u64, top: usize, cross: bool, as_json: bool) {
    let (cands, all_rules) = collect_candidates(paths, hot, use_checks, min, top, cross);
    let mut actions = Vec::new();
    let mut total_reclaimed = 0u64;

    for c in &cands {
        let ev = rules::evaluate(&all_rules, &c.path, c.size, c.age_days);
        if ev.decision != Decision::ReadyToClean { continue; }
        let Some(rule) = ev.rule else { continue; };
        if let Some(id) = only_id {
            if rule.id != id { continue; }
        }
        let mut status = if apply { "ok".to_string() } else { "dry_run".to_string() };
        let mut reclaimed = c.size;
        if apply {
            match rule.action {
                Action::Clean => {
                    let p = Path::new(&c.path);
                    if let Err(msg) = rules::check_delete_safety(p) {
                        status = format!("blocked: {msg}");
                        reclaimed = 0;
                    } else if use_trash {
                        match rules::move_to_trash(p) {
                            Ok(_) => {
                                status = "trashed".into();
                                let _ = history::record_clean(&c.path, c.size, &rule.id);
                                total_reclaimed += c.size;
                            }
                            Err(e) => { status = format!("error: {e}"); reclaimed = 0; }
                        }
                    } else {
                        let res = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
                        match res {
                            Ok(()) => {
                                let _ = history::record_clean(&c.path, c.size, &rule.id);
                                total_reclaimed += c.size;
                            }
                            Err(e) => { status = format!("error: {e}"); reclaimed = 0; }
                        }
                    }
                }
                Action::Run => {
                    let cmd = rule.cmd.as_deref().unwrap_or("");
                    if cmd.is_empty() {
                        status = "error: rule has action=run but no --cmd".into();
                        reclaimed = 0;
                    } else {
                        let out = Command::new("sh").arg("-c").arg(cmd).current_dir(&c.path).output();
                        match out {
                            Ok(o) if o.status.success() => {
                                let after = measure_path(Path::new(&c.path), cross, false).map(|(s, _)| s).unwrap_or(0);
                                reclaimed = c.size.saturating_sub(after);
                                let _ = history::record_clean(&c.path, reclaimed, &rule.id);
                                total_reclaimed += reclaimed;
                            }
                            Ok(o) => {
                                status = format!("error: exit {} ({})", o.status, String::from_utf8_lossy(&o.stderr).trim());
                                reclaimed = 0;
                            }
                            Err(e) => { status = format!("error: {e}"); reclaimed = 0; }
                        }
                    }
                }
                Action::Vault => {
                    let p = Path::new(&c.path);
                    match vault::put(p, c.size, None, rule.note.clone(), Some(rule.id.clone())) {
                        Ok(item) => {
                            status = format!("vaulted:{}", item.id);
                            let _ = history::record_clean(&c.path, c.size, &rule.id);
                            total_reclaimed += c.size;
                        }
                        Err(e) => { status = format!("error: {e}"); reclaimed = 0; }
                    }
                }
                _ => continue,
            }
        } else {
            total_reclaimed += c.size;
        }
        actions.push(Val::obj(vec![
            ("path", Val::Str(c.path.clone())),
            ("rule_id", Val::Str(rule.id.clone())),
            ("action", Val::Str(rule.action.as_str().into())),
            ("cmd", rule.cmd.clone().map(Val::Str).unwrap_or(Val::Null)),
            ("bytes", Val::UInt(reclaimed)),
            ("bytes_human", Val::Str(human(reclaimed))),
            ("status", Val::Str(status.clone())),
        ]));
        if !as_json {
            let tag = if apply { &status } else { "dry-run" };
            println!("{:>7}  [{:<8}]  {}  (rule: {})", human(reclaimed), tag, c.path, rule.id);
        }
    }

    if as_json {
        println!("{}", Val::obj(vec![
            ("applied", Val::Bool(apply)),
            ("reclaimed_bytes", Val::UInt(total_reclaimed)),
            ("reclaimed_human", Val::Str(human(total_reclaimed))),
            ("items", Val::Arr(actions)),
        ]).to_json_pretty());
    } else if actions.is_empty() {
        println!("Nothing ready to clean (run `hog plan` to see unruled or protected folders).");
    } else if apply {
        println!("\nReclaimed {} across {} items.", human(total_reclaimed), actions.len());
    } else {
        println!("\nDry-run: would reclaim {} across {} items. Re-run with `--apply` to execute.",
            human(total_reclaimed), actions.len());
    }
}

fn run_mem(top: usize, min: u64, group: bool, as_json: bool) {
    let t = Instant::now();
    let (sys, procs, hints) = mem::snapshot(top.max(25));
    let elapsed = t.elapsed().as_secs_f64();

    if group {
        let mut by_app: HashMap<String, (usize, u64, u64)> = HashMap::new();
        for p in &procs {
            let e = by_app.entry(p.name.clone()).or_insert((0, 0, 0));
            e.0 += 1;
            e.1 = e.1.saturating_add(p.mem_bytes);
            e.2 = e.2.saturating_add(p.cmprs_bytes);
        }
        let mut grouped: Vec<(String, usize, u64, u64)> = by_app
            .into_iter()
            .filter(|(_, (_, m, _))| *m >= min)
            .map(|(n, (c, m, cm))| (n, c, m, cm))
            .collect();
        grouped.sort_by(|a, b| b.2.cmp(&a.2));
        grouped.truncate(top);

        if as_json {
            let items: Vec<Val> = grouped.iter().map(|(name, cnt, m, cm)| {
                Val::obj(vec![
                    ("name", Val::Str(name.clone())),
                    ("count", Val::UInt(*cnt as u64)),
                    ("mem_bytes", Val::UInt(*m)),
                    ("mem_human", Val::Str(human(*m))),
                    ("compressed_bytes", Val::UInt(*cm)),
                ])
            }).collect();
            let hints_j: Vec<Val> = hints.iter().map(|h| Val::obj(vec![
                ("kind", Val::Str(h.kind.clone())),
                ("summary", Val::Str(h.summary.clone())),
                ("cmd", h.cmd.clone().map(Val::Str).unwrap_or(Val::Null)),
            ])).collect();
            println!("{}", Val::obj(vec![
                ("elapsed_secs", Val::Num((elapsed * 1000.0).round() / 1000.0)),
                ("phys_used_bytes", Val::UInt(sys.phys_used)),
                ("compressed_bytes", Val::UInt(sys.compressed)),
                ("swap_used_bytes", Val::UInt(sys.swap_used)),
                ("swap_total_bytes", Val::UInt(sys.swap_total)),
                ("load_1m", Val::Num(sys.load_1m)),
                ("procs_total", Val::UInt(sys.procs_total)),
                ("procs_running", Val::UInt(sys.procs_running)),
                ("groups", Val::Arr(items)),
                ("hints", Val::Arr(hints_j)),
            ]).to_json_pretty());
            return;
        }

        println!("\nMemory overview ({:.2}s): {} used ({} wired, {} compressed) | swap: {} / {} | load: {:.1} ({} procs, {} running)",
            elapsed, human(sys.phys_used), human(sys.wired), human(sys.compressed),
            human(sys.swap_used), human(sys.swap_total), sys.load_1m, sys.procs_total, sys.procs_running);
        println!("{:>7} {:>8} {:>6}  {}", "mem", "cmprs", "count", "application");
        for (name, cnt, m, cm) in &grouped {
            println!("{:>7} {:>8} {:>5}x  {}", human(*m), human(*cm), cnt, name);
        }
        if !hints.is_empty() {
            println!("\nHints:");
            for h in &hints {
                if let Some(c) = &h.cmd {
                    println!("  [{}] {}  (cmd: `{}`)", h.kind, h.summary, c);
                } else {
                    println!("  [{}] {}", h.kind, h.summary);
                }
            }
        }
        return;
    }

    let shown: Vec<&mem::ProcMem> = procs.iter().filter(|p| p.mem_bytes >= min).take(top).collect();
    if as_json {
        let items: Vec<Val> = shown.iter().map(|p| {
            Val::obj(vec![
                ("pid", Val::UInt(p.pid as u64)),
                ("name", Val::Str(p.name.clone())),
                ("mem_bytes", Val::UInt(p.mem_bytes)),
                ("mem_human", Val::Str(human(p.mem_bytes))),
                ("compressed_bytes", Val::UInt(p.cmprs_bytes)),
                ("compressed_human", Val::Str(human(p.cmprs_bytes))),
                ("elapsed", Val::Str(p.elapsed.clone())),
                ("command", Val::Str(p.command.clone())),
            ])
        }).collect();
        let hints_j: Vec<Val> = hints.iter().map(|h| Val::obj(vec![
            ("kind", Val::Str(h.kind.clone())),
            ("summary", Val::Str(h.summary.clone())),
            ("cmd", h.cmd.clone().map(Val::Str).unwrap_or(Val::Null)),
        ])).collect();
        println!("{}", Val::obj(vec![
            ("elapsed_secs", Val::Num((elapsed * 1000.0).round() / 1000.0)),
            ("phys_used_bytes", Val::UInt(sys.phys_used)),
            ("phys_used_human", Val::Str(human(sys.phys_used))),
            ("wired_bytes", Val::UInt(sys.wired)),
            ("compressed_bytes", Val::UInt(sys.compressed)),
            ("swap_used_bytes", Val::UInt(sys.swap_used)),
            ("swap_used_human", Val::Str(human(sys.swap_used))),
            ("swap_total_bytes", Val::UInt(sys.swap_total)),
            ("load_1m", Val::Num(sys.load_1m)),
            ("procs_total", Val::UInt(sys.procs_total)),
            ("procs_running", Val::UInt(sys.procs_running)),
            ("processes", Val::Arr(items)),
            ("hints", Val::Arr(hints_j)),
        ]).to_json_pretty());
        return;
    }

    println!("\nMemory overview ({:.2}s): {} used ({} wired, {} compressed) | swap: {} / {} | load: {:.1} ({} procs, {} running)",
        elapsed, human(sys.phys_used), human(sys.wired), human(sys.compressed),
        human(sys.swap_used), human(sys.swap_total), sys.load_1m, sys.procs_total, sys.procs_running);
    println!("{:>7} {:>7} {:>8} {:>11}  {:<16} {}", "pid", "mem", "cmprs", "uptime", "name", "command");
    for p in &shown {
        let cmd_short = if p.command.len() > 72 { format!("{}...", &p.command[..69]) } else { p.command.clone() };
        println!("{:>7} {:>7} {:>8} {:>11}  {:<16} {}",
            p.pid, human(p.mem_bytes), human(p.cmprs_bytes), p.elapsed, p.name, cmd_short);
    }
    if !hints.is_empty() {
        println!("\nHints:");
        for h in &hints {
            if let Some(c) = &h.cmd {
                println!("  [{}] {}  (cmd: `{}`)", h.kind, h.summary, c);
            } else {
                println!("  [{}] {}", h.kind, h.summary);
            }
        }
    }
}

fn run_vault(cmd: VaultCmd, as_json: bool) {
    match cmd {
        VaultCmd::Discover => {
            let dests = vault::discover_destinations();
            if as_json {
                let items: Vec<Val> = dests.iter().map(|d| {
                    Val::obj(vec![
                        ("kind", Val::Str(d.kind.clone())),
                        ("label", Val::Str(d.label.clone())),
                        ("suggested_path", Val::Str(d.suggested_path.clone())),
                        ("available_bytes", d.available_bytes.map(Val::UInt).unwrap_or(Val::Null)),
                        ("available_human", d.available_bytes.map(|b| Val::Str(human(b))).unwrap_or(Val::Null)),
                        ("setup_cmd", Val::Str(format!("hog vault config --path '{}' --ttl 7", d.suggested_path))),
                    ])
                }).collect();
                println!("{}", Val::obj(vec![("destinations", Val::Arr(items))]).to_json_pretty());
            } else if dests.is_empty() {
                println!("No cloud mounts or external drives detected. Configure any folder with:");
                println!("  hog vault config --path /path/to/backup-dir --ttl 7");
            } else {
                println!("{:<16} {:>8}  {:<28} {}", "kind", "avail", "label", "suggested_path");
                for d in &dests {
                    let av = d.available_bytes.map(human).unwrap_or_else(|| "-".into());
                    println!("{:<16} {:>8}  {:<28} {}", d.kind, av, d.label, d.suggested_path);
                }
                println!("\nConfigure with: `hog vault config --path '<suggested_path>' --ttl 7`");
            }
        }
        VaultCmd::Config { path, ttl } => {
            if let Some(p) = path {
                match vault::configure(&p, ttl) {
                    Ok(st) => {
                        if as_json {
                            println!("{}", Val::obj(vec![
                                ("vault_dir", st.vault_dir.map(Val::Str).unwrap_or(Val::Null)),
                                ("default_ttl_days", Val::UInt(st.default_ttl_days)),
                                ("manifest", Val::Str(vault::state_path().display().to_string())),
                            ]).to_json_pretty());
                        } else {
                            println!("Configured vault: {} (default TTL: {}d)",
                                st.vault_dir.as_deref().unwrap_or("-"), st.default_ttl_days);
                        }
                    }
                    Err(e) => { eprintln!("hog: {e}"); std::process::exit(1); }
                }
            } else {
                let mut st = vault::load();
                if let Some(d) = ttl {
                    st.default_ttl_days = d.max(1);
                    if let Err(e) = vault::save(&st) {
                        eprintln!("hog: {e}"); std::process::exit(1);
                    }
                }
                if as_json {
                    println!("{}", Val::obj(vec![
                        ("vault_dir", st.vault_dir.map(Val::Str).unwrap_or(Val::Null)),
                        ("default_ttl_days", Val::UInt(st.default_ttl_days)),
                        ("items_count", Val::UInt(st.items.len() as u64)),
                        ("manifest", Val::Str(vault::state_path().display().to_string())),
                    ]).to_json_pretty());
                } else {
                    println!("vault_dir:        {}", st.vault_dir.as_deref().unwrap_or("(not configured)"));
                    println!("default_ttl_days: {}", st.default_ttl_days);
                    println!("items:            {}", st.items.len());
                }
            }
        }
        VaultCmd::Put { path, ttl, note } => {
            let sz = measure_path(&path, false, false).map(|(s, _)| s).unwrap_or(0);
            match vault::put(&path, sz, ttl, note, None) {
                Ok(item) => {
                    if as_json {
                        println!("{}", Val::obj(vec![
                            ("status", Val::Str("vaulted".into())),
                            ("item", item.to_val()),
                        ]).to_json_pretty());
                    } else {
                        let days = item.days_left(history::now());
                        println!("Vaulted {} ({}) -> {} (id: {}, expires in ~{}d)",
                            item.original_path, human(item.size), item.vault_path, item.id, days);
                    }
                }
                Err(e) => { eprintln!("hog: {e}"); std::process::exit(1); }
            }
        }
        VaultCmd::List => {
            let st = vault::load();
            let now = history::now();
            if as_json {
                let items: Vec<Val> = st.items.iter().map(|i| {
                    Val::obj(vec![
                        ("id", Val::Str(i.id.clone())),
                        ("original_path", Val::Str(i.original_path.clone())),
                        ("vault_path", Val::Str(i.vault_path.clone())),
                        ("size", Val::UInt(i.size)),
                        ("size_human", Val::Str(human(i.size))),
                        ("backed_up_at", Val::UInt(i.backed_up_at)),
                        ("expires_at", Val::UInt(i.expires_at)),
                        ("expired", Val::Bool(i.is_expired(now))),
                        ("days_left", Val::Int(i.days_left(now))),
                        ("note", Val::Str(i.note.clone())),
                    ])
                }).collect();
                println!("{}", Val::obj(vec![
                    ("vault_dir", st.vault_dir.map(Val::Str).unwrap_or(Val::Null)),
                    ("default_ttl_days", Val::UInt(st.default_ttl_days)),
                    ("items", Val::Arr(items)),
                ]).to_json_pretty());
            } else if st.items.is_empty() {
                println!("Vault is empty (dir: {}).", st.vault_dir.as_deref().unwrap_or("not configured"));
            } else {
                println!("{:>7} {:>9}  {:<32} {}", "size", "status", "id", "original_path");
                for i in &st.items {
                    let status = if i.is_expired(now) { "EXPIRED".into() } else { format!("{}d left", i.days_left(now)) };
                    println!("{:>7} {:>9}  {:<32} {}", human(i.size), status, i.id, i.original_path);
                    if !i.note.is_empty() { println!("        note: {}", i.note); }
                }
            }
        }
        VaultCmd::Restore { id, no_keep } => {
            match vault::restore(&id, !no_keep) {
                Ok((item, rule)) => {
                    if as_json {
                        println!("{}", Val::obj(vec![
                            ("status", Val::Str("restored".into())),
                            ("item", item.to_val()),
                            ("keep_rule", rule.map(|r| r.to_val()).unwrap_or(Val::Null)),
                        ]).to_json_pretty());
                    } else {
                        println!("Restored {} ({}) to {}", item.id, human(item.size), item.original_path);
                        if let Some(r) = rule {
                            println!("Added `keep` rule '{}' so hog remembers you needed this.", r.id);
                        }
                    }
                }
                Err(e) => { eprintln!("hog: {e}"); std::process::exit(1); }
            }
        }
        VaultCmd::Expire { apply } => {
            match vault::expire(apply) {
                Ok(results) => {
                    let total: u64 = results.iter().map(|r| r.reclaimed).sum();
                    if as_json {
                        let items: Vec<Val> = results.iter().map(|r| {
                            Val::obj(vec![
                                ("id", Val::Str(r.item.id.clone())),
                                ("vault_path", Val::Str(r.item.vault_path.clone())),
                                ("original_path", Val::Str(r.item.original_path.clone())),
                                ("bytes", Val::UInt(r.reclaimed)),
                                ("bytes_human", Val::Str(human(r.reclaimed))),
                                ("status", Val::Str(r.status.clone())),
                            ])
                        }).collect();
                        println!("{}", Val::obj(vec![
                            ("applied", Val::Bool(apply)),
                            ("reclaimed_bytes", Val::UInt(total)),
                            ("reclaimed_human", Val::Str(human(total))),
                            ("items", Val::Arr(items)),
                        ]).to_json_pretty());
                    } else if results.is_empty() {
                        println!("No expired vault backups to purge.");
                    } else {
                        for r in &results {
                            println!("{:>7}  [{:<15}]  {}  (was {})", human(r.reclaimed), r.status, r.item.id, r.item.original_path);
                        }
                        if apply {
                            println!("\nPurged {} across {} expired backups.", human(total), results.len());
                        } else {
                            println!("\nDry-run: would purge {} across {} expired backups. Re-run with `--apply`.", human(total), results.len());
                        }
                    }
                }
                Err(e) => { eprintln!("hog: {e}"); std::process::exit(1); }
            }
        }
    }
}

fn run_rule(cmd: RuleCmd, as_json: bool) {
    match cmd {
        RuleCmd::List { scope } => {
            let list = match scope {
                Some(p) => rules::load_for_paths(&[p]),
                None => rules::load_global(),
            };
            if as_json {
                println!("{}", Val::obj(vec![
                    ("rules_file", Val::Str(rules::global_rules_path().display().to_string())),
                    ("rules", Val::Arr(list.iter().map(|r| r.to_val()).collect())),
                ]).to_json_pretty());
            } else if list.is_empty() {
                println!("No rules configured yet ({}).", rules::global_rules_path().display());
            } else {
                println!("{:<24} {:<7} {:<10} {:<10} {:<24} {}", "id", "action", "max_size", "max_age", "pattern", "scope");
                for r in &list {
                    let ms = r.max_size.map(human).unwrap_or_else(|| "-".into());
                    let ma = r.max_age_days.map(|d| format!("{d}d")).unwrap_or_else(|| "-".into());
                    println!("{:<24} {:<7} {:<10} {:<10} {:<24} {}", r.id, r.action.as_str(), ms, ma, r.pattern, r.scope);
                    if !r.note.is_empty() { println!("    note: {}", r.note); }
                    if let Some(c) = &r.cmd { println!("    cmd:  {c}"); }
                }
            }
        }
        RuleCmd::Set { scope, pattern, action, cmd, max_size, max_age, note, id, source, project } => {
            if action == Action::Run && cmd.as_deref().unwrap_or("").is_empty() {
                eprintln!("hog: --action run requires --cmd <command>");
                std::process::exit(2);
            }
            let norm_scope = rules::normalize_scope(&scope);
            let explicit_id = id.is_some();
            let rule_id = id.unwrap_or_else(|| rules::generate_id(&norm_scope, &pattern));
            let target_file = if project {
                if norm_scope == "*" {
                    eprintln!("hog: --project requires a folder path in --scope");
                    std::process::exit(2);
                }
                PathBuf::from(&norm_scope).join(rules::PROJECT_RULES_FILE)
            } else {
                rules::global_rules_path()
            };
            let rule = Rule {
                id: rule_id,
                scope: if project { ".".into() } else { norm_scope },
                pattern,
                action,
                cmd,
                max_size,
                max_age_days: max_age,
                note,
                source,
                updated_at: history::now(),
            };
            match rules::upsert(&target_file, rule, explicit_id) {
                Ok(saved) => {
                    if as_json {
                        println!("{}", Val::obj(vec![
                            ("saved_to", Val::Str(target_file.display().to_string())),
                            ("rule", saved.to_val()),
                        ]).to_json_pretty());
                    } else {
                        println!("Saved rule '{}' ({}) -> {}", saved.id, saved.action.as_str(), target_file.display());
                    }
                }
                Err(e) => {
                    eprintln!("hog: failed to save rule: {e}");
                    std::process::exit(1);
                }
            }
        }
        RuleCmd::Rm { id, project } => {
            let target_file = match project {
                Some(dir) => dir.join(rules::PROJECT_RULES_FILE),
                None => rules::global_rules_path(),
            };
            match rules::remove(&target_file, &id) {
                Ok(removed) => {
                    if as_json {
                        println!("{}", Val::obj(vec![
                            ("id", Val::Str(id)),
                            ("removed", Val::Bool(removed)),
                        ]).to_json_pretty());
                    } else if removed {
                        println!("Removed rule '{id}'.");
                    } else {
                        println!("No rule found with id '{id}'.");
                    }
                }
                Err(e) => {
                    eprintln!("hog: failed to update rules: {e}");
                    std::process::exit(1);
                }
            }
        }
        RuleCmd::Init { preset } => {
            match rules::init_preset(&preset) {
                Ok(added) => {
                    if as_json {
                        println!("{}", Val::obj(vec![
                            ("preset", Val::Str(preset)),
                            ("rules_file", Val::Str(rules::global_rules_path().display().to_string())),
                            ("added_count", Val::UInt(added.len() as u64)),
                            ("added", Val::Arr(added.iter().map(|r| r.to_val()).collect())),
                        ]).to_json_pretty());
                    } else if added.is_empty() {
                        println!("All rules from preset '{preset}' are already configured.");
                    } else {
                        println!("Added {} starter rules from preset '{preset}' to {}:", added.len(), rules::global_rules_path().display());
                        for r in &added {
                            println!("  {:<28} {:<6} {}", r.id, r.action.as_str(), r.note);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("hog: {e}");
                    std::process::exit(2);
                }
            }
        }
        RuleCmd::Match { path, size, age } => {
            let canon = std::fs::canonicalize(&path).unwrap_or(path);
            let abs = canon.display().to_string();
            let list = rules::load_for_paths(&[canon.clone()]);
            let measured = if size.is_none() || age.is_none() { measure_path(&canon, false, false) } else { None };
            let sz = size.unwrap_or_else(|| measured.map(|(s, _)| s).unwrap_or(0));
            let age_d = age.or_else(|| measured.and_then(|(_, mt)| mtime_to_age_days(mt))).or_else(|| history::age_days(&abs));
            let ev = rules::evaluate(&list, &abs, sz, age_d);
            if as_json {
                println!("{}", Val::obj(vec![
                    ("path", Val::Str(abs)),
                    ("size", Val::UInt(sz)),
                    ("age_days", age_d.map(Val::UInt).unwrap_or(Val::Null)),
                    ("decision", Val::Str(ev.decision.as_str().into())),
                    ("reason", Val::Str(ev.reason)),
                    ("rule", ev.rule.map(|r| r.to_val()).unwrap_or(Val::Null)),
                ]).to_json_pretty());
            } else {
                println!("path:     {abs}");
                println!("decision: {} ({})", ev.decision.as_str(), ev.reason);
                if let Some(r) = ev.rule {
                    println!("rule:     {} [{} {} -> {}]", r.id, r.scope, r.pattern, r.action.as_str());
                }
            }
        }
    }
}

/// Index current paths and walk ancestors instead of comparing every pair.
fn changes(flat: &[(String, u64)], previous: &HashMap<String, u64>, min: u64) -> Vec<(String, i64)> {
    let mut current = HashSet::with_capacity(flat.len());
    let mut deltas = HashMap::new();
    for (path, size) in flat {
        current.insert(path.as_str());
        let delta = *size as i64 - previous.get(path).copied().unwrap_or(0) as i64;
        if delta.unsigned_abs() >= min { deltas.insert(path.as_str(), delta); }
    }
    for (path, &size) in previous {
        if size >= min && !current.contains(path.as_str()) {
            deltas.insert(path.as_str(), -(size as i64));
        }
    }
    let mut redundant = HashSet::new();
    for (&path, &delta) in &deltas {
        for ancestor in history::parents(path) {
            if let Some(&d) = deltas.get(ancestor)
                && d.signum() == delta.signum()
                && delta.unsigned_abs() as f64 >= 0.7 * d.unsigned_abs() as f64
            {
                redundant.insert(ancestor);
            }
        }
    }
    let mut moved: Vec<_> = deltas.into_iter()
        .filter(|(p, _)| !redundant.contains(p))
        .map(|(p, d)| (p.to_owned(), d)).collect();
    moved.sort_unstable_by(|a, b| b.1.unsigned_abs().cmp(&a.1.unsigned_abs()).then(a.0.cmp(&b.0)));
    moved
}

fn run_scan(a: &ScanArgs, as_json: bool) {
    if a.hot {
        return run_hot(a.top.max(20), a.min.max(256 << 20), a.no_save, a.cross_mounts, a.apparent, as_json);
    }
    let paths = if a.paths.is_empty() { vec![PathBuf::from(".")] } else { a.paths.clone() };
    let all_rules = rules::load_for_paths(&paths);
    let mut json_roots = Vec::new();

    for root in &paths {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let key = root.display().to_string();
        let t = Instant::now();
        let Some((fd, dev)) = open_root(&root) else {
            eprintln!("hog: {}: {}", root.display(), std::io::Error::last_os_error());
            continue;
        };
        // Allocated snapshots are never comparable with apparent sizes.
        let use_cache = a.fast && !a.apparent && !a.cross_mounts;
        let prev = if a.apparent { None } else { history::latest(&key, use_cache) };
        let mut ctx = new_ctx(dev, a.cross_mounts, a.apparent, LargestFiles::new(a.files, a.min),
            a.depth, history::RECORD_MIN, a.kinds, prev.as_ref().filter(|_| use_cache));
        if !a.no_save && !a.apparent && !a.cross_mounts {
            ctx.cache_out = Some(Mutex::default());
        }
        let root_seg = PathSeg { parent: None, name: root.as_os_str().as_bytes() };
        let (size, count, _, children) = walk(fd, &root_seg, 0, false, None, false, None, &ctx);
        let tree = Node { name: key.clone(), size, count, children };
        let secs = t.elapsed().as_secs_f64();
        let prev = prev.as_ref();

        let mut flat = Vec::new();
        flatten(&tree, &key, &mut flat);

        let reused = std::mem::take(&mut *ctx.cache_hits.lock().unwrap());
        let hits = reused.len() as u64;
        let mut cache = ctx.cache_out.take().map(|out| out.into_inner().unwrap()).unwrap_or_default();
        if hits > 0 && let Some(p) = prev {
            // Carry skipped descendants forward so they don't look deleted
            // today and newly created on the next full scan.
            for (path, &size) in &p.sizes {
                if history::parents(path).any(|parent| reused.contains(parent)) {
                    flat.push((path.clone(), size));
                    if let Some(&meta) = p.cache.get(path) { cache.insert(path.clone(), meta); }
                }
            }
        }
        let moved = prev.map(|p| changes(&flat, &p.sizes, (a.min / 4).max(32 << 20))).unwrap_or_default();

        // Subtrees reused from the `--fast` cache weren't walked, so clones
        // inside them would look like clones outside the scan.
        let clone_shared_outside = (hits == 0).then(|| ctx.clone_shared_outside());
        let mut kinds = std::mem::take(&mut *ctx.kinds.lock().unwrap());
        kinds.sort_unstable_by(|x, y| y.1.cmp(&x.1));
        let files = ctx.big_files.sorted();
        let errors = ctx.errors.load(Ordering::Relaxed);

        if as_json {
            let top_children: Vec<Val> = tree.children.iter().filter(|c| c.size >= a.min).take(a.top).map(|c| {
                let cp = join(&key, &c.name);
                Val::obj(vec![
                    ("name", Val::Str(c.name.clone())),
                    ("path", Val::Str(cp.clone())),
                    ("size", Val::UInt(c.size)),
                    ("size_human", Val::Str(human(c.size))),
                    ("files", Val::UInt(c.count)),
                    ("delta", prev.map(|p| Val::Int(c.size as i64 - *p.sizes.get(&cp).unwrap_or(&0) as i64)).unwrap_or(Val::Null)),
                ])
            }).collect();
            let kinds_json: Vec<Val> = kinds.iter().filter(|x| x.1 >= a.min).take(a.top * 2).map(|(k, s, mt, p)| {
                let ps = p.display().to_string();
                let age = mtime_to_age_days(*mt).or_else(|| history::age_days(&ps));
                let ev = rules::evaluate(&all_rules, &ps, *s, age);
                Val::obj(vec![
                    ("kind", Val::Str((*k).into())),
                    ("path", Val::Str(ps)),
                    ("size", Val::UInt(*s)),
                    ("size_human", Val::Str(human(*s))),
                    ("age_days", age.map(Val::UInt).unwrap_or(Val::Null)),
                    ("decision", Val::Str(ev.decision.as_str().into())),
                    ("rule_id", ev.rule.map(|r| Val::Str(r.id.clone())).unwrap_or(Val::Null)),
                ])
            }).collect();
            let files_json: Vec<Val> = files.iter().take(a.files).map(|(s, p)| {
                Val::obj(vec![
                    ("path", Val::Str(p.display().to_string())),
                    ("size", Val::UInt(*s)),
                    ("size_human", Val::Str(human(*s))),
                ])
            }).collect();
            let changed_json: Vec<Val> = moved.iter().take(a.top).map(|(p, d)| {
                Val::obj(vec![("path", Val::Str(p.clone())), ("delta", Val::Int(*d))])
            }).collect();
            json_roots.push(Val::obj(vec![
                ("root", Val::Str(key.clone())),
                ("size", Val::UInt(tree.size)),
                ("size_human", Val::Str(human(tree.size))),
                ("files", Val::UInt(tree.count)),
                ("cached_subtrees", Val::UInt(hits)),
                ("clone_shared_outside_bytes", clone_shared_outside.map(Val::UInt).unwrap_or(Val::Null)),
                ("elapsed_secs", Val::Num((secs * 1000.0).round() / 1000.0)),
                ("unreadable", Val::UInt(errors)),
                ("children", Val::Arr(top_children)),
                ("changed", Val::Arr(changed_json)),
                ("kinds", Val::Arr(kinds_json)),
                ("largest_files", Val::Arr(files_json)),
            ]));
        } else {
            println!("\n{}  {}  ({} files, {:.2}s{}{ }){}", human(tree.size), key, tree.count, secs,
                match errors { 0 => String::new(), e => format!(", {e} unreadable") },
                match hits { 0 => String::new(), h => format!(", {h} cached subtrees") },
                match prev {
                    Some(p) => format!("  {} since last scan {}", { let d = change(Some(p), &key, tree.size); if d.is_empty() { "±0".into() } else { d } }, ago(p.ts)),
                    None => "  (first scan here: changes show from next time)".into(),
                });
            if let Some(shared) = clone_shared_outside.filter(|&n| n >= 1 << 20) {
                println!("        ({} of this is shared with APFS clones outside this folder; deleting it would not free that space)",
                    human(shared));
            }
            print_tree(&tree, &key, a, prev, "", 0);

            if let Some(p) = prev {
                if !moved.is_empty() {
                    println!("\nChanged since last scan ({}):", ago(p.ts));
                    for (path, d) in moved.iter().take(a.top) {
                        println!("{:>8}  {}", delta(*d), path);
                    }
                }
            }
            if a.kinds && !kinds.is_empty() {
                let mut tot: Vec<(&str, u64, usize)> = Vec::new();
                for (k, s, _, _) in &kinds {
                    match tot.iter_mut().find(|t| t.0 == *k) {
                        Some(t) => { t.1 += s; t.2 += 1; }
                        None => tot.push((k, *s, 1)),
                    }
                }
                tot.sort_unstable_by(|x, y| y.1.cmp(&x.1));
                println!("\nBuild / dependency / cache folders (outermost only; run `hog plan` to evaluate rules):");
                for (k, s, n) in tot.iter().filter(|t| t.1 >= a.min) {
                    println!("{:>7}  {:<14} in {} places", human(*s), k, n);
                    for (_, s2, _, p) in kinds.iter().filter(|x| x.0 == *k && x.1 >= a.min).take(3) {
                        let ps = p.display().to_string();
                        let tag = match rules::match_best(&all_rules, &ps) {
                            Some(r) => format!("  [{}:{}]", r.action.as_str(), r.id),
                            None => String::new(),
                        };
                        println!("{:>16}  {}{}", human(*s2), ps, tag);
                    }
                }
            }
            if a.files > 0 && !files.is_empty() {
                println!("\nLargest files:");
                for (s, p) in files.iter().take(a.files) {
                    println!("{:>7}  {}", human(*s), p.display());
                }
            }
        }

        if !a.no_save && !a.apparent {
            if let Err(e) = history::save_scan(&key, history::now(), &flat, &cache) {
                eprintln!("hog: could not save snapshot: {e}");
            }
        }
    }
    if as_json {
        println!("{}", Val::obj(vec![("scans", Val::Arr(json_roots))]).to_json_pretty());
    }
}

fn main() {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); }
    let cli = Cli::parse();
    unsafe {
        let mut r: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) == 0 {
            r.rlim_cur = r.rlim_max.min(1 << 20);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &r) != 0 { r.rlim_cur = 10240; libc::setrlimit(libc::RLIMIT_NOFILE, &r); }
        }
    }
    if !matches!(cli.cmd, Some(Cmd::Mem { .. } | Cmd::Rule { .. } | Cmd::Vault { .. }))
        && std::env::var_os("RAYON_NUM_THREADS").is_none() {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
        let _ = rayon::ThreadPoolBuilder::new().num_threads((n + n / 2).clamp(12, 22)).build_global();
    }

    match cli.cmd {
        Some(Cmd::Status { min }) => run_status(min, cli.json),
        Some(Cmd::Hot { top, min, no_save, cross_mounts, apparent }) => {
            run_hot(top, min, no_save, cross_mounts, apparent, cli.json);
        }
        Some(Cmd::Check { min, category, no_save }) => {
            run_check(min, category.as_deref(), no_save, cli.json);
        }
        Some(Cmd::Rule { action }) => run_rule(action, cli.json),
        Some(Cmd::Plan { paths, hot, checks, min, top, cross_mounts }) => {
            run_plan(&paths, hot, checks, min, top, cross_mounts, cli.json);
        }
        Some(Cmd::Clean { paths, hot, checks, apply, trash, id, min, top, cross_mounts }) => {
            run_clean(&paths, hot, checks, apply, trash, id.as_deref(), min, top, cross_mounts, cli.json);
        }
        Some(Cmd::Mem { top, min, group }) => run_mem(top, min, group, cli.json),
        Some(Cmd::Vault { action }) => run_vault(action, cli.json),
        None => run_scan(&cli.scan, cli.json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn largest_files_bound_memory_and_filter_before_allocating() {
        let files = LargestFiles::new(3, 10);
        files.consider(9, || panic!("below minimum"));
        for size in [10, 45, 45, 12, 100, 25] {
            files.consider(size, || PathBuf::from(size.to_string()));
            assert!(files.heap.lock().unwrap().len() <= 3);
        }
        files.consider(44, || panic!("below cutoff"));
        let sizes: Vec<_> = files.sorted().into_iter().map(|v| v.0).collect();
        assert_eq!(sizes, [100, 45, 45]);
        LargestFiles::new(0, 0).consider(100, || panic!("disabled"));
    }

    #[test]
    fn changes_filter_only_matching_ancestors_and_signs() {
        let previous = HashMap::from([
            ("/a".into(), 100), ("/a/gone".into(), 80), ("/ab".into(), 60),
            ("/b".into(), 200), ("/b/gone".into(), 70),
        ]);
        let current = vec![("/a".into(), 200), ("/ab/new".into(), 150),
            ("/b".into(), 100), ("/tiny".into(), 9)];
        let found = changes(&current, &previous, 10);
        assert_eq!(found, vec![("/ab/new".into(), 150), ("/a".into(), 100),
            ("/a/gone".into(), -80), ("/b/gone".into(), -70), ("/ab".into(), -60)]);
        assert_eq!(history::parents("/one/two").collect::<Vec<_>>(), ["/one", "/"]);
        assert_eq!(history::parents("/").count(), 0);
    }

    #[test]
    fn dedup_nested_drops_children() {
        let mut cands = vec![
            Candidate { path: "/a/.next/dev/cache".into(), size: 100, age_days: None, kind: None, clean_count: 0 },
            Candidate { path: "/a/.next".into(), size: 500, age_days: None, kind: None, clean_count: 0 },
            Candidate { path: "/a/.next-other".into(), size: 200, age_days: None, kind: None, clean_count: 0 },
        ];
        dedup_nested_candidates(&mut cands);
        let paths: Vec<&str> = cands.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, vec!["/a/.next", "/a/.next-other"]);
    }

    /// Full clones share one copy of their data: a folder holding all of them
    /// is charged for it once, a folder holding only some of them frees
    /// nothing when deleted, hard links don't double-count, and dense clone
    /// subtrees (adaptive bulk path) match lazy lookup results.
    #[cfg(target_os = "macos")]
    #[test]
    fn clones_are_counted_once() {
        use std::io::Write;
        const LEN: u64 = 4 << 20;
        let base = std::env::temp_dir().join(format!("hog-clone-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let copies = base.join("copies");
        std::fs::create_dir_all(&copies).unwrap();
        let orig = base.join("orig.bin");
        let mut f = std::fs::File::create(&orig).unwrap();
        f.write_all(&vec![0xA5u8; LEN as usize]).unwrap();
        f.sync_all().unwrap();
        drop(f);
        let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
        let cloned = ["a.bin", "b.bin"].iter().all(|name| unsafe {
            libc::clonefile(c(&orig).as_ptr(), c(&copies.join(name)).as_ptr(), 0) == 0
        });
        // Skip where the temp folder can't clone files, or the system doesn't
        // report clone counts.
        let mut tracked = false;
        if cloned {
            let (fd, _) = open_root(&copies).unwrap();
            scan::list(fd, false, true, None, |e| tracked |= e.clone_refs == 3);
            unsafe { libc::close(fd) };
        }
        if !tracked {
            let _ = std::fs::remove_dir_all(&base);
            eprintln!("skipped: no clone tracking in {}", base.display());
            return;
        }
        // Add a hard link to one of the clones; it must not inflate `seen` or size.
        std::fs::hard_link(copies.join("a.bin"), copies.join("a-link.bin")).unwrap();

        let (all, _) = measure_path(&base, false, false).unwrap();
        let (some, _) = measure_path(&copies, false, false).unwrap();
        let (single, _) = measure_path(&orig, false, false).unwrap();
        let (apparent, _) = measure_path(&base, false, true).unwrap();

        // Also test a dense directory of 24 unique clones to exercise the
        // adaptive bulk `CMNEXT_CLONE_REFCNT` path across sibling subdirs.
        let dense_a = base.join("dense_a");
        let dense_b = base.join("dense_b");
        std::fs::create_dir_all(&dense_a).unwrap();
        std::fs::create_dir_all(&dense_b).unwrap();
        let chunk = vec![0x5Au8; 64 << 10];
        for i in 0..24u32 {
            let src = dense_a.join(format!("f{i:02}.bin"));
            let dst = dense_b.join(format!("f{i:02}.bin"));
            let mut df = std::fs::File::create(&src).unwrap();
            df.write_all(&chunk).unwrap();
            df.sync_all().unwrap();
            drop(df);
            assert_eq!(unsafe { libc::clonefile(c(&src).as_ptr(), c(&dst).as_ptr(), 0) }, 0);
        }
        let (dense_only_a, _) = measure_path(&dense_a, false, false).unwrap();
        let (dense_both, _) = measure_path(&base, false, false).unwrap();

        let _ = std::fs::remove_dir_all(&base);

        // Three clones (plus hard link), one copy on disk.
        assert!(all > LEN * 9 / 10 && all < LEN * 3 / 2, "all three clones measured {all}");
        // The original outside `copies` still holds the data.
        assert!(some < LEN / 2, "two of the three clones measured {some}");
        // Deleting a single cloned file frees none of its shared blocks.
        assert_eq!(single, 0, "single cloned file measured {single}");
        // Apparent size is file length, so every clone (deduped for hard link) counts in full.
        assert!(apparent >= LEN * 3, "apparent size measured {apparent}");
        // Deleting only `dense_a` frees none of the 24 cloned 64 KiB files (1.5 MiB).
        assert!(dense_only_a < (128 << 10), "dense_a alone measured {dense_only_a}");
        // Whole `base` now holds 4 MiB + 24 * 64 KiB = 5.5 MiB once on disk.
        let expected_total = LEN + 24 * (64 << 10);
        assert!(
            dense_both > expected_total * 9 / 10 && dense_both < expected_total * 11 / 10,
            "dense_both measured {dense_both}, expected ~{expected_total}"
        );
    }
}
