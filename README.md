# hog

A fast, self-learning, agent-friendly disk space CLI written in Rust.

`hog` scans directory trees at APFS/NVMe speed, remembers what grows (and what keeps growing back after cleanup), checks notorious bloat spots like the Google Chrome Service Worker cache bug, and enforces per-project / per-folder rules that AI agents can query and update based on user preferences.

## Why `hog`?

- **Built for AI agents and humans**: Every command supports `--json` for structured output alongside crisp terminal tables.
- **Fast**: Uses macOS `getattrlistbulk(2)` (one syscall per batch of entries, skipping empty directories and trailing EOF calls) with parallel traversal via `rayon`, zero-copy entry parsing, and sharded hardlink tracking.
- **Self-learning**: Saves lightweight TSV snapshots of folder sizes (`>= 10M`) and cleanup history. `hog hot` re-measures only learned hotspots and chronic regrowers with weekly growth trends.
- **Per-project & per-folder rules**: Define `keep`, `clean`, `ask`, `ignore`, or `run` rules globally (`~/.local/share/hog/rules.json`) or per repo (`.hogrules.json`) with size and staleness thresholds. `keep` always wins ties.
- **Smart built-in bloat checks**: `hog check` scans 35+ notorious disk hogs in parallel — including the Chrome Service Worker `CacheStorage` bug, Chrome's silent on-device AI models, Electron app caches (Slack/Discord/VS Code/Cursor), Xcode `DerivedData`/Simulators, package manager caches, Docker/OrbStack, and local AI model caches.

## Benchmarks

Machine: Apple M3 Pro (11 cores: 5 performance + 6 efficiency), 18 GB RAM, internal SSD, APFS, macOS 26.7. Caches were warm: each tree had been scanned at least once before. Times are wall clock.

**Earlier full-scan benchmarks on a 290G home folder with 3.56M files**

| Tool | Time |
|---|---|
| `hog` v1 (`std::fs::read_dir` + `lstat` per entry) | 36.8s |
| `hog` v2 (`getattrlistbulk`) | 29.2s |
| **`hog` with `DIR_ENTRYCOUNT`, zero-copy parsing and tree pruning** | **19.1s** |

**A tree of code projects: 127G, 1.13M files**

| Tool | Run 1 | Run 2 | User CPU | Peak RSS |
|---|---:|---:|---:|---:|
| `du -sk` | 43.8s | 38.3s | — | — |
| `hog` v1 (`read_dir` + `lstat`) | 6.7s | 6.1s | — | — |
| `hog` v2 (`getattrlistbulk`) | 4.6s | 5.8s | 0.35s | 25.1 MB |
| **`hog` with tree pruning** | **4.0s** | **4.3s** | **0.16s** | **11.5–17.5 MB** |

That is ~9–11× faster than `du`, with user-space CPU and peak memory cut roughly in half vs. v2.

**Built-in checks & learned hotspots**

| Command | Scope | Time |
|---|---|---:|
| `hog check` | 35+ known bloat spots (Chrome, Xcode, Electron, caches) | **5.1s** |
| `hog hot` | Learned hotspots & rule targets | **< 0.5s** |

**Thread count** (same 127G tree; `RAYON_NUM_THREADS`)

| Threads | Wall | User CPU | System CPU |
|---:|---:|---:|---:|
| 4 | 12.0s | 0.19s | 7.4s |
| 6 | 9.4s | 0.22s | 8.6s |
| 8 | 6.6s | 0.22s | 9.3s |
| 11 | 4.6s | 0.26s | 13.6s |
| 16 | 4.0s | 0.29s | 23.9s |
| 22 | 4.2s | 0.34s | 32.0s |

Most of the CPU time in this benchmark went to APFS metadata calls. Moderate oversubscription keeps more metadata requests in flight without excessive VFS lock contention, so `hog` defaults to 1.5× the available cores, rounded down and clamped to 12–22 workers. Set `RAYON_NUM_THREADS` to override this.

**Comparing local builds**

Run `python3 scripts/bench.py ~/code /path/to/old/hog target/release/hog` after `cargo build --release --locked`. Pick a quiet tree and keep `TMPDIR` outside it. The script warms each binary, alternates their order and prints median wall times over five runs, plus peak RSS on macOS. It checks for differences in scan results and measures `hog hot` separately using 15 synthetic snapshots of 15,000 paths each. Each build gets an isolated `HOG_HOME`.

**Accuracy against `du -sk`**

| Folder | `du` | `hog` |
|---|---:|---:|
| small Rust project | 54 MB | 53.9M |
| ~10k files | 1267 MB | 1.2G |
| ~142k files | 15665 MB | 15.3G |
| 1.13M files | 129791 MB | 127G |

(`hog` prints sizes in binary units: 15665 MB = 15.3G.)

