//! Process memory & swap inspection (`hog mem`).
//!
//! On macOS, standard `ps` RSS hides swapped/compressed memory, so a process
//! eating 35 GB of compressed RAM/swap can look tiny in `ps`. We use `top`
//! memory footprint (`mem` + `cmprs`) + `sysctl vm.swapusage` on macOS, and
//! `/proc/meminfo` + `/proc/<pid>/status` (`VmRSS` + `VmSwap`) on Linux.

use std::collections::HashMap;
use std::process::Command;

#[derive(Debug, Clone, Default)]
pub struct SysMem {
    pub phys_used: u64,
    pub wired: u64,
    pub compressed: u64,
    pub phys_unused: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub swap_free: u64,
    pub load_1m: f64,
    pub procs_total: u64,
    pub procs_running: u64,
}

#[derive(Debug, Clone)]
pub struct ProcMem {
    pub pid: u32,
    pub name: String,
    pub mem_bytes: u64,
    pub cmprs_bytes: u64,
    pub elapsed: String,
    pub command: String,
}

#[derive(Debug, Clone)]
pub struct MemHint {
    pub kind: String,
    pub summary: String,
    pub cmd: Option<String>,
}

/// Parses human memory sizes emitted by macOS `top` / `sysctl` (e.g. `35G`, `2276M`, `40918.56M`, `512K`, `0B`).
pub fn parse_mem_token(s: &str) -> u64 {
    let s = s.trim().trim_end_matches('+').trim_end_matches('-');
    if s.is_empty() { return 0; }
    let s = s.strip_suffix('B').unwrap_or(s);
    let (num, mult) = match s.chars().last() {
        Some('K') | Some('k') => (&s[..s.len() - 1], 1024.0),
        Some('M') | Some('m') => (&s[..s.len() - 1], 1024.0 * 1024.0),
        Some('G') | Some('g') => (&s[..s.len() - 1], 1024.0 * 1024.0 * 1024.0),
        Some('T') | Some('t') => (&s[..s.len() - 1], 1024.0 * 1024.0 * 1024.0 * 1024.0),
        _ => (s, 1.0),
    };
    num.parse::<f64>().map(|v| (v.max(0.0) * mult) as u64).unwrap_or(0)
}

#[cfg(target_os = "macos")]
pub fn read_swap() -> (u64, u64, u64) {
    let Ok(out) = Command::new("sysctl").args(["-n", "vm.swapusage"]).output() else {
        return (0, 0, 0);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut total = 0;
    let mut used = 0;
    let mut free = 0;
    let parts: Vec<&str> = text.split_whitespace().collect();
    for i in 0..parts.len().saturating_sub(2) {
        if parts[i + 1] == "=" {
            let val = parse_mem_token(parts[i + 2]);
            match parts[i] {
                "total" => total = val,
                "used" => used = val,
                "free" => free = val,
                _ => {}
            }
        }
    }
    (total, used, free)
}

#[cfg(not(target_os = "macos"))]
pub fn read_swap() -> (u64, u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else { return (0, 0, 0); };
    let mut total = 0u64;
    let mut free = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("SwapTotal:") {
            total = rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) * 1024;
        } else if let Some(rest) = line.strip_prefix("SwapFree:") {
            free = rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) * 1024;
        }
    }
    (total, total.saturating_sub(free), free)
}

fn read_ps_details(pids: &[u32]) -> HashMap<u32, (String, String)> {
    let mut map = HashMap::new();
    if pids.is_empty() { return map; }
    let list = pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",");
    let Ok(out) = Command::new("ps")
        .args(["-p", &list, "-o", "pid=,etime=,command="])
        .output()
    else {
        return map;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let trimmed = line.trim_start();
        let mut parts = trimmed.splitn(3, char::is_whitespace);
        let Some(pid_s) = parts.next() else { continue; };
        let Ok(pid) = pid_s.parse::<u32>() else { continue; };
        let rest = parts.next().unwrap_or("").trim_start();
        let rest2 = parts.next().unwrap_or("").trim_start();
        // `splitn(3, is_whitespace)` may split on multiple spaces; re-split cleanly.
        let after_pid = trimmed[pid_s.len()..].trim_start();
        let (etime, cmd) = match after_pid.find(char::is_whitespace) {
            Some(idx) => (after_pid[..idx].to_string(), after_pid[idx..].trim_start().to_string()),
            None => (rest.to_string(), rest2.to_string()),
        };
        map.insert(pid, (etime, cmd));
    }
    map
}

