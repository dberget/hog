//! Quarantine / backup vault for questionable files with auto-expiry.
//!
//! Offloads files or folders to a configured backup directory (e.g. Google Drive,
//! iCloud Drive, or an external drive), tracks original paths and TTLs in
//! `$HOG_HOME/vault.json`, supports one-command restore, and auto-expires
//! untouched backups after their TTL.

use crate::history;
use crate::json::{self, Val};
use crate::rules::{self, Action, Rule};
use crate::scan;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct VaultCandidate {
    pub kind: String,
    pub label: String,
    pub suggested_path: String,
    pub available_bytes: Option<u64>,
}

/// Returns true if `path` looks like an `rclone` remote (e.g. `gdrive:hog-vault`,
/// `s3:my-bucket/hog-vault`), as opposed to a local filesystem path.
pub fn is_rclone_remote(path: &str) -> bool {
    let Some((remote, _)) = path.split_once(':') else { return false; };
    !remote.is_empty()
        && !remote.contains('/')
        && !remote.starts_with('.')
        && remote.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn rclone_join(base: &str, child: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with(':') {
        format!("{base}{child}")
    } else {
        format!("{base}/{child}")
    }
}

fn run_rclone(args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new("rclone")
        .args(args)
        .output()
        .map_err(|e| format!("failed to run `rclone`: {e} (is rclone installed?)"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!("rclone {} failed: {}", args.first().copied().unwrap_or(""), stderr.trim()))
    }
}

/// Discovers mounted cloud storage (Google Drive, iCloud Drive, Dropbox, OneDrive),
/// configured `rclone` remotes (`gdrive:`, `s3:`, etc.), and external drives (`/Volumes/*`).
pub fn discover_destinations() -> Vec<VaultCandidate> {
    let mut out = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);

    // 0. Configured rclone remotes (gdrive:, s3:, b2:, dropbox:, etc.)
    if let Ok(res) = std::process::Command::new("rclone").arg("listremotes").output() {
        if res.status.success() {
            for line in String::from_utf8_lossy(&res.stdout).lines() {
                let remote = line.trim();
                if remote.ends_with(':') && remote.len() > 1 {
                    let name = remote.trim_end_matches(':');
                    out.push(VaultCandidate {
                        kind: "rclone".into(),
                        label: format!("rclone ({remote})"),
                        suggested_path: format!("{name}:hog-vault"),
                        available_bytes: None,
                    });
                }
            }
        }
    }

    if let Some(ref h) = home {
        // 1. macOS CloudStorage mounts (Google Drive, OneDrive, Dropbox, Box, etc.)
        let cloud_dir = h.join("Library/CloudStorage");
        if let Ok(rd) = fs::read_dir(&cloud_dir) {
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
            entries.sort();
            for p in entries {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let (kind, suggested) = if name.starts_with("GoogleDrive") {
                    let my_drive = p.join("My Drive");
                    let base = if my_drive.is_dir() { my_drive } else { p.clone() };
                    ("google-drive", base.join("hog-vault"))
                } else if name.starts_with("OneDrive") {
                    ("onedrive", p.join("hog-vault"))
                } else if name.starts_with("Dropbox") {
                    ("dropbox", p.join("hog-vault"))
                } else if name.starts_with("Box") {
                    ("box", p.join("hog-vault"))
                } else {
                    ("cloud", p.join("hog-vault"))
                };
                let avail = scan::disk_space(&p).map(|(_, a)| a);
                out.push(VaultCandidate {
                    kind: kind.into(),
                    label: name.to_string(),
                    suggested_path: suggested.display().to_string(),
                    available_bytes: avail,
                });
            }
        }

        // 2. iCloud Drive
        let icloud = h.join("Library/Mobile Documents/com~apple~CloudDocs");
        if icloud.is_dir() {
            let avail = scan::disk_space(&icloud).map(|(_, a)| a);
            out.push(VaultCandidate {
                kind: "icloud".into(),
                label: "iCloud Drive".into(),
                suggested_path: icloud.join("hog-vault").display().to_string(),
                available_bytes: avail,
            });
        }

        // 3. Classic ~/Dropbox
        let dropbox = h.join("Dropbox");
        if dropbox.is_dir() {
            let avail = scan::disk_space(&dropbox).map(|(_, a)| a);
            out.push(VaultCandidate {
                kind: "dropbox".into(),
                label: "Dropbox".into(),
                suggested_path: dropbox.join("hog-vault").display().to_string(),
                available_bytes: avail,
            });
        }
    }

    // 4. External drives / mounted volumes on macOS (/Volumes/*)
    #[cfg(target_os = "macos")]
    {
        if let Ok(rd) = fs::read_dir("/Volumes") {
            let mut vols: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            vols.sort();
            for v in vols {
                // Skip symlinks (e.g. Macintosh HD -> /)
                if fs::symlink_metadata(&v).map(|m| m.file_type().is_symlink()).unwrap_or(true) {
                    continue;
                }
                if !v.is_dir() { continue; }
                let name = v.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.is_empty() || name.starts_with('.') || name == "Recovery" || name == "Preboot" {
                    continue;
                }
                let avail = scan::disk_space(&v).map(|(_, a)| a);
                out.push(VaultCandidate {
                    kind: "external-drive".into(),
                    label: name.to_string(),
                    suggested_path: v.join("hog-vault").display().to_string(),
                    available_bytes: avail,
                });
            }
        }
    }

    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultItem {
    pub id: String,
    pub original_path: String,
    pub vault_path: String,
    pub size: u64,
    pub backed_up_at: u64,
    pub expires_at: u64,
    pub note: String,
    pub rule_id: Option<String>,
}

impl VaultItem {
    pub fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }
    pub fn days_left(&self, now: u64) -> i64 {
        (self.expires_at as i64 - now as i64) / 86400
    }
    pub fn to_val(&self) -> Val {
        Val::obj(vec![
            ("id", Val::Str(self.id.clone())),
            ("original_path", Val::Str(self.original_path.clone())),
            ("vault_path", Val::Str(self.vault_path.clone())),
            ("size", Val::UInt(self.size)),
            ("backed_up_at", Val::UInt(self.backed_up_at)),
            ("expires_at", Val::UInt(self.expires_at)),
            ("note", Val::Str(self.note.clone())),
            ("rule_id", self.rule_id.clone().map(Val::Str).unwrap_or(Val::Null)),
        ])
    }
    pub fn from_val(v: &Val) -> Option<Self> {
        Some(VaultItem {
            id: v.get("id")?.as_str()?.to_string(),
            original_path: v.get("original_path")?.as_str()?.to_string(),
            vault_path: v.get("vault_path")?.as_str()?.to_string(),
            size: v.get("size")?.as_u64()?,
            backed_up_at: v.get("backed_up_at")?.as_u64()?,
            expires_at: v.get("expires_at")?.as_u64()?,
            note: v.get("note").and_then(|s| s.as_str()).unwrap_or("").to_string(),
            rule_id: v.get("rule_id").and_then(|s| s.as_str()).map(|s| s.to_string()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct VaultState {
    pub vault_dir: Option<String>,
    pub default_ttl_days: u64,
    pub items: Vec<VaultItem>,
}

impl Default for VaultState {
    fn default() -> Self {
        Self { vault_dir: None, default_ttl_days: 7, items: Vec::new() }
    }
}

pub fn state_path() -> PathBuf {
    history::hog_home().join("vault.json")
}

pub fn load() -> VaultState {
    let Ok(text) = fs::read_to_string(state_path()) else { return VaultState::default(); };
    let Ok(val) = json::parse(&text) else { return VaultState::default(); };
    let vault_dir = val.get("vault_dir").and_then(|v| v.as_str()).map(|s| s.to_string());
    let default_ttl_days = val.get("default_ttl_days").and_then(|v| v.as_u64()).unwrap_or(7);
    let items = val
        .get("items")
        .and_then(|v| v.as_arr())
        .map(|arr| arr.iter().filter_map(VaultItem::from_val).collect())
        .unwrap_or_default();
    VaultState { vault_dir, default_ttl_days, items }
}

pub fn save(state: &VaultState) -> std::io::Result<()> {
    let p = state_path();
    if let Some(parent) = p.parent() { fs::create_dir_all(parent)?; }
    let doc = Val::obj(vec![
        ("version", Val::UInt(1)),
        ("vault_dir", state.vault_dir.clone().map(Val::Str).unwrap_or(Val::Null)),
        ("default_ttl_days", Val::UInt(state.default_ttl_days)),
        ("items", Val::Arr(state.items.iter().map(|i| i.to_val()).collect())),
    ]);
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, doc.to_json_pretty())?;
    fs::rename(&tmp, p)?;
    Ok(())
}

pub fn configure(path: &str, ttl_days: Option<u64>) -> Result<VaultState, String> {
    let trimmed = path.trim();
    let target = if is_rclone_remote(trimmed) {
        // Verify rclone is reachable and create the remote directory.
        run_rclone(&["mkdir", trimmed])?;
        trimmed.trim_end_matches('/').to_string()
    } else {
        let norm = rules::normalize_scope(trimmed);
        if norm == "*" {
            return Err("vault path must be a concrete directory path or rclone remote (e.g. gdrive:hog-vault)".into());
        }
        fs::create_dir_all(&norm).map_err(|e| format!("cannot create vault dir '{norm}': {e}"))?;
        norm
    };
    let mut st = load();
    st.vault_dir = Some(target);
    if let Some(d) = ttl_days {
        st.default_ttl_days = d.max(1);
    }
    save(&st).map_err(|e| e.to_string())?;
    Ok(st)
}

/// Recursively copies a file, symlink, or directory without following symlinks.
fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let md = fs::symlink_metadata(src)?;
    let ft = md.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if ft.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    fs::copy(src, dst)?;
    Ok(())
}

/// Moves `src` to `dst`, falling back to copy-verify-delete across filesystems
/// (e.g. APFS -> Google Drive or external SSD).
pub fn move_path(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create parent failed: {e}"))?;
    }
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    // Cross-device fallback: copy completely, then delete source.
    if let Err(e) = copy_recursive(src, dst) {
        let _ = if dst.is_dir() { fs::remove_dir_all(dst) } else { fs::remove_file(dst) };
        return Err(format!("copy to vault failed: {e}"));
    }
    let rm_res = if src.is_dir() { fs::remove_dir_all(src) } else { fs::remove_file(src) };
    rm_res.map_err(|e| format!("copied to vault, but failed removing original: {e}"))
}

fn make_item_id(ts: u64, src: &Path) -> String {
    let raw_name = src.file_name().and_then(|n| n.to_str()).unwrap_or("item");
    let mut slug = String::with_capacity(raw_name.len());
    for ch in raw_name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "item" } else { slug };
    format!("{ts}-{slug}")
}

/// Offload `src` into the configured vault (local/mounted dir or `rclone` remote)
/// with a TTL in days.
pub fn put(
    src: &Path,
    size: u64,
    ttl_days: Option<u64>,
    note: String,
    rule_id: Option<String>,
) -> Result<VaultItem, String> {
    rules::check_delete_safety(src)?;
    let canon = fs::canonicalize(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let mut st = load();
    let Some(vault_dir) = st.vault_dir.clone() else {
        return Err("vault not configured yet: run `hog vault config --path <dir|remote:dir> --ttl 7`".into());
    };
    let now = history::now();
    let ttl = ttl_days.unwrap_or(st.default_ttl_days).max(1);
    let mut id = make_item_id(now, &canon);
    let vault_path_str = if is_rclone_remote(&vault_dir) {
        let mut suffix = 1u32;
        while st.items.iter().any(|i| i.id == id) {
            id = format!("{}-{suffix}", make_item_id(now, &canon));
            suffix += 1;
        }
        let dst = rclone_join(&vault_dir, &id);
        let src_s = canon.display().to_string();
        // Copy first, verify success, then delete local source so a failed upload never loses data.
        if canon.is_dir() {
            run_rclone(&["copy", &src_s, &dst])?;
            fs::remove_dir_all(&canon).map_err(|e| format!("uploaded to {dst}, but failed removing local dir: {e}"))?;
        } else {
            run_rclone(&["copyto", &src_s, &dst])?;
            fs::remove_file(&canon).map_err(|e| format!("uploaded to {dst}, but failed removing local file: {e}"))?;
        }
        dst
    } else {
        fs::create_dir_all(&vault_dir).map_err(|e| format!("vault dir unavailable: {e}"))?;
        let mut dst = PathBuf::from(&vault_dir).join(&id);
        let mut suffix = 1u32;
        while dst.exists() {
            id = format!("{}-{suffix}", make_item_id(now, &canon));
            dst = PathBuf::from(&vault_dir).join(&id);
            suffix += 1;
        }
        move_path(&canon, &dst)?;
        dst.display().to_string()
    };

    let item = VaultItem {
        id,
        original_path: canon.display().to_string(),
        vault_path: vault_path_str,
        size,
        backed_up_at: now,
        expires_at: now.saturating_add(ttl.saturating_mul(86400)),
        note,
        rule_id,
    };
    st.items.push(item.clone());
    save(&st).map_err(|e| e.to_string())?;
    Ok(item)
}

/// Restore a vaulted item back to its original path.
/// If `protect` is true, also saves a `keep` rule so `hog` doesn't vault it again.
pub fn restore(id: &str, protect: bool) -> Result<(VaultItem, Option<Rule>), String> {
    let mut st = load();
    let Some(idx) = st.items.iter().position(|i| i.id == id) else {
        return Err(format!("no vaulted item found with id '{id}'"));
    };
    let item = st.items[idx].clone();
    let orig = Path::new(&item.original_path);
    if orig.exists() {
        return Err(format!("destination '{}' already exists; move or remove it first", item.original_path));
    }
    if is_rclone_remote(&item.vault_path) {
        if let Some(parent) = orig.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create parent failed: {e}"))?;
        }
        // Try directory copy first; if it's a single file, copyto handles it.
        if run_rclone(&["copy", &item.vault_path, &item.original_path]).is_err() {
            run_rclone(&["copyto", &item.vault_path, &item.original_path])?;
        }
        // Remove remote copy after successful download.
        let _ = run_rclone(&["purge", &item.vault_path])
            .or_else(|_| run_rclone(&["deletefile", &item.vault_path]));
    } else {
        let vp = Path::new(&item.vault_path);
        if !vp.exists() {
            return Err(format!("vault backup '{}' is missing on disk", item.vault_path));
        }
        move_path(vp, orig)?;
    }
    st.items.remove(idx);
    save(&st).map_err(|e| e.to_string())?;

    let saved_rule = if protect {
        let rule = Rule {
            id: rules::generate_id(&item.original_path, "*"),
            scope: item.original_path.clone(),
            pattern: "*".into(),
            action: Action::Keep,
            cmd: None,
            max_size: None,
            max_age_days: None,
            note: "Restored from hog vault — user needed this back".into(),
            source: "learned".into(),
            updated_at: history::now(),
        };
        rules::upsert(&rules::global_rules_path(), rule, false).ok()
    } else {
        None
    };

    Ok((item, saved_rule))
}

pub struct ExpireResult {
    pub item: VaultItem,
    pub status: String,
    pub reclaimed: u64,
}

/// Find (and with `apply = true`, permanently delete) all vaulted items past
/// their `expires_at` timestamp.
pub fn expire(apply: bool) -> Result<Vec<ExpireResult>, String> {
    let now = history::now();
    let mut st = load();
    let mut results = Vec::new();
    let mut remaining = Vec::with_capacity(st.items.len());

    for item in st.items.drain(..) {
        if !item.is_expired(now) {
            remaining.push(item);
            continue;
        }
        if !apply {
            results.push(ExpireResult {
                reclaimed: item.size,
                item: item.clone(),
                status: "dry_run".into(),
            });
            remaining.push(item);
            continue;
        }
        let res: Result<(), String> = if is_rclone_remote(&item.vault_path) {
            run_rclone(&["purge", &item.vault_path])
                .or_else(|_| run_rclone(&["deletefile", &item.vault_path]))
        } else {
            let vp = Path::new(&item.vault_path);
            let r = if !vp.exists() {
                Ok(())
            } else if vp.is_dir() {
                fs::remove_dir_all(vp)
            } else {
                fs::remove_file(vp)
            };
            r.map_err(|e| e.to_string())
        };
        match res {
            Ok(()) => {
                let _ = history::record_clean(&item.vault_path, item.size, "vault-expire");
                results.push(ExpireResult {
                    reclaimed: item.size,
                    item,
                    status: "expired_deleted".into(),
                });
            }
            Err(e) => {
                results.push(ExpireResult {
                    reclaimed: 0,
                    item: item.clone(),
                    status: format!("error: {e}"),
                });
                remaining.push(item);
            }
        }
    }
    if apply {
        st.items = remaining;
        save(&st).map_err(|e| e.to_string())?;
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_restore_and_expire_lifecycle() {
        let base = std::env::temp_dir().join(format!("hog-vault-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("hog-home");
        let vdir = base.join("gdrive-vault");
        let src_dir = base.join("work/project/export");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("data.bin"), b"hello world").unwrap();
        unsafe { std::env::set_var("HOG_HOME", &home); }

        configure(&vdir.display().to_string(), Some(7)).unwrap();
        let item = put(&src_dir, 11, Some(7), "test export".into(), None).unwrap();
        assert!(!src_dir.exists());
        assert!(Path::new(&item.vault_path).join("data.bin").exists());

        // Restore with protect=false
        let (restored, _) = restore(&item.id, false).unwrap();
        assert_eq!(restored.id, item.id);
        assert!(src_dir.join("data.bin").exists());

        // Put again, backdate expires_at, then expire --apply
        let item2 = put(&src_dir, 11, Some(7), "expire me".into(), None).unwrap();
        let mut st = load();
        st.items[0].expires_at = 1;
        save(&st).unwrap();

        let dry = expire(false).unwrap();
        assert_eq!(dry.len(), 1);
        assert!(Path::new(&item2.vault_path).exists());

        let applied = expire(true).unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].status, "expired_deleted");
        assert!(!Path::new(&item2.vault_path).exists());
        assert!(load().items.is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn detects_rclone_remotes() {
        assert!(is_rclone_remote("gdrive:hog-vault"));
        assert!(is_rclone_remote("s3:my-bucket/hog-vault"));
        assert!(!is_rclone_remote("/Users/alice/hog-vault"));
        assert!(!is_rclone_remote("./local:dir"));
    }
}