**APFS clones.** Files copied with `clonefile` or `cp -c` share one copy of their blocks until one of them changes: Chrome's `code_sign_clone` folders, copy-on-write `node_modules` installs, duplicated app bundles. `du` counts that copy once per clone, so a folder of clones can look many times larger than the space it takes. `hog` charges each full clone an equal share of the copy, so a scan of a whole volume adds up to what is on disk and a tree with clones in it comes out smaller than `du` reports. When part of a scanned folder is also held by clones outside it, `hog` says how much (`clone_shared_outside_bytes` in `--json`), because deleting the folder would not free that part. `hog check`, `hog hot`, and `hog plan` / `hog clean` with `--checks` or `--hot` leave that part out of the sizes they report. Clones that have since been partly rewritten are still counted in full, and `--apparent` counts every clone in full.

## Install

```bash
cargo install --path .
```

Requires Rust (edition 2024). Zero runtime dependencies; produces a ~1 MB native binary.

## Quick Start

```bash
# One-shot disk space, swap, bloat, and rules overview
hog status

# Top memory hogs by true footprint (including compressed RAM & swap!) + hints
hog mem
hog mem --group --json

# Scan a directory (saves a snapshot so future runs show deltas)
hog ~/github

# Estimate with cached dependency sizes and counts from the last snapshot
hog --fast ~/github

# Run built-in bloat checks (Chrome Service Worker bug, Xcode, Electron, caches, APFS snapshots)
hog check

# Seed starter rules for safe macOS/dev caches
hog rule init --preset dev-mac

# Re-measure only learned hotspots & rule targets
hog hot

# Evaluate folders, hotspots, or built-in bloat checks against your rules
hog plan ~/github
hog plan --checks

# Dry-run cleanup (safe by default)
hog clean ~/github
hog clean --checks

# Execute approved `clean` and `run` rules (add --trash to move to ~/.Trash instead of rm -rf)
hog clean ~/github --apply --trash
hog clean --checks --apply
```

Add `--json` to any command for machine-readable output.

### What `--fast` reuses

After a saved scan, `--fast` can skip `node_modules`, `.venv`, `venv`, `Pods`, `objects` and `.gradle` directories of at least 10 MiB if their inode and directory modification time still match. Older snapshots still work for comparisons. The first scan after upgrading populates the extra cache fields.

Cached folders retain their sizes, file counts, newest modification times and historical descendant sizes. The JSON field `cached_subtrees` shows how many folders were skipped. Edits inside nested directories can leave the parent timestamp unchanged. The largest-file list and printed tree only show details from paths visited on this run. Use a regular scan to check deep changes or refresh the list. Both `--apparent` and `--cross-mounts` bypass the cache.

## Agent Skill

This repo ships a ready-to-use [`SKILL.md`](SKILL.md) for AI coding agents (Claude Code, Antigravity, Cursor, Codex) documenting the full `hog status --json` → `hog plan --json` → `hog rule set` → `hog clean --apply` loop.

## Agent Workflow

`hog` is designed to be driven by an AI coding or system-maintenance agent:

1. **Discover bloat**:
   ```bash
   hog check --json
   hog plan --hot --json
   ```
2. **Handle `needs_decision` items**:
   `hog plan --json` groups findings into `ready_to_clean`, `needs_decision`, `below_threshold`, and `protected`. Each `needs_decision` item includes a `suggested_rule_cmd`.
3. **Ask the user once, then persist their preference**:
   ```bash
   # User says: "Never touch my raw datasets in my-project"
   hog rule set \
     --scope ~/code/my-project \
     --pattern data/raw \
     --action keep \
     --note "User keeps raw datasets" \
     --source agent --json

   # User says: "Always clean Rust target folders over 1G if untouched for 7 days"
   hog rule set \
     --scope '*' \
     --pattern target \
     --action clean \
     --max-size 1G \
     --max-age 7 \
     --note "Safe Rust build artifacts" \
     --source agent --json

   # User says: "Run pnpm store prune when pnpm store grows"
   hog rule set \
     --scope ~/Library/pnpm \
     --pattern store \
     --action run \
     --cmd "pnpm store prune" \
     --max-size 2G \
     --source agent --json
   ```
4. **Apply approved cleanups**:
   ```bash
   hog clean --hot --apply --json
   ```
   `hog clean --apply` **never** deletes `keep`, `ask`, or unruled paths — only `ready_to_clean` entries that satisfy all thresholds. Every cleanup is logged so `hog` tracks chronic regrowers.

## Rule Reference

| Action | Behavior |
| --- | --- |
| `keep` | Protected — never cleaned; shown with your note so agents don't re-ask. Always wins ties at equal specificity. |
| `clean` | Safe to delete via `hog clean --apply` once `--max-size` and `--max-age` thresholds are met. |
| `run` | Runs `--cmd <command>` inside the matched folder when `hog clean --apply` runs. |
| `vault` | Offloads the matched file/folder to your configured quarantine vault (e.g. Google Drive) with auto-expiry. |
| `ask` | Always surfaced under `needs_decision` so an agent asks before acting. |
| `ignore` | Hidden from `hog hot`, `hog check`, and `hog plan`. |

