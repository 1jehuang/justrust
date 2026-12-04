//! TLA+ model checking (`justrust verify --tla SPEC.tla ...`).
//!
//! Routed exactly like Kani verify (hosted by default, no silent local
//! fallback). The machine that runs TLC installs a pinned Temurin JRE and
//! tla2tools.jar v1.8.0 (both sha256-checked) on first use, sizes `-workers`
//! and `-Xmx` to the memory it may use (capped at the hosted slot's 29 GiB),
//! and prints a compact verdict instead of TLC's full log.

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

pub const HELP: &str = "\
TLA+ model checking with TLC (tla2tools v1.8.0), compact verdict output.

Usage: justrust verify [--local[=WHY]|--remote] --tla SPEC.tla [-config CFG] [TLC ARGS...]

Runs on hosted builds by default; --local runs on this machine. Paths are
relative to the current directory (the workspace is synced to hosted).
Other arguments go to tlc2.TLC (-deadlock, -depth, -dump, ...).

Unless given, -workers is the CPU count and the JVM memory budget is 75% of
the usable memory, capped at 29 GiB (the hosted slot limit): a third is heap
(-Xmx), two thirds direct memory for TLC's off-heap fingerprint set (the
JVM's default direct limit equals -Xmx, which doubled the footprint and got
large models OOM-killed). Override with
-workers N, JUSTRUST_TLC_HEAP_MB, or JUSTRUST_TLC_WORKERS. A pinned JRE and
tla2tools.jar are installed (sha256-checked) on the running machine if
missing. The full TLC log is saved and its path printed.

Exit: 0 no error found, 1 invariant/property violation, deadlock or TLC
error, 137 TLC was killed (likely out of memory).
";

const JAR_URL: &str = "https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar";
const JAR_SHA256: &str = "05d7411488abe0abaa2a9f6c8cbb2a1cfa5003e25775b3b8e4c80999bb32f63e";
const JRE_URL: &str = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jre_x64_linux_hotspot_21.0.13.1_2.tar.gz";
const JRE_SHA256: &str = "18f44fab9065217f3ba61d0eef8a7b5f3c3713aa7293001b0d4ac10ede3850f0";
const JRE_DIR: &str = "jre-21.0.13.1_2";
/// Hosted pool slot memory cap.
const SLOT_CAP_MB: u64 = 29 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TlcSummary {
    pub generated: Option<u64>,
    pub distinct: Option<u64>,
    pub left: Option<u64>,
    pub depth: Option<u64>,
    pub completed: bool,
    /// The first `Error:` line naming the violation (invariant, deadlock, ...).
    pub violation: Option<String>,
    /// Other `Error:` lines (parse/semantic errors etc.) when no violation.
    pub errors: Vec<String>,
    /// Trace: (state number, action header) per state.
    pub trace: Vec<(u64, String)>,
    /// Variable lines of the last trace state.
    pub last_state: Vec<String>,
}

fn num(s: &str) -> Option<u64> {
    s.replace(',', "").parse().ok()
}

pub fn parse_tlc_output(out: &str) -> TlcSummary {
    let mut s = TlcSummary::default();
    let mut in_state = false;
    for raw in out.lines() {
        // TLC -tool mode prefixes lines with "@!@!@" markers; ignore them.
        let line = raw.trim_end();
        if line.starts_with("@!@!@") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Error: ") {
            let lower = rest.to_ascii_lowercase();
            if s.violation.is_none()
                && (lower.contains("is violated")
                    || lower.contains("deadlock reached")
                    || lower.contains("were violated")
                    || lower.contains("assumption")
                    || lower.contains("action property"))
            {
                s.violation = Some(rest.trim().to_string());
            } else if !lower.starts_with("the behavior up to this point")
                && !lower.starts_with("the following behavior")
            {
                s.errors.push(rest.trim().to_string());
            }
            in_state = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("State ")
            && let Some((n, head)) = rest.split_once(':')
            && let Ok(n) = n.trim().parse::<u64>()
        {
            s.trace.push((n, head.trim().to_string()));
            s.last_state.clear();
            in_state = true;
            continue;
        }
        if in_state {
            // A state block runs until the blank line after it.
            if !line.trim().is_empty() {
                s.last_state.push(line.to_string());
                continue;
            }
            in_state = false;
            continue;
        }
        if line.contains("Model checking completed") {
            s.completed = true;
        }
        if let Some(i) = line.find(" states generated") {
            // "N states generated, M distinct states found, K states left on queue."
            // or "N states generated (R s/min), M distinct states found (...)"
            s.generated = num(line[..i].rsplit(' ').next().unwrap_or(""));
            if let Some(j) = line.find(" distinct states found") {
                let pre = &line[..j];
                s.distinct = num(pre.rsplit(' ').next().unwrap_or(""));
            }
            if let Some(j) = line.find(" states left on queue") {
                let pre = &line[..j];
                s.left = num(pre.rsplit(' ').next().unwrap_or(""));
            }
        }
        if let Some(rest) = line
            .split("depth of the complete state graph search is ")
            .nth(1)
        {
            s.depth = num(rest.trim_end_matches('.').trim());
        }
    }
    if s.violation.is_some() && s.trace.is_empty() {
        s.last_state.clear();
    }
    s
}

