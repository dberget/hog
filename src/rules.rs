//! Per-project and per-folder rules engine for hog.
//!
//! Global rules live in `$HOG_HOME/rules.json` (default `~/.local/share/hog/rules.json`).
//! Project-local rules can also live in `.hogrules.json` inside any folder;
//! they are automatically discovered and scoped to that folder.

use crate::history;
use crate::json::{self, Val};
use std::fs;
use std::path::{Path, PathBuf};

pub const PROJECT_RULES_FILE: &str = ".hogrules.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Keep,
    Clean,
    Ask,
    Ignore,
    Run,
}

impl Action {
    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Keep => "keep",
            Action::Clean => "clean",
            Action::Ask => "ask",
            Action::Ignore => "ignore",
            Action::Run => "run",
        }
    }
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "keep" | "protect" => Ok(Action::Keep),
            "clean" | "delete" | "rm" => Ok(Action::Clean),
            "ask" | "prompt" => Ok(Action::Ask),
            "ignore" | "hide" => Ok(Action::Ignore),
            "run" | "cmd" => Ok(Action::Run),
            other => Err(format!("unknown action '{other}' (expected: keep, clean, ask, ignore, run)")),
        }
    }
    /// Safety priority for tie-breaking at equal specificity: Keep always wins.
    fn tie_priority(&self) -> u8 {
        match self {
            Action::Keep => 5,
            Action::Ask => 4,
            Action::Ignore => 3,
            Action::Run => 2,
            Action::Clean => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub id: String,
    /// `"*"` for global, or canonicalized directory prefix.
    pub scope: String,
    /// Basename (e.g. `"target"`), relative subpath (e.g. `"web/out"`),
    /// glob (e.g. `"*.tif"`), or `"*"` to match the scope directory itself.
    pub pattern: String,
    pub action: Action,
    pub cmd: Option<String>,
    pub max_size: Option<u64>,
    pub max_age_days: Option<u64>,
    pub note: String,
    pub source: String,
    pub updated_at: u64,
}

impl Rule {
    pub fn to_val(&self) -> Val {
        Val::obj(vec![
            ("id", Val::Str(self.id.clone())),
            ("scope", Val::Str(self.scope.clone())),
            ("pattern", Val::Str(self.pattern.clone())),
            ("action", Val::Str(self.action.as_str().into())),
            ("cmd", match &self.cmd { Some(c) => Val::Str(c.clone()), None => Val::Null }),
            ("max_size", match self.max_size { Some(n) => Val::UInt(n), None => Val::Null }),
            ("max_age_days", match self.max_age_days { Some(n) => Val::UInt(n), None => Val::Null }),
            ("note", Val::Str(self.note.clone())),
            ("source", Val::Str(self.source.clone())),
            ("updated_at", Val::UInt(self.updated_at)),
        ])
    }

    pub fn from_val(v: &Val, default_scope: Option<&str>) -> Option<Self> {
        let id = v.get("id")?.as_str()?.to_string();
        let raw_scope = v.get("scope").and_then(|s| s.as_str());
        let scope = match (raw_scope, default_scope) {
            (Some(s), Some(def)) if s == "." || s.is_empty() => def.to_string(),
            (Some(s), _) => normalize_scope(s),
            (None, Some(def)) => def.to_string(),
            (None, None) => "*".to_string(),
        };
        let pattern = v.get("pattern")?.as_str()?.to_string();
        let action = Action::parse(v.get("action")?.as_str()?).ok()?;
        let cmd = v.get("cmd").and_then(|c| c.as_str()).map(|s| s.to_string());
        let max_size = v.get("max_size").and_then(|n| n.as_u64());
        let max_age_days = v.get("max_age_days").and_then(|n| n.as_u64());
        let note = v.get("note").and_then(|s| s.as_str()).unwrap_or("").to_string();
        let source = v.get("source").and_then(|s| s.as_str()).unwrap_or("user").to_string();
        let updated_at = v.get("updated_at").and_then(|n| n.as_u64()).unwrap_or(0);
        Some(Rule { id, scope, pattern, action, cmd, max_size, max_age_days, note, source, updated_at })
    }

    /// Concrete path this rule targets, if both scope and pattern are non-wildcard.
    pub fn concrete_path(&self) -> Option<String> {
        if self.scope == "*" { return None; }
        if self.pattern == "*" || self.pattern == "." {
            return Some(self.scope.clone());
        }
        if self.pattern.contains('*') || self.pattern.contains('?') {
            return None;
        }
        if self.pattern.contains('/') {
            let base = self.scope.trim_end_matches('/');
            return Some(format!("{base}/{}", self.pattern.trim_start_matches('/')));
        }
        None
    }
}

pub fn normalize_scope(scope: &str) -> String {
    let s = scope.trim();
    if s == "*" || s.is_empty() {
        return "*".to_string();
    }
    let expanded = if let Some(rest) = s.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(rest)
    } else if s == "~" {
        PathBuf::from(std::env::var("HOME").unwrap_or_default())
    } else {
        PathBuf::from(s)
    };
    let canon = fs::canonicalize(&expanded).unwrap_or(expanded);
    let out = canon.display().to_string();
    if out.len() > 1 { out.trim_end_matches('/').to_string() } else { out }
}

