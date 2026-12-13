---
name: hog
description: Use the `hog` CLI to inspect disk usage, detect common macOS/dev bloat (Chrome Service Worker bug, Xcode, Electron, package caches, APFS snapshots), manage per-folder cleanup rules based on user answers, and safely reclaim disk space.
---

# `hog` Agent Workflow

`hog` is a self-learning disk space CLI designed to be driven by AI agents. Always pass `--json` for structured output.

## 1. Triage in One Call

Start with `hog status --json` to get volume free space, swap usage, known bloat totals, rule counts, vault stats, and APFS local snapshot count. If swap is high or the user reports slowness/memory pressure, run `hog mem --json`:

```bash
hog status --json
hog mem --json
hog mem --group --json
```

## 2. Inspect Bloat & Evaluate Rules

```bash
# Built-in checks (Chrome Service Worker bug, Xcode, Electron, package caches, APFS snapshots)
hog check --json

# Evaluate rules against learned hotspots, built-in checks, or a specific directory
hog plan --hot --json
hog plan --checks --json
hog plan ~/github --json
```

`hog plan --json` partitions candidates into 4 buckets:
- `ready_to_clean`: Matched a `clean` or `run` rule AND satisfied `max_size` / `max_age_days` (using deep newest-file `mtime`).
- `needs_decision`: Unruled or marked `ask`. Each item includes a `suggested_rule_cmd`.
- `below_threshold`: Matched `clean`/`run` but hasn't crossed size/age thresholds yet.
- `protected`: Matched a `keep` rule (includes the user's `note`—do not re-ask the user about these).

## 3. Bootstrap Starter Rules (First Run)

If `rules_count` is `0`, offer to seed safe defaults:

```bash
hog rule init --preset dev-mac --json
```

## 4. Persist User Preferences Immediately

Whenever the user answers how to handle a folder (e.g. "keep my raw datasets", "always clean `.next` older than 7 days", "ignore `worktrees`"), save it right away so future runs remember:

```bash
hog rule set \
  --scope '/path/to/project' \
  --pattern 'subpath/or/name' \
  --action <keep|clean|ask|ignore|run|vault> \
  [--cmd '<shell command>'] \
  [--max-size 1G] \
  [--max-age 14] \
  --note '<user preference and context>' \
  --source agent --json
```

Pass `--project` to store the rule in `<scope>/.hogrules.json` instead of global `~/.local/share/hog/rules.json`.

## 5. Quarantine Vault (Backup with Auto-Expiry)

For questionable files the user isn't 100% sure about deleting, offload them to their configured vault (e.g. Google Drive) with a 7-day TTL:

```bash
hog vault discover --json       # find rclone remotes (gdrive:, s3:), cloud mounts, external drives
hog vault config --path '<dir|remote:dir>' --ttl 7 --json
hog vault put '<path>' --ttl 7 --note '<why>' --json
hog vault list --json
hog vault restore <id> --json   # pulls back to original path and adds a `keep` rule
hog vault expire --apply --json # deletes backups untouched past their TTL
```

## 6. Safely Reclaim Space

Always preview first (dry-run is the default), then apply only after user confirmation or matching an already-approved rule:

```bash
# Dry-run
hog clean --checks --json
hog clean --hot --json

# Apply (use --trash to move to ~/.Trash instead of permanent deletion)
hog clean --checks --apply --trash --json
hog clean ~/github --apply --json
```

### Safety Guardrails Built Into `hog`
- `hog clean --apply` **never** deletes `keep`, `ask`, or unruled paths.
- Hard-blocks deleting `/`, `$HOME`, protected home folders (`Desktop`, `Documents`, `Downloads`, `Library`), `.git` directories, and dirty git worktrees with uncommitted changes.
- Use `--fast` on repeat full scans (`hog --fast ~/github`) to reuse cached sizes for unchanged `node_modules`/`.venv`/`Pods`/`.git/objects`.