#[cfg(target_os = "macos")]
pub fn snapshot(limit: usize) -> (SysMem, Vec<ProcMem>, Vec<MemHint>) {
    let mut sys = SysMem::default();
    let (st, su, sf) = read_swap();
    sys.swap_total = st;
    sys.swap_used = su;
    sys.swap_free = sf;

    let n_str = limit.max(25).to_string();
    let mut procs = Vec::new();
    if let Ok(out) = Command::new("top")
        .args(["-l", "1", "-o", "mem", "-n", &n_str, "-stats", "pid,mem,cmprs,command"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut in_table = false;
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with("Processes:") {
                let toks: Vec<&str> = l.split_whitespace().collect();
                for i in 0..toks.len().saturating_sub(1) {
                    if toks[i + 1].starts_with("total") {
                        sys.procs_total = toks[i].parse().unwrap_or(0);
                    } else if toks[i + 1].starts_with("running") {
                        sys.procs_running = toks[i].parse().unwrap_or(0);
                    }
                }
            } else if let Some(rest) = l.strip_prefix("Load Avg:") {
                sys.load_1m = rest.split(',').next().and_then(|v| v.trim().parse().ok()).unwrap_or(0.0);
            } else if let Some(rest) = l.strip_prefix("PhysMem:") {
                // e.g. "17G used (3755M wired, 11G compressor), 159M unused."
                let cleaned = rest.replace(['(', ')', ',', '.'], " ");
                let toks: Vec<&str> = cleaned.split_whitespace().collect();
                for i in 0..toks.len().saturating_sub(1) {
                    match toks[i + 1] {
                        "used" => sys.phys_used = parse_mem_token(&toks[i]),
                        "wired" => sys.wired = parse_mem_token(&toks[i]),
                        "compressor" => sys.compressed = parse_mem_token(&toks[i]),
                        "unused" => sys.phys_unused = parse_mem_token(&toks[i]),
                        _ => {}
                    }
                }
            } else if l.starts_with("PID") && l.contains("MEM") {
                in_table = true;
            } else if in_table && !l.is_empty() {
                let mut parts = l.split_whitespace();
                let Some(pid_s) = parts.next() else { continue; };
                let Ok(pid) = pid_s.parse::<u32>() else { continue; };
                let Some(mem_s) = parts.next() else { continue; };
                let Some(cmprs_s) = parts.next() else { continue; };
                let name = parts.collect::<Vec<_>>().join(" ");
                procs.push(ProcMem {
                    pid,
                    name,
                    mem_bytes: parse_mem_token(mem_s),
                    cmprs_bytes: parse_mem_token(cmprs_s),
                    elapsed: String::new(),
                    command: String::new(),
                });
            }
        }
    }

    let pids: Vec<u32> = procs.iter().map(|p| p.pid).collect();
    let details = read_ps_details(&pids);
    for p in &mut procs {
        if let Some((et, cmd)) = details.get(&p.pid) {
            p.elapsed = et.clone();
            p.command = cmd.clone();
        }
    }

    let hints = build_hints(&sys, &procs);
    (sys, procs, hints)
}

