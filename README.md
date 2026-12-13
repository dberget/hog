# hog

A fast, self-learning, agent-friendly disk space CLI written in Rust.

`hog` scans directory trees at APFS/NVMe speed, remembers what grows (and what keeps growing back after cleanup), checks notorious bloat spots like the Google Chrome Service Worker cache bug, and enforces per-project / per-folder rules that AI agents can query and update based on user preferences.

## Why `hog`?

- **Built for AI agents and humans**: Every command supports `--json` for structured output alongside crisp terminal tables.
- **Fast**: Uses macOS `getattrlistbulk(2)` (one syscall per batch of entries, skipping empty directories and trailing EOF calls) with parallel traversal via `rayon`, zero-copy entry parsing, and sharded hardlink tracking.
- **Self-learning**: Saves lightweight TSV snapshots of folder sizes (`>= 10M`) and cleanup history. `hog hot` re-measures only learned hotspots and chronic regrowers with weekly growth trends.
- **Per-project & per-folder rules**: Define `keep`, `clean`, `ask`, `ignore`, or `run` rules globally (`~/.local/share/hog/rules.json`) or per repo (`.hogrules.json`) with size and staleness thresholds. `keep` always wins ties.
- **Smart built-in bloat checks**: `hog check` scans 35+ notorious disk hogs in parallel — including the Chrome Service Worker `CacheStorage` bug, Chrome's silent on-device AI models, Electron app caches (Slack/Discord/VS Code/Cursor), Xcode `DerivedData`/Simulators, package manager caches, Docker/OrbStack, and local AI model caches.

## Benchmark

Measured on macOS (Apple Silicon, APFS) scanning `/Users/davidberget/github` (**1,136,000+ files**, **127 GB**):

| Tool | Wall time | User CPU | Peak RSS |
| --- | ---: | ---: | ---: |
| `du -sk` | ~38.3s | — | — |
| `hog` (full scan) | **~4.0s** (~9.5× faster) | **0.16s** | **~12–17 MB** |
| `hog hot` (learned hotspots) | **< 0.5s** | — | — |

## Install

```bash
cargo install --path .
```

Requires Rust (edition 2024). Zero runtime dependencies; produces a ~1 MB native binary.

## Quick Start

```bash
# Scan a directory (saves a snapshot so future runs show deltas)
hog ~/github

# Run built-in bloat checks (Chrome Service Worker bug, Xcode, caches, etc.)
hog check

# Re-measure only learned hotspots & rule targets
hog hot

# Evaluate folders against your rules (shows ready_to_clean vs needs_decision)
hog plan ~/github

# Dry-run cleanup (safe by default)
hog clean ~/github

# Execute approved `clean` and `run` rules
hog clean ~/github --apply
```

Add `--json` to any command for machine-readable output.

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
   # User says: "Never touch my raw GIS datasets in ned-maps-hunt"
   hog rule set \
     --scope ~/github/ned-maps-hunt \
     --pattern web/out/hunt/raw \
     --action keep \
     --note "User keeps raw GIS datasets" \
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

## Built-in Checks (`hog check`)

Filter with `--category <browser|electron|xcode|packages|containers|ai|system>` and `--min <size>` (default `50M`):

- **Browsers**: Chrome `Service Worker/CacheStorage` bug, Chrome `Caches`, `OptGuideOnDeviceModel`, `OptimizationGuidePredictionModels`, `Crashpad`, `ComponentCrxCache`, `IndexedDB`, plus Arc and Brave Service Worker caches.
- **Electron**: Slack `Service Worker/CacheStorage` & `Cache`, Discord `Cache`, VS Code & Cursor `CachedData`.
- **Xcode**: `DerivedData`, `iOS DeviceSupport`, `Archives`, `CoreSimulator/Devices` & `Caches`.
- **Packages**: Homebrew, pnpm, npm, bun, Cargo (`registry/cache` & `registry/src`), uv, pip, Gradle, Go mod cache.
- **Containers & AI**: Docker Desktop VMs, OrbStack, Hugging Face cache, Ollama models.
- **System**: `~/Library/Logs`, `~/.Trash`.

## Data Storage

By default `hog` stores its state in `~/.local/share/hog` (override with `HOG_HOME`):

- `rules.json` — global rules
- `snapshots/<root-hash>/<timestamp>.tsv` — folder size snapshots (pruned to last 60 per root)
- `events.tsv` — cleanup history and reclaimed byte totals