pub fn generate_id(scope: &str, pattern: &str) -> String {
    let scope_part = if scope == "*" {
        "global".to_string()
    } else {
        let comps: Vec<&str> = Path::new(scope)
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .filter(|s| *s != "/")
            .collect();
        if (pattern == "*" || pattern == ".") && comps.len() >= 2 {
            format!("{}-{}", comps[comps.len() - 2], comps[comps.len() - 1])
        } else {
            comps.last().copied().unwrap_or("root").to_string()
        }
    };
    let raw = if pattern == "*" || pattern == "." {
        scope_part
    } else {
        format!("{scope_part}--{pattern}")
    };
    let mut slug = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('-');
        }
    }
    while slug.contains("---") { slug = slug.replace("---", "--"); }
    slug.trim_matches('-').to_string()
}

fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); }
    format!("{:04x}", h & 0xffff)
}

pub fn global_rules_path() -> PathBuf {
    history::hog_home().join("rules.json")
}

pub fn load_file(path: &Path, default_scope: Option<&str>) -> Vec<Rule> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new(); };
    let Ok(val) = json::parse(&text) else { return Vec::new(); };
    let items = val.get("rules").and_then(|v| v.as_arr()).or_else(|| val.as_arr());
    let Some(items) = items else { return Vec::new(); };
    items.iter().filter_map(|v| Rule::from_val(v, default_scope)).collect()
}

pub fn save_file(path: &Path, rules: &[Rule]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let doc = Val::obj(vec![
        ("version", Val::UInt(1)),
        ("rules", Val::Arr(rules.iter().map(|r| r.to_val()).collect())),
    ]);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, doc.to_json_pretty())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_global() -> Vec<Rule> {
    load_file(&global_rules_path(), None)
}

/// Loads global rules plus any `.hogrules.json` files found along ancestor
/// directories of `paths` (and directly inside `paths`).
pub fn load_for_paths(paths: &[PathBuf]) -> Vec<Rule> {
    let mut rules = load_global();
    let mut seen_files: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for p in paths {
        let canon = fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        let mut cur: Option<&Path> = Some(canon.as_path());
        while let Some(dir) = cur {
            let candidate = dir.join(PROJECT_RULES_FILE);
            if candidate.is_file() && seen_files.insert(candidate.clone()) {
                let scope_str = dir.display().to_string();
                let mut proj = load_file(&candidate, Some(&scope_str));
                for r in &mut proj {
                    if r.source == "user" { r.source = "project".into(); }
                }
                rules.extend(proj);
            }
            cur = dir.parent();
        }
    }
    rules
}

/// Upsert a rule by `(scope, pattern)` or explicit `id`. If an auto-generated
/// ID collides with a *different* `(scope, pattern)`, disambiguate with a short
/// hash suffix instead of silently overwriting the other rule.
pub fn upsert(path: &Path, mut rule: Rule, explicit_id: bool) -> std::io::Result<Rule> {
    let mut rules = load_file(path, None);
    if let Some(existing) = rules.iter_mut().find(|r| {
        (r.scope == rule.scope && r.pattern == rule.pattern) || (explicit_id && r.id == rule.id)
    }) {
        *existing = rule.clone();
    } else {
        if rules.iter().any(|r| r.id == rule.id) {
            rule.id = format!("{}-{}", rule.id, short_hash(&format!("{}\0{}", rule.scope, rule.pattern)));
        }
        rules.push(rule.clone());
    }
    save_file(path, &rules)?;
    Ok(rule)
}

