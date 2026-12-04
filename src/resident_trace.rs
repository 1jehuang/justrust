//! Which resident-compiler tier each crate of a run landed in.
//!
//! `jr-cargo` appends one JSON line per resident request to
//! `JUSTRUST_CARGO_RESIDENT_TRACE`, including the compiler's `body_fastpath`
//! outcome. Every environment variable is part of the resident session key, so
//! the trace path must be constant per workspace: a per-run path would start a
//! fresh compiler for every build and never reuse the parked one. Each run
//! reads only the lines appended while it ran (Cargo's build lock keeps runs in
//! one workspace from interleaving).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const TRACE_ENV: &str = "JUSTRUST_CARGO_RESIDENT_TRACE";
/// Bigger trace files are truncated before a run starts.
const MAX_TRACE_BYTES: u64 = 4 << 20;

/// The trace file for `cwd`, inside the private resident directory.
pub fn path(resident_dir: &Path, cwd: &Path) -> PathBuf {
    let h = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
    let hex: String = h[..8].iter().map(|b| format!("{b:02x}")).collect();
    resident_dir.join(format!("trace-{hex}.jsonl"))
}

/// Where this run's lines begin. Truncates an oversized file first.
pub fn start(path: &Path) -> u64 {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > MAX_TRACE_BYTES => {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(path);
            0
        }
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// What the resident compiler did for one crate.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct CrateOutcome {
    #[serde(rename = "crate")]
    pub krate: String,
    /// `hit`, `cold`, `fallback` or `error`.
    pub tier: String,
    /// The compiler's own reason (`body-recheck-ok`, `non-body-edit`, ...).
    pub reason: String,
    pub secs: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct ResidentReport {
    /// Fast path answered from the parked compiler state.
    pub hits: usize,
    /// First request of a session: full compile, then parked.
    pub cold: usize,
    /// A parked session existed but the edit needed a full recompile.
    pub fallbacks: usize,
    /// Resident path refused or failed; Cargo ran the ordinary compiler.
    pub errors: usize,
    pub crates: Vec<CrateOutcome>,
}

pub fn classify(reason: Option<&str>) -> &'static str {
    match reason {
        Some("body-recheck-ok" | "body-relink-ok" | "unchanged" | "whitespace-or-comment") => "hit",
        // Errors found on the fast path are still answered from it.
        Some(r) if r.starts_with("body-") && r.ends_with("-error") && r != "body-relink-error" => {
            "hit"
        }
        Some("parked-initial") | None => "cold",
        Some(_) => "fallback",
    }
}

pub fn parse(text: &str) -> Option<ResidentReport> {
    let mut r = ResidentReport::default();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let krate = v["crate_name"].as_str().unwrap_or("?").to_owned();
        let secs = v["elapsed_ns"].as_f64().unwrap_or(0.0) / 1e9;
        let (tier, reason) = match v["event"].as_str() {
            Some("complete") => {
                let reason = v["result"]["body_fastpath"].as_str();
                (classify(reason), reason.unwrap_or("no-parked-session"))
            }
            Some("fallback" | "committed_error") => ("error", v["error"].as_str().unwrap_or("?")),
            _ => continue,
        };
        match tier {
            "hit" => r.hits += 1,
            "cold" => r.cold += 1,
            "fallback" => r.fallbacks += 1,
            _ => r.errors += 1,
        }
        r.crates.push(CrateOutcome {
            krate,
            tier: tier.to_owned(),
            reason: reason.chars().take(200).collect(),
            secs,
        });
    }
    (!r.crates.is_empty()).then_some(r)
}

/// Daemon markers that only the justrust process itself reads.
const DAEMON_MARKERS: &[&str] = &[
    "JUSTRUST_BUILDD_CHILD",
    "JUSTRUST_BUILDD_GUESS",
    "JUSTRUST_BUILDD_STAMP",
];

/// Make a prebuild's Cargo environment match the agent request it copies, so
/// both reach one resident session instead of two.
pub fn share_session_env(cmd: &mut std::process::Command) {
    for (k, v) in session_env_changes(|k| std::env::var(k).ok()) {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
}

fn session_env_changes(
    get: impl Fn(&str) -> Option<String>,
) -> Vec<(&'static str, Option<String>)> {
    let mut out: Vec<_> = DAEMON_MARKERS.iter().map(|k| (*k, None)).collect();
    // The daemon drops JCODE_SESSION_ID from a guess; the slot keeps it.
    if get("JCODE_SESSION_ID").is_none()
        && let Some(s) = get("JUSTRUST_SLOT_SESSION")
        && !s.is_empty()
        && !s.starts_with("sid-")
    {
        out.push(("JCODE_SESSION_ID", Some(s)));
    }
    out
}

/// The lines appended since `offset`.
/// The raw text appended since `offset` (bounded).
pub fn read_text_since(path: &Path, offset: u64) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let from = if len < offset { 0 } else { offset };
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut s = String::new();
    f.take(MAX_TRACE_BYTES).read_to_string(&mut s).ok()?;
    Some(s)
}

