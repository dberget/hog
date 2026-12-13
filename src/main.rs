//! hog: find what is eating your disk, fast.
//!
//! Walks a directory tree in parallel (one rayon task per directory),
//! measures allocated size (st_blocks * 512, same as `du`), never follows
//! symlinks, counts hard-linked files once, and by default stays on one
//! filesystem. Prints a sorted tree of the biggest folders plus the
//! biggest single files.

use clap::Parser;
use rayon::prelude::*;
use std::collections::HashSet;
mod history;
mod scan;
use scan::Kind;
use std::ffi::CString;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Parser)]
#[command(version, about = "Find what is taking up disk space, fast")]
struct Args {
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
}

struct Node {
    name: String,
    size: u64,
    count: u64,
    children: Vec<Node>, // directories only
}

/// Folder names that are usually build output, dependencies or caches.
/// hog only reports them; whether one is safe to delete still needs checking.
const KINDS: &[&str] = &[
    "node_modules", "target", ".git", ".next", ".venv", "venv", "__pycache__",
    "dist", "build", "out", ".cache", "Caches", "DerivedData", ".gradle",
    ".turbo", ".parcel-cache", "Pods", "worktrees", ".terraform", "_build", "deps",
];

struct Ctx {
    dev: u64,
    cross: bool,
    apparent: bool,
    min_file: u64,
    seen_links: Mutex<HashSet<(u64, u64)>>,
    big_files: Mutex<Vec<(u64, PathBuf)>>,
    kinds: Mutex<Vec<(&'static str, u64, PathBuf)>>,
    errors: AtomicU64,
}

/// Scans the directory open at `fd` (which this function closes).
fn walk(fd: RawFd, path: PathBuf, name: String, in_kind: bool, ctx: &Ctx) -> Node {
    let mut size = 0u64;
    let mut count = 0u64;
    let mut subdirs: Vec<CString> = Vec::new();
    let ok = scan::list(fd, |e| {
        let s = if ctx.apparent { e.len } else { e.alloc };
        match e.kind {
            Kind::Dir => {
                if ctx.cross || e.dev == ctx.dev { subdirs.push(e.name); }
                size += s;
            }
            _ => {
                if e.nlink > 1 && !ctx.seen_links.lock().unwrap().insert((e.dev, e.ino)) {
                    return; // hard link already counted
                }
                size += s;
                count += 1;
                if ctx.min_file > 0 && s >= ctx.min_file {
                    let n = std::ffi::OsStr::from_bytes(e.name.as_bytes());
                    ctx.big_files.lock().unwrap().push((s, path.join(n)));
                }
            }
        }
    });
    if !ok { ctx.errors.fetch_add(1, Ordering::Relaxed); }
    let mut children: Vec<Node> = subdirs
        .into_par_iter()
        .filter_map(|c| {
            let n = String::from_utf8_lossy(c.as_bytes()).into_owned();
            let child_path = path.join(std::ffi::OsStr::from_bytes(c.as_bytes()));
            match scan::open_dir(fd, &c) {
                Some(cfd) => {
                    let kind = if in_kind { None } else { KINDS.iter().find(|k| **k == n).copied() };
                    let node = walk(cfd, child_path.clone(), n, in_kind || kind.is_some(), ctx);
                    if let Some(k) = kind {
                        ctx.kinds.lock().unwrap().push((k, node.size, child_path));
                    }
                    Some(node)
                }
                None => { ctx.errors.fetch_add(1, Ordering::Relaxed); None }
            }
        })
        .collect();
    unsafe { libc::close(fd) };
    for c in &children {
        size += c.size;
        count += c.count;
    }
    children.sort_unstable_by(|a, b| b.size.cmp(&a.size));
    Node { name, size, count, children }
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim().to_uppercase();
    let (num, mult) = match s.chars().last() {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        Some('T') => (&s[..s.len() - 1], 1 << 40),
        _ => (&s[..], 1),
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

/// Size change of `path` since the previous snapshot ("" if none or tiny).
fn change(prev: Option<&history::Snap>, path: &str, size: u64) -> String {
    match prev {
        Some(p) => delta(size as i64 - *p.sizes.get(path).unwrap_or(&0) as i64),
        None => String::new(),
    }
}

fn print_tree(n: &Node, path: &str, a: &Args, prev: Option<&history::Snap>, prefix: &str, level: usize) {
    if level >= a.depth { return; }
    let shown: Vec<&Node> = n.children.iter().filter(|c| c.size >= a.min).take(a.top).collect();
    let rest: u64 = n.children.iter().skip(shown.len()).map(|c| c.size).sum::<u64>()
        + n.size - n.children.iter().map(|c| c.size).sum::<u64>(); // + loose files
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

/// Every folder at least RECORD_MIN big, with its absolute path.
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

fn new_ctx(a: &Args, dev: u64, files: bool) -> Ctx {
    Ctx {
        dev, cross: a.cross_mounts, apparent: a.apparent,
        min_file: if files && a.files > 0 { a.min } else { 0 },
        seen_links: Mutex::new(HashSet::new()), big_files: Mutex::new(Vec::new()),
        kinds: Mutex::new(Vec::new()), errors: AtomicU64::new(0),
    }
}

fn open_root(root: &std::path::Path) -> Option<(RawFd, u64)> {
    let c = CString::new(root.as_os_str().as_bytes()).ok()?;
    let fd = scan::open_dir(libc::AT_FDCWD, &c)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd, &mut st) };
    Some((fd, st.st_dev as u32 as u64))
}

/// `--hot`: re-measure only the folders hog has learned are big or growing.
fn hot(a: &Args) {
    let spots = history::hotspots(a.top.max(20), a.min.max(256 << 20));
    if spots.is_empty() {
        println!("hog has nothing learned yet: run a normal scan first (e.g. `hog ~`).");
        return;
    }
    let t = Instant::now();
    let results: Vec<(usize, Option<u64>)> = spots.par_iter().enumerate().map(|(i, s)| {
        let r = open_root(std::path::Path::new(&s.path)).map(|(fd, dev)| {
            let ctx = new_ctx(a, dev, false);
            walk(fd, PathBuf::from(&s.path), String::new(), true, &ctx).size
        });
        (i, r)
    }).collect();
    println!("\nLearned hotspots, re-measured in {:.2}s:", t.elapsed().as_secs_f64());
    println!("{:>7} {:>8} {:>11} {:>7}  {}", "now", "vs last", "trend/week", "seen", "folder");
    let mut save = Vec::new();
    for (i, now) in results {
        let s = &spots[i];
        match now {
            Some(n) => {
                println!("{:>7} {:>8} {:>11} {:>6}x  {}", human(n), delta(n as i64 - s.last as i64),
                    delta(s.rate() as i64), s.seen, s.path);
                save.push((s.path.clone(), n));
            }
            None => println!("{:>7} {:>8} {:>11} {:>6}x  {}  (gone, last seen {})",
                "-", "", "", s.seen, s.path, ago(s.last_ts)),
        }
    }
    if !a.no_save { let _ = history::save("(hot)", history::now(), &save); }
}

fn main() {
    let a = Args::parse();
    // Each in-flight directory holds an fd; lift the soft limit as far as allowed.
    unsafe {
        let mut r: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) == 0 {
            r.rlim_cur = r.rlim_max.min(1 << 20);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &r) != 0 { r.rlim_cur = 10240; libc::setrlimit(libc::RLIMIT_NOFILE, &r); }
        }
    }
    // The work is almost all kernel time in metadata calls; oversubscribing
    // threads keeps more requests in flight and measurably helps on APFS.
    if std::env::var_os("RAYON_NUM_THREADS").is_none() {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
        let _ = rayon::ThreadPoolBuilder::new().num_threads((n * 2).max(16)).build_global();
    }
    if a.hot { return hot(&a); }
    let paths = if a.paths.is_empty() { vec![PathBuf::from(".")] } else { a.paths.clone() };
    for root in &paths {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let key = root.display().to_string();
        let t = Instant::now();
        let Some((fd, dev)) = open_root(&root) else {
            eprintln!("hog: {}: {}", root.display(), std::io::Error::last_os_error());
            continue;
        };
        let ctx = new_ctx(&a, dev, true);
        let tree = walk(fd, root.clone(), key.clone(), false, &ctx);
        let secs = t.elapsed().as_secs_f64();
        let prev = history::latest(&key);
        let prev = prev.as_ref();
        println!("\n{}  {}  ({} files, {:.2}s{}){}", human(tree.size), key, tree.count, secs,
            match ctx.errors.load(Ordering::Relaxed) { 0 => String::new(), e => format!(", {e} unreadable") },
            match prev {
                Some(p) => format!("  {} since last scan {}", { let d = change(Some(p), &key, tree.size); if d.is_empty() { "±0".into() } else { d } }, ago(p.ts)),
                None => "  (first scan here: changes show from next time)".into(),
            });
        print_tree(&tree, &key, &a, prev, "", 0);

        let mut flat = Vec::new();
        flatten(&tree, &key, &mut flat);

        // Where the change since last time actually happened: deepest folders
        // whose growth is not mostly explained by one of their subfolders.
        if let Some(p) = prev {
            let mut moved: Vec<(String, i64)> = flat.iter()
                .map(|(path, s)| (path.clone(), *s as i64 - *p.sizes.get(path).unwrap_or(&0) as i64))
                .chain(p.sizes.iter().filter(|(path, _)| path.starts_with(&key)
                    && !flat.iter().any(|(f, _)| f == *path)).map(|(path, s)| (path.clone(), -(*s as i64))))
                .filter(|(_, d)| d.unsigned_abs() >= (a.min / 4).max(32 << 20))
                .collect();
            let all = moved.clone();
            moved.retain(|(path, d)| {
                let pre = format!("{}/", path.trim_end_matches('/'));
                !all.iter().any(|(q, e)| q.starts_with(&pre) && e.signum() == d.signum()
                    && e.unsigned_abs() as f64 >= 0.7 * d.unsigned_abs() as f64)
            });
            moved.sort_by_key(|(_, d)| std::cmp::Reverse(d.unsigned_abs()));
            if !moved.is_empty() {
                println!("\nChanged since last scan ({}):", ago(p.ts));
                for (path, d) in moved.iter().take(a.top) {
                    println!("{:>8}  {}", delta(*d), path);
                }
            }
        }
        let mut kinds = std::mem::take(&mut *ctx.kinds.lock().unwrap());
        if a.kinds && !kinds.is_empty() {
            kinds.sort_unstable_by(|x, y| y.1.cmp(&x.1));
            let mut tot: Vec<(&str, u64, usize)> = Vec::new();
            for (k, s, _) in &kinds {
                match tot.iter_mut().find(|t| t.0 == *k) {
                    Some(t) => { t.1 += s; t.2 += 1; }
                    None => tot.push((k, *s, 1)),
                }
            }
            tot.sort_unstable_by(|x, y| y.1.cmp(&x.1));
            println!("\nBuild / dependency / cache folders (outermost only; check before deleting):");
            for (k, s, n) in tot.iter().filter(|t| t.1 >= a.min) {
                println!("{:>7}  {:<14} in {} places", human(*s), k, n);
                for (_, s2, p) in kinds.iter().filter(|x| x.0 == *k && x.1 >= a.min).take(3) {
                    println!("{:>16}  {}", human(*s2), p.display());
                }
            }
        }
        let mut files = ctx.big_files.into_inner().unwrap();
        if a.files > 0 && !files.is_empty() {
            files.sort_unstable_by(|x, y| y.0.cmp(&x.0));
            println!("\nLargest files:");
            for (s, p) in files.iter().take(a.files) {
                println!("{:>7}  {}", human(*s), p.display());
            }
        }
        if !a.no_save && !a.apparent {
            if let Err(e) = history::save(&key, history::now(), &flat) {
                eprintln!("hog: could not save snapshot: {e}");
            }
        }
    }
}