pub fn remove(path: &Path, id: &str) -> std::io::Result<bool> {
    let mut rules = load_file(path, None);
    let before = rules.len();
    rules.retain(|r| r.id != id);
    if rules.len() == before {
        return Ok(false);
    }
    save_file(path, &rules)?;
    Ok(true)
}

/// Simple glob matcher supporting `*` (any chars) and `?` (single char).
fn glob_match(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' { pi += 1; }
    pi == p.len()
}

/// Returns a specificity tuple if `rule` matches `abs_path`.
/// Higher tuple = more specific match.
fn match_specificity(rule: &Rule, abs_path: &str) -> Option<(usize, u8, usize, u8)> {
    let norm = if abs_path.len() > 1 { abs_path.trim_end_matches('/') } else { abs_path };
    let (scope_len, rel) = if rule.scope == "*" {
        (0usize, norm.trim_start_matches('/'))
    } else {
        let sc = rule.scope.trim_end_matches('/');
        if norm == sc {
            (sc.len(), "")
        } else if let Some(rest) = norm.strip_prefix(sc).and_then(|r| r.strip_prefix('/')) {
            (sc.len(), rest)
        } else {
            return None;
        }
    };

    let pat = rule.pattern.trim().trim_start_matches("./").trim_end_matches('/');
    let basename = Path::new(norm).file_name().and_then(|n| n.to_str()).unwrap_or("");

    let (pat_tier, pat_len) = if pat == "*" || pat == "." {
        // Matches the scope itself or anything under it (lowest pattern specificity).
        (1u8, 0usize)
    } else if pat.contains('/') {
        // Relative subpath match (or descendant of that subpath).
        if rel == pat || glob_match(pat, rel) {
            (4u8, pat.len())
        } else if !pat.contains('*') && !pat.contains('?') && rel.starts_with(&format!("{pat}/")) {
            // Inside a protected/ignored subpath (e.g. rule for `web/out/raw` covers `web/out/raw/foo`)
            (3u8, pat.len())
        } else {
            return None;
        }
    } else {
        // Basename or path-component match (e.g. `target`, `node_modules`, `*.tif`).
        let has_wild = pat.contains('*') || pat.contains('?');
        if glob_match(pat, basename) {
            (if has_wild { 2u8 } else { 3u8 }, pat.len())
        } else if !has_wild && rel.split('/').any(|seg| seg == pat) {
            // Descendant of a named folder (e.g. inside `node_modules/...`)
            (2u8, pat.len())
        } else {
            return None;
        }
    };

    Some((scope_len, pat_tier, pat_len, rule.action.tie_priority()))
}

/// Find the single highest-precedence rule matching `abs_path`.
pub fn match_best<'a>(rules: &'a [Rule], abs_path: &str) -> Option<&'a Rule> {
    rules
        .iter()
        .filter_map(|r| match_specificity(r, abs_path).map(|spec| (spec, r)))
        .max_by_key(|(spec, _)| *spec)
        .map(|(_, r)| r)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Protected,
    Ignored,
    ReadyToClean,
    BelowThreshold,
    NeedsDecision,
}

impl Decision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Decision::Protected => "protected",
            Decision::Ignored => "ignored",
            Decision::ReadyToClean => "ready_to_clean",
            Decision::BelowThreshold => "below_threshold",
            Decision::NeedsDecision => "needs_decision",
        }
    }
}

pub struct EvalResult<'a> {
    pub decision: Decision,
    pub rule: Option<&'a Rule>,
    pub reason: String,
}