pub fn read_since(path: &Path, offset: u64) -> Option<ResidentReport> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let from = if len < offset { 0 } else { offset };
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut s = String::new();
    f.take(MAX_TRACE_BYTES).read_to_string(&mut s).ok()?;
    parse(&s)
}

impl ResidentReport {
    /// One line for `justrust show`.
    pub fn render(&self) -> String {
        let mut s = format!(
            "Resident compiler: {} fast-path hit, {} cold start, {} fallback, {} refused",
            self.hits, self.cold, self.fallbacks, self.errors
        );
        let mut notable: Vec<&CrateOutcome> =
            self.crates.iter().filter(|c| c.tier != "cold").collect();
        notable.sort_by(|a, b| b.secs.total_cmp(&a.secs));
        for c in notable.iter().take(5) {
            s.push_str(&format!(
                "\n  {:<28} {:<8} {:.2}s  {}",
                c.krate, c.tier, c.secs, c.reason
            ));
        }
        if self.cold > 0 {
            let secs: f64 = self
                .crates
                .iter()
                .filter(|c| c.tier == "cold")
                .map(|c| c.secs)
                .sum();
            s.push_str(&format!(
                "\n  {} crates started a resident session ({secs:.1}s summed)",
                self.cold
            ));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tiers_from_jr_cargo_trace() {
        // Shape of hosted trace lines, 2026-12-03 uv-resolver experiment.
        let text = r#"{"event":"complete","crate_name":"uv_resolver","elapsed_ns":2030000000,"result":{"id":1,"status":0,"body_fastpath":"parked-initial"}}
{"event":"complete","crate_name":"uv_resolver","elapsed_ns":140000000,"result":{"id":2,"status":0,"body_fastpath":"body-recheck-ok"}}
{"event":"complete","crate_name":"uv_resolver","elapsed_ns":900000000,"result":{"id":3,"status":0,"body_fastpath":"non-body-edit"}}
{"event":"complete","crate_name":"uv_resolver","elapsed_ns":100000000,"result":{"id":4,"status":1,"body_fastpath":"body-check-error"}}
{"event":"fallback","crate_name":"x","error":"unsupported argument"}
not json
{"event":"disabled"}"#;
        let r = parse(text).unwrap();
        assert_eq!((r.hits, r.cold, r.fallbacks, r.errors), (2, 1, 1, 1));
        assert_eq!(r.crates[2].reason, "non-body-edit");
        assert!((r.crates[1].secs - 0.14).abs() < 1e-9);
        let shown = r.render();
        assert!(shown.contains("2 fast-path hit"), "{shown}");
        assert!(shown.contains("non-body-edit"), "{shown}");
        assert!(parse("").is_none());
    }

    #[test]
    fn prebuild_env_matches_agent_request() {
        let guess = |k: &str| match k {
            "JUSTRUST_SLOT_SESSION" => Some("s1".to_owned()),
            "JUSTRUST_BUILDD_GUESS" => Some("1".to_owned()),
            _ => None,
        };
        let agent = |k: &str| match k {
            "JUSTRUST_SLOT_SESSION" | "JCODE_SESSION_ID" => Some("s1".to_owned()),
            _ => None,
        };
        let g = session_env_changes(guess);
        assert!(g.contains(&("JCODE_SESSION_ID", Some("s1".into()))));
        assert!(g.contains(&("JUSTRUST_BUILDD_GUESS", None)));
        assert!(
            !session_env_changes(agent)
                .iter()
                .any(|(k, _)| *k == "JCODE_SESSION_ID")
        );
    }

    #[test]
    fn path_is_stable_per_workspace_and_reads_only_new_lines() {
        let d = std::env::temp_dir().join(format!("jr-rtrace-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let a = path(&d, Path::new("/w/a"));
        assert_eq!(a, path(&d, Path::new("/w/a")));
        assert_ne!(a, path(&d, Path::new("/w/b")));
        std::fs::write(&a, "{\"event\":\"complete\",\"crate_name\":\"old\",\"result\":{\"body_fastpath\":\"parked-initial\"}}\n").unwrap();
        let off = start(&a);
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&a).unwrap();
        writeln!(f, "{{\"event\":\"complete\",\"crate_name\":\"new\",\"result\":{{\"body_fastpath\":\"body-recheck-ok\"}}}}").unwrap();
        let r = read_since(&a, off).unwrap();
        assert_eq!(r.crates.len(), 1);
        assert_eq!(r.crates[0].krate, "new");
        let _ = std::fs::remove_dir_all(&d);
    }
}