#[derive(Debug, PartialEq, Eq)]
pub enum TlcVerdict {
    Ok,
    Violation,
    Killed,
    Error,
}

pub fn verdict(code: Option<i32>, signal: Option<i32>, s: &TlcSummary) -> TlcVerdict {
    if s.violation.is_some() {
        TlcVerdict::Violation
    } else if signal.is_some() || code == Some(137) || code == Some(143) {
        TlcVerdict::Killed
    } else if code == Some(0) && s.completed && s.errors.is_empty() {
        TlcVerdict::Ok
    } else {
        TlcVerdict::Error
    }
}

/// JVM heap in MiB: 75% of usable memory, capped at the slot limit, min 512.
pub fn heap_mb(usable_mb: u64) -> u64 {
    (usable_mb.min(SLOT_CAP_MB) * 3 / 4).max(512)
}

/// Split `--tla SPEC` out of the args; returns (spec, rest).
pub fn take_spec(args: Vec<String>) -> Result<(String, Vec<String>)> {
    let mut spec = None;
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "--tla" {
            spec = it.next();
        } else if let Some(v) = a.strip_prefix("--tla=") {
            spec = Some(v.to_string());
        } else if a != "--" {
            rest.push(a);
        }
    }
    let spec = spec
        .filter(|s| !s.starts_with('-'))
        .context("--tla needs a spec file: justrust verify --tla SPEC.tla [-config CFG]")?;
    Ok((spec, rest))
}

/// TLC args with defaults added: -workers, -metadir (temp), -cleanup.
pub fn tlc_args(spec: &str, mut rest: Vec<String>, workers: usize, metadir: &str) -> Vec<String> {
    let has = |r: &[String], f: &str| r.iter().any(|a| a == f);
    let mut out = Vec::new();
    if !has(&rest, "-workers") {
        out.extend(["-workers".to_string(), workers.to_string()]);
    }
    if !has(&rest, "-metadir") {
        out.extend(["-metadir".to_string(), metadir.to_string()]);
    }
    if !has(&rest, "-cleanup") {
        out.push("-cleanup".to_string());
    }
    out.append(&mut rest);
    out.push(spec.to_string());
    out
}

fn tool_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("justrust-tla")
}

/// Install the pinned JRE and tla2tools.jar, serialized by a lock file.
fn install(dir: &std::path::Path) -> Result<(PathBuf, PathBuf)> {
    let java = dir.join(JRE_DIR).join("bin/java");
    let jar = dir.join("tla2tools-v1.8.0.jar");
    if java.exists() && jar.exists() {
        return Ok((java, jar));
    }
    eprintln!(
        "justrust verify: installing a JRE and tla2tools.jar v1.8.0 on this machine (one time)"
    );
    std::fs::create_dir_all(dir)?;
    let q = |p: &std::path::Path| crate::remote_build::shell_quote(&p.display().to_string());
    let script = format!(
        "set -e; cd {d}; exec 9>.install.lock; flock 9; \
         if [ ! -s {jarn} ]; then curl -fsSL --retry 3 -o jar.tmp {ju}; \
           echo '{js}  jar.tmp' | sha256sum -c - >&2; mv jar.tmp {jarn}; fi; \
         if [ ! -x {jre}/bin/java ]; then curl -fsSL --retry 3 -o jre.tgz {ru}; \
           echo '{rs}  jre.tgz' | sha256sum -c - >&2; rm -rf jre.tmp; mkdir jre.tmp; \
           tar -xzf jre.tgz -C jre.tmp --strip-components=1; rm -f jre.tgz; \
           rm -rf {jre}; mv jre.tmp {jre}; fi",
        d = q(dir),
        jarn = "tla2tools-v1.8.0.jar",
        ju = JAR_URL,
        js = JAR_SHA256,
        ru = JRE_URL,
        rs = JRE_SHA256,
        jre = JRE_DIR,
    );
    let ok = Command::new("sh")
        .arg("-c")
        .arg(script)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    anyhow::ensure!(
        ok && java.exists() && jar.exists(),
        "failed to install the JRE / tla2tools.jar into {}",
        dir.display()
    );
    Ok((java, jar))
}

