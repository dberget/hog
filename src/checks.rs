//! Smart built-in checks for notorious macOS & developer disk/cache bloat spots
//! (Google Chrome Service Worker CacheStorage bug, Chrome on-device AI models,
//! Electron app caches, Xcode DerivedData/Simulators, package caches, etc.).

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub struct CheckDef {
    pub id: &'static str,
    pub category: &'static str,
    /// Relative to `$HOME`. May contain a single `*` segment (e.g. Chrome profiles).
    pub rel_path: &'static str,
    /// `"safe"` | `"caution"` | `"ask"`
    pub safety: &'static str,
    pub why: &'static str,
    /// Suggested cleanup command if better than plain `rm -rf`.
    pub clean_cmd: Option<&'static str>,
}

pub const CHECKS: &[CheckDef] = &[
    // --- Google Chrome & Chromium bloat bugs ---
    CheckDef {
        id: "chrome-service-worker",
        category: "browser",
        rel_path: "Library/Application Support/Google/Chrome/*/Service Worker/CacheStorage",
        safety: "safe",
        why: "Chrome Service Worker CacheStorage bug — silently balloons to tens of GBs; safe to delete (close Chrome first)",
        clean_cmd: None,
    },
    CheckDef {
        id: "chrome-caches",
        category: "browser",
        rel_path: "Library/Caches/Google/Chrome",
        safety: "safe",
        why: "Chrome HTTP/Code/Media disk caches — rebuilt automatically",
        clean_cmd: None,
    },
    CheckDef {
        id: "chrome-on-device-model",
        category: "browser",
        rel_path: "Library/Application Support/Google/Chrome/OptGuideOnDeviceModel",
        safety: "caution",
        why: "Chrome silently downloads multi-GB on-device Gemini/AI model weights here",
        clean_cmd: None,
    },
    CheckDef {
        id: "chrome-opt-guide",
        category: "browser",
        rel_path: "Library/Application Support/Google/Chrome/OptimizationGuidePredictionModels",
        safety: "safe",
        why: "Chrome prediction model caches — rebuilt if needed",
        clean_cmd: None,
    },
    CheckDef {
        id: "chrome-crashpad",
        category: "browser",
        rel_path: "Library/Application Support/Google/Chrome/Crashpad",
        safety: "safe",
        why: "Accumulated Chrome crash dumps",
        clean_cmd: None,
    },
    CheckDef {
        id: "chrome-crx-cache",
        category: "browser",
        rel_path: "Library/Application Support/Google/Chrome/ComponentCrxCache",
        safety: "safe",
        why: "Cached Chrome component/extension CRX archives",
        clean_cmd: None,
    },
    CheckDef {
        id: "google-updater-crx",
        category: "browser",
        rel_path: "Library/Application Support/Google/GoogleUpdater/crx_cache",
        safety: "safe",
        why: "GoogleUpdater cached Chrome/component update archives — safe to delete",
        clean_cmd: None,
    },
    CheckDef {
        id: "chrome-indexeddb",
        category: "browser",
        rel_path: "Library/Application Support/Google/Chrome/*/IndexedDB",
        safety: "ask",
        why: "Chrome IndexedDB site storage — can grow huge from web apps (ask before clearing; may reset offline web app state)",
        clean_cmd: None,
    },
    CheckDef {
        id: "arc-service-worker",
        category: "browser",
        rel_path: "Library/Application Support/Arc/User Data/*/Service Worker/CacheStorage",
        safety: "safe",
        why: "Arc (Chromium) Service Worker CacheStorage bloat — safe to delete",
        clean_cmd: None,
    },
    CheckDef {
        id: "brave-service-worker",
        category: "browser",
        rel_path: "Library/Application Support/BraveSoftware/Brave-Browser/*/Service Worker/CacheStorage",
        safety: "safe",
        why: "Brave (Chromium) Service Worker CacheStorage bloat — safe to delete",
        clean_cmd: None,
    },

    // --- Electron apps (same Chromium cache bloat) ---
    CheckDef {
        id: "slack-service-worker",
        category: "electron",
        rel_path: "Library/Application Support/Slack/Service Worker/CacheStorage",
        safety: "safe",
        why: "Slack Electron Service Worker cache bloat — safe to clear",
        clean_cmd: None,
    },
    CheckDef {
        id: "slack-cache",
        category: "electron",
        rel_path: "Library/Application Support/Slack/Cache",
        safety: "safe",
        why: "Slack Electron HTTP cache — safe to clear",
        clean_cmd: None,
    },
    CheckDef {
        id: "discord-cache",
        category: "electron",
        rel_path: "Library/Application Support/discord/Cache",
        safety: "safe",
        why: "Discord Electron cache — safe to clear",
        clean_cmd: None,
    },
    CheckDef {
        id: "vscode-cached-data",
        category: "electron",
        rel_path: "Library/Application Support/Code/CachedData",
        safety: "safe",
        why: "VS Code V8 bytecode cache — rebuilt on launch",
        clean_cmd: None,
    },
    CheckDef {
        id: "cursor-cached-data",
        category: "electron",
        rel_path: "Library/Application Support/Cursor/CachedData",
        safety: "safe",
        why: "Cursor V8 bytecode cache — rebuilt on launch",
        clean_cmd: None,
    },

    // --- Xcode / iOS / macOS Dev ---
    CheckDef {
        id: "xcode-derived-data",
        category: "xcode",
        rel_path: "Library/Developer/Xcode/DerivedData",
        safety: "safe",
        why: "Xcode build intermediates and indexes — safe to delete, rebuilt on next build",
        clean_cmd: None,
    },
    CheckDef {
        id: "xcode-device-support",
        category: "xcode",
        rel_path: "Library/Developer/Xcode/iOS DeviceSupport",
        safety: "caution",
        why: "Old iOS device debug symbols — safe to delete old iOS versions",
        clean_cmd: None,
    },
    CheckDef {
        id: "xcode-archives",
        category: "xcode",
        rel_path: "Library/Developer/Xcode/Archives",
        safety: "ask",
        why: "Old Xcode release archives (contains dSYMs for crash symbolication — ask before deleting)",
        clean_cmd: None,
    },
    CheckDef {
        id: "xcode-simulators",
        category: "xcode",
        rel_path: "Library/Developer/CoreSimulator/Devices",
        safety: "caution",
        why: "iOS Simulator devices & data — prune unavailable ones with simctl",
        clean_cmd: Some("xcrun simctl delete unavailable"),
    },
    CheckDef {
        id: "xcode-sim-caches",
        category: "xcode",
        rel_path: "Library/Developer/CoreSimulator/Caches",
        safety: "safe",
        why: "CoreSimulator runtime caches",
        clean_cmd: None,
    },

    // --- Package Managers & Language Caches ---
    CheckDef {
        id: "homebrew-cache",
        category: "packages",
        rel_path: "Library/Caches/Homebrew",
        safety: "safe",
        why: "Downloaded Homebrew bottles/tarballs from past installs",
        clean_cmd: Some("brew cleanup"),
    },
    CheckDef {
        id: "pnpm-store-mac",
        category: "packages",
        rel_path: "Library/pnpm/store",
        safety: "safe",
        why: "pnpm global content-addressable store — prune unreferenced packages",
        clean_cmd: Some("pnpm store prune"),
    },
    CheckDef {
        id: "npm-cache",
        category: "packages",
        rel_path: ".npm/_cacache",
        safety: "safe",
        why: "npm download cache",
        clean_cmd: Some("npm cache clean --force"),
    },
    CheckDef {
        id: "bun-cache",
        category: "packages",
        rel_path: ".bun/install/cache",
        safety: "safe",
        why: "Bun package install cache",
        clean_cmd: Some("bun pm cache rm"),
    },
    CheckDef {
        id: "cargo-cache",
        category: "packages",
        rel_path: ".cargo/registry/cache",
        safety: "safe",
        why: "Downloaded Cargo crate tarballs — re-downloaded on demand",
        clean_cmd: None,
    },
    CheckDef {
        id: "cargo-src",
        category: "packages",
        rel_path: ".cargo/registry/src",
        safety: "safe",
        why: "Unpacked Cargo crate sources — re-extracted on demand",
        clean_cmd: None,
    },
    CheckDef {
        id: "uv-cache",
        category: "packages",
        rel_path: ".cache/uv",
        safety: "safe",
        why: "Python uv wheel/package cache",
        clean_cmd: Some("uv cache prune"),
    },
    CheckDef {
        id: "pip-cache",
        category: "packages",
        rel_path: "Library/Caches/pip",
        safety: "safe",
        why: "Python pip wheel cache",
        clean_cmd: Some("pip cache purge"),
    },
    CheckDef {
        id: "gradle-caches",
        category: "packages",
        rel_path: ".gradle/caches",
        safety: "safe",
        why: "Gradle dependency & build caches",
        clean_cmd: None,
    },
    CheckDef {
        id: "go-mod-cache",
        category: "packages",
        rel_path: "go/pkg/mod/cache",
        safety: "safe",
        why: "Go module download cache",
        clean_cmd: Some("go clean -modcache"),
    },

    // --- Containers / VMs ---
    CheckDef {
        id: "docker-vms",
        category: "containers",
        rel_path: "Library/Containers/com.docker.docker/Data/vms",
        safety: "ask",
        why: "Docker Desktop disk image — prune unused images/volumes via Docker CLI",
        clean_cmd: Some("docker system prune -af"),
    },
    CheckDef {
        id: "orbstack-data",
        category: "containers",
        rel_path: ".orbstack",
        safety: "ask",
        why: "OrbStack Linux VMs & Docker data — ask before pruning",
        clean_cmd: Some("docker system prune -af"),
    },

    // --- AI / ML Models ---
    CheckDef {
        id: "huggingface-cache",
        category: "ai",
        rel_path: ".cache/huggingface",
        safety: "ask",
        why: "Hugging Face downloaded model weights — large, ask before deleting",
        clean_cmd: None,
    },
    CheckDef {
        id: "ollama-models",
        category: "ai",
        rel_path: ".ollama/models",
        safety: "ask",
        why: "Ollama local LLM weights — large, ask before deleting",
        clean_cmd: None,
    },

    // --- System ---
    CheckDef {
        id: "user-logs",
        category: "system",
        rel_path: "Library/Logs",
        safety: "caution",
        why: "Accumulated macOS application logs",
        clean_cmd: None,
    },
    CheckDef {
        id: "trash",
        category: "system",
        rel_path: ".Trash",
        safety: "ask",
        why: "Items sitting in Trash — ask before emptying",
        clean_cmd: None,
    },
];