pub fn evaluate<'a>(rules: &'a [Rule], abs_path: &str, size: u64, age_days: Option<u64>) -> EvalResult<'a> {
    let Some(rule) = match_best(rules, abs_path) else {
        return EvalResult {
            decision: Decision::NeedsDecision,
            rule: None,
            reason: "no rule matched".into(),
        };
    };
    match rule.action {
        Action::Keep => EvalResult {
            decision: Decision::Protected,
            rule: Some(rule),
            reason: if rule.note.is_empty() { format!("protected by rule '{}'", rule.id) } else { rule.note.clone() },
        },
        Action::Ignore => EvalResult {
            decision: Decision::Ignored,
            rule: Some(rule),
            reason: format!("ignored by rule '{}'", rule.id),
        },
        Action::Ask => EvalResult {
            decision: Decision::NeedsDecision,
            rule: Some(rule),
            reason: if rule.note.is_empty() { format!("rule '{}' requires confirmation", rule.id) } else { rule.note.clone() },
        },
        Action::Clean | Action::Run => {
            if let Some(max_sz) = rule.max_size {
                if size < max_sz {
                    return EvalResult {
                        decision: Decision::BelowThreshold,
                        rule: Some(rule),
                        reason: format!("size below threshold ({max_sz} bytes)"),
                    };
                }
            }
            if let Some(max_age) = rule.max_age_days {
                match age_days {
                    Some(age) if age < max_age => {
                        return EvalResult {
                            decision: Decision::BelowThreshold,
                            rule: Some(rule),
                            reason: format!("modified {age}d ago (threshold: {max_age}d)"),
                        };
                    }
                    None => {
                        return EvalResult {
                            decision: Decision::BelowThreshold,
                            rule: Some(rule),
                            reason: format!("age unknown (threshold: {max_age}d)"),
                        };
                    }
                    _ => {}
                }
            }
            EvalResult {
                decision: Decision::ReadyToClean,
                rule: Some(rule),
                reason: if rule.note.is_empty() { format!("matched rule '{}'", rule.id) } else { rule.note.clone() },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(id: &str, scope: &str, pattern: &str, action: Action) -> Rule {
        Rule {
            id: id.into(), scope: scope.into(), pattern: pattern.into(), action,
            cmd: None, max_size: None, max_age_days: None,
            note: String::new(), source: "agent".into(), updated_at: 100,
        }
    }

    #[test]
    fn specificity_and_keep_override() {
        let rules = vec![
            mk("global-out", "*", "out", Action::Clean),
            mk("proj-out", "/work/maps", "web/out", Action::Ask),
            mk("proj-raw", "/work/maps", "web/out/raw", Action::Keep),
        ];
        assert_eq!(match_best(&rules, "/work/other/out").unwrap().id, "global-out");
        assert_eq!(match_best(&rules, "/work/maps/web/out").unwrap().id, "proj-out");
        assert_eq!(match_best(&rules, "/work/maps/web/out/raw").unwrap().id, "proj-raw");
        assert_eq!(match_best(&rules, "/work/maps/web/out/raw/file.tif").unwrap().id, "proj-raw");
    }

    #[test]
    fn keep_wins_tie() {
        let rules = vec![
            mk("c", "/work/a", "target", Action::Clean),
            mk("k", "/work/a", "target", Action::Keep),
        ];
        assert_eq!(match_best(&rules, "/work/a/target").unwrap().action, Action::Keep);
    }

    #[test]
    fn thresholds() {
        let mut r = mk("clean-target", "*", "target", Action::Clean);
        r.max_size = Some(1 << 30);
        r.max_age_days = Some(7);
        let rules = vec![r];
        assert_eq!(evaluate(&rules, "/a/target", 500 << 20, Some(10)).decision, Decision::BelowThreshold);
        assert_eq!(evaluate(&rules, "/a/target", 2 << 30, Some(3)).decision, Decision::BelowThreshold);
        assert_eq!(evaluate(&rules, "/a/target", 2 << 30, Some(10)).decision, Decision::ReadyToClean);
    }

    #[test]
    fn upsert_disambiguates_same_leaf_different_scope() {
        let tmp = std::env::temp_dir().join(format!("hog-rules-test-{}.json", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let r1 = mk(&generate_id("/a/Chrome/Service Worker/CacheStorage", "*"), "/a/Chrome/Service Worker/CacheStorage", "*", Action::Clean);
        let r2 = mk(&generate_id("/a/Slack/Service Worker/CacheStorage", "*"), "/a/Slack/Service Worker/CacheStorage", "*", Action::Clean);
        let s1 = upsert(&tmp, r1, false).unwrap();
        let s2 = upsert(&tmp, r2, false).unwrap();
        assert_ne!(s1.id, s2.id);
        let loaded = load_file(&tmp, None);
        assert_eq!(loaded.len(), 2);
        let _ = fs::remove_file(&tmp);
    }
}