/// On a hosted agent, stop TLC a minute before the hosted run cap
/// (`JUSTRUST_REMOTE_MAX_RUN_SECS`, default 30 min) so the client still gets
/// a verdict with the progress reached instead of a bare kill.
fn run_deadline() -> Option<std::time::Duration> {
    std::env::var_os(crate::route::ON_AGENT)?;
    let cap = std::env::var("JUSTRUST_REMOTE_MAX_RUN_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(30 * 60);
    Some(std::time::Duration::from_secs(
        cap.saturating_sub(90).max(30),
    ))
}

fn fmt_n(n: Option<u64>) -> String {
    n.map_or("?".into(), |n| n.to_string())
}

pub fn run_local(args: Vec<String>) -> Result<i32> {
    let (spec, rest) = take_spec(args)?;
    anyhow::ensure!(
        std::path::Path::new(&spec).exists(),
        "spec not found: {spec} (cwd {})",
        std::env::current_dir()?.display()
    );
    let dir = tool_dir();
    let (java, jar) = install(&dir)?;
    let workers = std::env::var("JUSTRUST_TLC_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    let heap = std::env::var("JUSTRUST_TLC_HEAP_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| heap_mb(crate::verify::mem_usable_mb().unwrap_or(4096)));
    let meta = std::env::temp_dir().join(format!(
        "justrust-tlc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let targs = tlc_args(&spec, rest, workers, &meta.display().to_string());
    let log = dir.join("last.log");
    let start = Instant::now();
    eprintln!(
        "justrust verify: tlc {} (JVM budget {heap} MiB)",
        targs.join(" ")
    );
    std::fs::create_dir_all(&dir)?;
    let logf = std::fs::File::create(&log)?;
    let child = Command::new(&java)
        .arg("-XX:+UseParallelGC")
        .arg(format!("-Xmx{}m", heap / 3))
        .arg(format!("-XX:MaxDirectMemorySize={}m", heap - heap / 3))
        .arg("-cp")
        .arg(&jar)
        .arg("tlc2.TLC")
        .args(&targs)
        .stdout(logf.try_clone()?)
        .stderr(logf)
        .spawn()
        .context("failed to run java");
    let deadline = run_deadline();
    let mut timed_out = false;
    let status = child.and_then(|mut c| {
        loop {
            if let Some(st) = c.try_wait()? {
                break Ok(st);
            }
            if deadline.is_some_and(|d| start.elapsed() >= d) {
                timed_out = true;
                let _ = c.kill();
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    });
    let _ = std::fs::remove_dir_all(&meta);
    let status = status?;
    let elapsed = start.elapsed().as_secs_f64();
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let s = parse_tlc_output(&text);
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let stats = format!(
        "{} states generated, {} distinct, depth {}",
        fmt_n(s.generated),
        fmt_n(s.distinct),
        fmt_n(s.depth.or(s.trace.last().map(|t| t.0)))
    );
    let tail = || {
        let lines: Vec<&str> = text.lines().rev().take(20).collect();
        for l in lines.into_iter().rev() {
            eprintln!("  | {l}");
        }
    };
    match verdict(status.code(), signal, &s) {
        TlcVerdict::Ok => {
            println!(
                "justrust verify: ok: {spec}: no error, {stats}, in {elapsed:.1}s (workers {workers}, JVM budget {heap} MiB)"
            );
            Ok(0)
        }
        TlcVerdict::Violation => {
            let v = s.violation.as_deref().unwrap_or("");
            eprintln!("  trace ({} states):", s.trace.len());
            let n = s.trace.len();
            for (i, (k, head)) in s.trace.iter().enumerate() {
                if n > 24 && i == 10 {
                    eprintln!("    ... {} states ...", n - 20);
                }
                if n > 24 && (10..n - 10).contains(&i) {
                    continue;
                }
                eprintln!("    {k}: {head}");
            }
            if !s.last_state.is_empty() {
                eprintln!("  final state:");
                for l in s.last_state.iter().take(40) {
                    eprintln!("    {l}");
                }
                if s.last_state.len() > 40 {
                    eprintln!("    ... {} more lines", s.last_state.len() - 40);
                }
            }
            eprintln!(
                "justrust verify: VIOLATION: {spec}: {v}; {stats}, in {elapsed:.1}s. Full log: {}",
                log.display()
            );
            Ok(1)
        }
        TlcVerdict::Killed => {
            tail();
            eprintln!(
                "justrust verify: KILLED: {spec}: TLC {}{} after {elapsed:.1}s ({stats}, JVM budget {heap} MiB). Likely out of memory: lower JUSTRUST_TLC_HEAP_MB or the model size",
                if timed_out {
                    "stopped at the hosted run time cap"
                } else {
                    "died"
                },
                signal.map_or(String::new(), |s| format!(" with signal {s}"))
            );
            Ok(137)
        }
        TlcVerdict::Error => {
            for e in &s.errors {
                eprintln!("  Error: {e}");
            }
            tail();
            eprintln!(
                "justrust verify: ERROR: {spec}: TLC failed before a verdict (exit {}) in {elapsed:.1}s. Full log: {}",
                status.code().unwrap_or(-1),
                log.display()
            );
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = "TLC2 Version 2.18 of Day Month 20?? (rev: unknown)
Running breadth-first search Model-Checking with fp 60 and seed 1 with 8 workers
Model checking completed. No error has been found.
  Estimates of the probability that TLC did not check all reachable states
2,345 states generated, 1,234 distinct states found, 0 states left on queue.
The depth of the complete state graph search is 17.
Finished in 03s at (2026-12-03 17:00:00)
";

    const BAD: &str = "Error: Invariant NoStaleTlb is violated.
Error: The behavior up to this point is:
State 1: <Initial predicate>
/\\ tlb = (c1 :> {})
/\\ pc = \"idle\"

State 2: <Map line 40, col 5 to line 44, col 30 of module TlbShootdown>
/\\ tlb = (c1 :> {p1})
/\\ pc = [a |-> 1,
         b |-> 2]

120 states generated, 77 distinct states found, 3 states left on queue.
Finished in 01s at (2026-12-03 17:00:00)
";

    #[test]
    fn parses_clean_run() {
        let s = parse_tlc_output(OK);
        assert!(s.completed);
        assert_eq!(s.generated, Some(2345));
        assert_eq!(s.distinct, Some(1234));
        assert_eq!(s.left, Some(0));
        assert_eq!(s.depth, Some(17));
        assert_eq!(verdict(Some(0), None, &s), TlcVerdict::Ok);
    }

    #[test]
    fn parses_violation_and_trace() {
        let s = parse_tlc_output(BAD);
        assert_eq!(
            s.violation.as_deref(),
            Some("Invariant NoStaleTlb is violated.")
        );
        assert!(s.errors.is_empty());
        assert_eq!(s.trace.len(), 2);
        assert_eq!(s.trace[1].0, 2);
        assert!(s.trace[1].1.starts_with("<Map line 40"));
        assert_eq!(s.last_state.len(), 3);
        assert_eq!(s.generated, Some(120));
        assert_eq!(s.distinct, Some(77));
        assert_eq!(verdict(Some(12), None, &s), TlcVerdict::Violation);
    }

    #[test]
    fn deadlock_is_a_violation_and_kill_is_not() {
        let s = parse_tlc_output(
            "Error: Deadlock reached.\nState 1: <Initial predicate>\nx = 1\n\nDone\n",
        );
        assert_eq!(s.last_state, ["x = 1"]);
        assert_eq!(verdict(Some(11), None, &s), TlcVerdict::Violation);
        let k = parse_tlc_output(
            "Progress(3) at ...: 10 states generated (5 s/min), 9 distinct states found (0 ds/min), 1 states left on queue.\n",
        );
        assert_eq!(k.generated, Some(10));
        assert_eq!(k.distinct, Some(9));
        assert_eq!(verdict(None, Some(9), &k), TlcVerdict::Killed);
        assert_eq!(verdict(Some(137), None, &k), TlcVerdict::Killed);
    }

    #[test]
    fn parse_error_is_an_error() {
        let s = parse_tlc_output(
            "***Parse Error***\nError: Fatal errors while parsing TLA+ spec in file X\n",
        );
        assert_eq!(verdict(Some(150), None, &s), TlcVerdict::Error);
    }

    #[test]
    fn heap_is_capped_by_slot() {
        assert_eq!(heap_mb(64 * 1024), 29 * 1024 * 3 / 4);
        assert_eq!(heap_mb(8 * 1024), 6 * 1024);
        assert_eq!(heap_mb(100), 512);
    }

    #[test]
    fn args_get_defaults_unless_given() {
        let (spec, rest) = take_spec(
            ["--tla", "docs/tla/A.tla", "-config", "c.cfg", "-deadlock"]
                .map(String::from)
                .to_vec(),
        )
        .unwrap();
        assert_eq!(spec, "docs/tla/A.tla");
        let a = tlc_args(&spec, rest, 8, "/tmp/m");
        assert_eq!(
            a,
            [
                "-workers",
                "8",
                "-metadir",
                "/tmp/m",
                "-cleanup",
                "-config",
                "c.cfg",
                "-deadlock",
                "docs/tla/A.tla"
            ]
        );
        let a = tlc_args("S.tla", vec!["-workers".into(), "2".into()], 8, "/m");
        assert_eq!(a.iter().filter(|x| *x == "-workers").count(), 1);
        assert!(take_spec(vec!["--tla".into()]).is_err());
    }
}