/// Expands a home-relative pattern (supporting `*` wildcard segments) into existing paths.
pub fn resolve_paths(home: &Path, rel_pattern: &str) -> Vec<PathBuf> {
    let mut current = vec![home.to_path_buf()];
    for seg in rel_pattern.split('/') {
        let mut next = Vec::new();
        for base in current {
            if seg == "*" {
                if let Ok(rd) = fs::read_dir(&base) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.is_dir() { next.push(p); }
                    }
                }
            } else {
                let p = base.join(seg);
                if p.exists() { next.push(p); }
            }
        }
        current = next;
        if current.is_empty() { break; }
    }
    current
}

pub struct ResolvedCheck {
    pub def: &'static CheckDef,
    pub path: PathBuf,
}

pub fn discover_all() -> Vec<ResolvedCheck> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for def in CHECKS {
        for path in resolve_paths(&home, def.rel_path) {
            out.push(ResolvedCheck { def, path });
        }
    }
    out
}

/// Lists macOS APFS local Time Machine snapshots on `/` (which can quietly
/// hold 10–50+ GB of purgeable space). Returns empty on non-macOS or error.
pub fn apfs_local_snapshots() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        let Ok(out) = std::process::Command::new("tmutil")
            .args(["listlocalsnapshots", "/"])
            .output()
        else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("com.apple."))
            .map(|l| l.to_string())
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_wildcard_segments() {
        let tmp = std::env::temp_dir().join(format!("hog-check-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let p1 = tmp.join("Chrome/Default/Service Worker/CacheStorage");
        let p2 = tmp.join("Chrome/Profile 1/Service Worker/CacheStorage");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();
        let mut found = resolve_paths(&tmp, "Chrome/*/Service Worker/CacheStorage");
        found.sort();
        assert_eq!(found.len(), 2);
        let _ = fs::remove_dir_all(&tmp);
    }
}