#[cfg(not(target_os = "macos"))]
pub fn snapshot(limit: usize) -> (SysMem, Vec<ProcMem>, Vec<MemHint>) {
    let mut sys = SysMem::default();
    let (st, su, sf) = read_swap();
    sys.swap_total = st;
    sys.swap_used = su;
    sys.swap_free = sf;

    let mut procs = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let Some(pid) = fname.to_str().and_then(|s| s.parse::<u32>().ok()) else { continue; };
            sys.procs_total += 1;
            let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else { continue; };
            let mut name = String::new();
            let mut rss = 0u64;
            let mut swap = 0u64;
            for line in status.lines() {
                if let Some(v) = line.strip_prefix("Name:") { name = v.trim().to_string(); }
                else if let Some(v) = line.strip_prefix("VmRSS:") {
                    rss = v.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) * 1024;
                } else if let Some(v) = line.strip_prefix("VmSwap:") {
                    swap = v.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) * 1024;
                }
            }
            if rss + swap > 0 {
                procs.push(ProcMem {
                    pid, name, mem_bytes: rss + swap, cmprs_bytes: swap,
                    elapsed: String::new(), command: String::new(),
                });
            }
        }
    }
    procs.sort_by(|a, b| b.mem_bytes.cmp(&a.mem_bytes));
    procs.truncate(limit.max(25));
    let pids: Vec<u32> = procs.iter().map(|p| p.pid).collect();
    let details = read_ps_details(&pids);
    for p in &mut procs {
        if let Some((et, cmd)) = details.get(&p.pid) {
            p.elapsed = et.clone();
            p.command = cmd.clone();
        }
    }
    let hints = build_hints(&sys, &procs);
    (sys, procs, hints)
}

fn build_hints(sys: &SysMem, procs: &[ProcMem]) -> Vec<MemHint> {
    let mut hints = Vec::new();

    // 1. High swap pressure
    if sys.swap_used >= 8u64 << 30 {
        hints.push(MemHint {
            kind: "high-swap".into(),
            summary: format!("Heavy swap usage ({:.1} GB used) — system may be thrashing", sys.swap_used as f64 / (1u64 << 30) as f64),
            cmd: None,
        });
    }

    // 2. Booted iOS Simulator check on macOS
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("ps").args(["-axo", "comm"]).output() {
            let sim_count = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| l.contains("CoreSimulator/Profiles/Runtimes") || l.contains(".simruntime"))
                .count();
            if sim_count >= 10 {
                hints.push(MemHint {
                    kind: "ios-simulator".into(),
                    summary: format!("Booted iOS Simulator running ({sim_count} background processes)"),
                    cmd: Some("xcrun simctl shutdown all".into()),
                });
            }
        }
    }

    // 3. Stale dev servers / Gradle daemons (> 1 day old and > 500M)
    for p in procs {
        if p.mem_bytes >= 4u64 << 30 {
            hints.push(MemHint {
                kind: "huge-process".into(),
                summary: format!("PID {} ({}) is using {:.1} GB footprint", p.pid, p.name, p.mem_bytes as f64 / (1u64 << 30) as f64),
                cmd: Some(format!("kill {}", p.pid)),
            });
        } else if p.mem_bytes >= 500u64 << 20 && p.elapsed.contains('-') {
            let lower = p.command.to_ascii_lowercase();
            if lower.contains("next-server") || lower.contains("vite") || lower.contains("webpack") || lower.contains("gradle") {
                hints.push(MemHint {
                    kind: "stale-dev-server".into(),
                    summary: format!("Stale dev process PID {} ({}, up {}) using {:.1} GB", p.pid, p.name, p.elapsed, p.mem_bytes as f64 / (1u64 << 30) as f64),
                    cmd: Some(format!("kill {}", p.pid)),
                });
            }
        }
    }

    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mem_tokens() {
        assert_eq!(parse_mem_token("35G"), 35 * (1u64 << 30));
        assert_eq!(parse_mem_token("2276M+"), 2276 * (1u64 << 20));
        assert_eq!(parse_mem_token("512K"), 512 * 1024);
        assert_eq!(parse_mem_token("0B"), 0);
    }
}
