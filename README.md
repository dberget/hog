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