### Precedence
1. Longer `--scope` path prefix beats shorter scope (`*` is lowest).
2. Exact relative subpath (`web/out/raw`) beats basename (`target`) beats wildcard (`*.tif`, `*`).
3. On equal specificity, `keep` > `ask` > `ignore` > `run` > `clean`.

### Project-local rules
Pass `--project` to `hog rule set` to write `.hogrules.json` directly inside a project folder. `hog` automatically loads `.hogrules.json` from any scanned directory or its ancestors.

```bash
hog rule list --scope ~/github/my-app
hog rule match ~/github/my-app/target --size 2G --age 10
hog rule rm global--target
```

## Quarantine Vault (`hog vault`)

For questionable files you *think* you don't need—but want a safety net for—configure a vault directory (such as your Google Drive mount, iCloud Drive, or an external drive) with a TTL (default 7 days):

```bash
# Auto-discover mounted cloud storage, rclone remotes (gdrive:, s3:, ...), or external drives
hog vault discover

# Point hog at any local/mounted folder OR rclone remote with a 7-day retention window
hog vault config --path "gdrive:hog-vault" --ttl 7
# or: hog vault config --path "~/Library/CloudStorage/GoogleDrive-you@gmail.com/My Drive/hog-vault" --ttl 7

# Offload a questionable folder manually (cross-volume copy-verify-delete)
hog vault put ~/code/my-project/old-exports --note "Old build exports"

# Or offload automatically via a `vault` rule
hog rule set --scope ~/github/my-project --pattern 'old-exports' --action vault --max-age 14
hog clean ~/github/my-project --apply

# Check what's in the vault and how many days remain
hog vault list

# Needed it back? Restore to original path (auto-adds a `keep` rule!)
hog vault restore <id>

# Purge backups that sat untouched past their 7-day TTL
hog vault expire          # dry-run
hog vault expire --apply  # permanently delete expired backups
```

## Process Memory (`hog mem`)

Standard `ps` RSS hides swapped and compressed memory—so a process eating 35 GB of swap can look like 100 MB in `ps`. `hog mem` reports **true memory footprint** (physical + compressed + swap) along with swap pressure, load average, and smart hints (booted iOS Simulators, runaway processes > 4 GB, and stale multi-day dev servers like `next-server` / Gradle daemons):

```bash
hog mem              # top processes by true footprint
hog mem --group      # aggregate by application name
hog mem --json       # machine-readable output for agents
```

## Built-in Checks (`hog check`)

Filter with `--category <browser|electron|xcode|packages|containers|ai|system>` and `--min <size>` (default `50M`):

- **Browsers**: Chrome `Service Worker/CacheStorage` bug, Chrome `Caches`, `OptGuideOnDeviceModel`, `OptimizationGuidePredictionModels`, `Crashpad`, `ComponentCrxCache`, `GoogleUpdater/crx_cache`, `IndexedDB`, plus Arc and Brave Service Worker caches.
- **Electron**: Slack `Service Worker/CacheStorage` & `Cache`, Discord `Cache`, VS Code & Cursor `CachedData`.
- **Xcode**: `DerivedData`, `iOS DeviceSupport`, `Archives`, `CoreSimulator/Devices` & `Caches`.
- **Packages**: Homebrew, pnpm, npm, bun, Cargo (`registry/cache` & `registry/src`), uv, pip, Gradle, Go mod cache.
- **Containers & AI**: Docker Desktop VMs, OrbStack, Hugging Face cache, Ollama models.
- **System**: `~/Library/Logs`, `~/.Trash`, and macOS **APFS local Time Machine snapshots** (`tmutil listlocalsnapshots /`).

## Safety Guardrails

- `hog clean` is dry-run by default and **never** deletes `keep`, `ask`, or unruled paths.
- Hard-blocks deleting `/`, `$HOME`, top-level home folders (`Desktop`, `Documents`, `Downloads`, `Library`), `.git` directories, and dirty git worktrees with uncommitted changes.
- `--max-age` uses **deep `mtime`** (the newest file anywhere inside the folder), so active projects aren't mistaken for stale ones.
- Pass `--trash` to `hog clean --apply` to move items to `~/.Trash` instead of permanent removal.

## Data Storage

By default `hog` stores its state in `~/.local/share/hog` (override with `HOG_HOME`):

- `rules.json` — global rules
- `vault.json` — quarantine vault config and backup manifest
- `snapshots/<root-hash>/<timestamp>.tsv` — folder size snapshots (pruned to last 60 per root)
- `events.tsv` — cleanup history and reclaimed byte totals
