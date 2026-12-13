# hog

Find what is eating your disk, fast, and remember where it usually goes.

```
cargo install --path .
hog ~                      # tree of biggest folders, largest files, build/cache folders
hog ~/code -d 3 --min 500M # deeper, smaller cutoff
hog --hot                  # re-measure only the hotspots learned from past scans
```

- **Fast.** One parallel task per directory (rayon). On macOS it lists directories
  with `getattrlistbulk(2)`, so names and sizes come back in bulk with no per-file
  `lstat`. A 292G home folder with 3.5M files scans in about 30s (`du` took ~43s on a
  third of it).
- **Same numbers as `du`.** Allocated size by default (`--apparent` for file length),
  never follows symlinks, counts hard links once, stays on one filesystem (`-x` to cross).
- **Learns over time.** Every scan saves folder sizes (folders >= 10M) to
  `~/.local/share/hog/snapshots` (or `$HOG_HOME`). The next scan of the same root shows
  +/- per folder and names the deepest folders that changed. `--hot` ranks folders that
  are big or keep growing across all scans and re-checks just those.
  `--no-save` skips recording a scan.
- **Build/cache folder summary.** Totals for `node_modules`, `target`, `.next`, `.git`,
  `out`, `Caches`... (outermost only). These are hints, not a delete list: check
  before removing anything.

Run `hog --help` for every option.

## Benchmarks

Machine: Apple M3 Pro (11 cores: 5 performance + 6 efficiency), 18 GB RAM, internal
SSD, APFS, macOS 26.7. Caches were warm: each tree had been scanned at least once
before. Times are wall clock.

**A tree of code projects: 127G, 1.13M files**

| Tool | Run 1 | Run 2 |
|---|---|---|
| `du -sk` | 43.8s | 42.8s |
| hog v1 (`std::fs::read_dir` + `lstat` per entry) | 6.7s | 6.1s |
| hog (`getattrlistbulk`, current) | 3.2s | 5.9s |

That is about 7–13× faster than `du`. The two bulk runs differ a lot, because the
filesystem is the limit (see below).

**A whole home folder: 292G, 3.55M files**

| Tool | Time |
|---|---|
| hog v1 | 36.8s |
| hog (current) | 29.2s |

**Thread count** (same 127G tree; `RAYON_NUM_THREADS`)

| Threads | Wall | User CPU | System CPU |
|---|---|---|---|
| 4 | 18.5s | 0.25s | 8.9s |
| 8 | 6.8s | 0.24s | 12.1s |
| 16 | 4.9s | 0.32s | 20.2s |
| 32 | 4.4s | 0.35s | 26.7s |

Almost all the time is spent in the kernel answering metadata calls. hog's own code
uses under half a second of CPU. Running more threads than there are cores keeps more
requests in flight and still pays off, so hog defaults to twice the core count
(at least 16).

**Accuracy against `du -sk`**

| Folder | `du` | hog |
|---|---|---|
| small Rust project | 54 MB | 53.9M |
| ~10k files | 1267 MB | 1.2G |
| ~142k files | 15665 MB | 15.3G |
| 1.13M files | 129791 MB | 127G |

(hog prints sizes in binary units: 15665 MB = 15.3G.)
