//! Native Kani formal verification subcommand (`justrust verify`).
//!
//! Runs `cargo kani` with pass-through arguments (`-p`, `--harness`, etc.).
//! Like check/test it runs on hosted by default: CBMC can use tens of GiB per
//! harness and will OOM-kill a laptop. `--local` runs here instead. The
//! machine that runs Kani installs it if missing, caps `--jobs` by available
//! memory, and the report separates proof failures from harnesses that were
//! killed (OOM / signal) before CBMC reached a verdict.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::Command;
use std::time::Instant;

pub const HELP: &str = "\
Formal verification with Kani (`cargo kani`), compact verdict output.

Usage: justrust verify [--local[=WHY]|--remote] [CARGO KANI ARGS...]
       justrust verify [--local|--remote] --tla SPEC.tla [-config CFG] [TLC ARGS...]

--tla runs the TLA+ model checker (TLC, tla2tools v1.8.0) instead of Kani;
see `justrust verify --tla --help`.

Runs on hosted builds by default (like check/test); --local runs on this
machine. All other arguments go to `cargo kani` (-p, --lib, --harness,
--output-format, -j/--jobs, ...).

The job count is capped so that jobs * JUSTRUST_KANI_HARNESS_GB (default 6)
fits in MemAvailable (--harness-gb N overrides it and is forwarded to hosted). KANI_JOBS sets the requested count when no -j/--jobs is
given. Kani and CBMC are installed on the running machine if missing.

Exit: 0 all harnesses verified, 1 proof failure, 137 a harness or Kani was
killed (likely out of memory) with no proof failure, 127 Kani not installed.
";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct KaniSummary {
    pub passed: usize,
    pub failed: usize,
    pub total: usize,
    pub failed_lines: Vec<String>,
    /// Harnesses (or bare lines) whose solver was killed rather than refuted.
    pub killed_lines: Vec<String>,
}

fn is_kill_line(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("signal: 9")
        || l.contains("sigkill")
        || l.contains("out of memory")
        || l.contains("bad_alloc")
        || l.contains("cannot allocate memory")
        || l.contains("memory exhausted")
        || l.contains("oom")
            && (l.contains("kill") || l.contains("oom-kill") || l.contains("oom_kill"))
        || l == "killed"
        || l.ends_with(" killed")
}

/// Parse `cargo kani` stdout/stderr into a structured verification summary.
pub fn parse_kani_output(output: &str) -> KaniSummary {
    let mut summary = KaniSummary::default();
    let mut current_harness: Option<String> = None;
    let mut final_line: Option<(usize, usize, usize)> = None;

    for raw in output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("Checking harness ") {
            current_harness = Some(rest.trim_end_matches("...").to_string());
        } else if line.contains("VERIFICATION:- SUCCESSFUL") {
            summary.passed += 1;
            summary.total += 1;
        } else if line.contains("VERIFICATION:- FAILED") {
            summary.failed += 1;
            summary.total += 1;
            if let Some(ref h) = current_harness {
                summary.failed_lines.push(format!("FAIL harness {h}"));
            }
        } else if let Some(h) = line.strip_prefix("Verification failed for - ") {
            let entry = format!("FAIL harness {}", h.trim());
            if !summary.failed_lines.contains(&entry) {
                summary.failed_lines.push(entry);
            }
        } else if let Some(rest) = line.strip_prefix("Complete - ") {
            final_line = parse_complete(rest);
        } else if line.starts_with("Failed Checks:")
            || line.starts_with("** ") && line.contains("FAILED")
            || line.starts_with("Status: FAILURE")
        {
            summary.failed_lines.push(line.to_string());
        } else if is_kill_line(line) {
            summary.killed_lines.push(match current_harness {
                Some(ref h) if !line.contains(h.as_str()) => format!("{line} (harness {h})"),
                _ => line.to_string(),
            });
        }
    }
    if let Some((ok, fail, total)) = final_line {
        summary.passed = summary.passed.max(ok);
        summary.failed = summary.failed.max(fail);
        summary.total = summary.total.max(total);
    }
    // A harness Kani reports as failed whose only evidence is a kill is an
    // infrastructure failure, not a refuted property.
    let refuted = summary.failed_lines.iter().any(|l| {
        l.starts_with("Failed Checks:") || l.starts_with("Status: FAILURE") || l.starts_with("** ")
    });
    if !summary.killed_lines.is_empty() && !refuted {
        summary
            .failed_lines
            .retain(|l| !l.starts_with("FAIL harness"));
    }
    summary
}

/// `N successfully verified harnesses, M failures, T total.`
fn parse_complete(rest: &str) -> Option<(usize, usize, usize)> {
    let nums: Vec<usize> = rest
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect();
    match nums.as_slice() {
        [a, b, c, ..] => Some((*a, *b, *c)),
        _ => None,
    }
}

/// What a finished `cargo kani` run means.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Verified,
    ProofFailure,
    Killed,
    Error,
}

pub fn verdict(success: bool, signal: Option<i32>, s: &KaniSummary) -> Verdict {
    if success {
        Verdict::Verified
    } else if !s.failed_lines.is_empty() {
        Verdict::ProofFailure
    } else if signal.is_some() || !s.killed_lines.is_empty() {
        Verdict::Killed
    } else if s.failed > 0 {
        Verdict::ProofFailure
    } else {
        Verdict::Error
    }
}

/// Jobs that fit: `requested` capped by `avail_gib / per_job_gib` (min 1).
pub fn memory_jobs(requested: usize, avail_gib: u64, per_job_gib: u64) -> usize {
    let fit = (avail_gib / per_job_gib.max(1)).max(1) as usize;
    requested.max(1).min(fit)
}

/// Memory a new harness can use, in GiB: `MemAvailable`, plus what a hosted
/// balloon holds of installed memory (an idle slot deflates on demand),
/// capped by the tightest cgroup `memory.max - memory.current` above us.
/// On a hosted pool slot the VM's installed memory is the tenant limit.
fn mem_available_gib() -> Option<u64> {
    mem_usable_mb().map(|mb| mb / 1024)
}

/// [`usable_mb`] for this machine, in MiB.
pub(crate) fn mem_usable_mb() -> Option<u64> {
    let m = crate::procfs::meminfo()?;
    let installed = crate::procfs::installed_mb().unwrap_or(m.total_mb);
    Some(usable_mb(
        m.total_mb,
        m.available_mb,
        installed,
        crate::procfs::cgroup_headroom_mb(),
    ))
}

/// Memory one-shot job sizing may plan for. On hosted pool slots an idle
/// slot's balloon is inflated (`installed - MemTotal`) and the host deflates
/// it within ~0.1 s of the slot using CPU, so verify counts it; the live
/// admission governor (memgov) only ever admits what MemAvailable shows now.
/// A cgroup cap below the VM always wins.
pub fn usable_mb(total: u64, available: u64, installed: u64, cgroup: Option<u64>) -> u64 {
    let vm = available.saturating_add(installed.saturating_sub(total));
    cgroup.map_or(vm, |c| vm.min(c))
}

/// Smallest `memory.max - memory.current` from our cgroup v2 up to the root.
pub fn cgroup_headroom_mb_from(
    proc_cgroup: &str,
    read: &dyn Fn(&str) -> Option<String>,
) -> Option<u64> {
    let rel = proc_cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    let mut dir = format!("/sys/fs/cgroup{}", rel.trim_end_matches('/'));
    let mut best: Option<u64> = None;
    loop {
        let max = read(&format!("{dir}/memory.max")).and_then(|s| s.trim().parse::<u64>().ok());
        if let Some(max) = max {
            let cur = read(&format!("{dir}/memory.current"))
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let room = max.saturating_sub(cur) >> 20;
            best = Some(best.map_or(room, |b| b.min(room)));
        }
        if dir == "/sys/fs/cgroup" {
            break;
        }
        match dir.rfind('/') {
            Some(i) if i >= "/sys/fs/cgroup".len() => dir.truncate(i),
            _ => break,
        }
    }
    best
}

/// Split out `-j N` / `--jobs N` / `--jobs=N` / `-jN` before `--`.
pub fn take_jobs(args: Vec<String>) -> (Vec<String>, Option<usize>) {
    let mut out = Vec::with_capacity(args.len());
    let mut jobs = None;
    let mut it = args.into_iter();
    let mut passed = false;
    while let Some(a) = it.next() {
        if passed {
            out.push(a);
            continue;
        }
        if a == "--" {
            passed = true;
            out.push(a);
        } else if a == "-j" || a == "--jobs" {
            jobs = it.next().and_then(|v| v.parse().ok());
        } else if let Some(v) = a.strip_prefix("--jobs=") {
            jobs = v.parse().ok();
        } else if let Some(v) = a.strip_prefix("-j").filter(|v| !v.is_empty()) {
            jobs = v.parse().ok();
        } else {
            out.push(a);
        }
    }
    (out, jobs)
}

/// Default memory budget per Kani harness. Most CBMC harnesses peak at a
/// few GiB; 30 serialized every run on a ~23 GiB hosted slot.
pub const DEFAULT_HARNESS_GB: u64 = 6;

/// Split out `--harness-gb N` / `--harness-gb=N` before `--`.
pub fn take_harness_gb(args: Vec<String>) -> (Vec<String>, Option<u64>) {
    let mut out = Vec::with_capacity(args.len());
    let mut gb = None;
    let mut it = args.into_iter();
    let mut passed = false;
    while let Some(a) = it.next() {
        if passed || a == "--" {
            passed = true;
            out.push(a);
        } else if a == "--harness-gb" {
            gb = it.next().and_then(|v| v.parse().ok());
        } else if let Some(v) = a.strip_prefix("--harness-gb=") {
            gb = v.parse().ok();
        } else {
            out.push(a);
        }
    }
    (out, gb)
}

pub fn wants_help(args: &[OsString]) -> bool {
    args.iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "-h" || a == "--help")
}

fn kani_missing(out: &str) -> bool {
    out.contains("no such command: `kani`") || out.contains("no such subcommand: `kani`")
}

/// Install kani-verifier + CBMC on this machine, serialized by a lock file.
fn install_kani(cargo: &OsString, menv: &[(&str, OsString)]) -> bool {
    eprintln!("justrust verify: installing kani-verifier and CBMC on this machine (one time)");
    let lock = crate::paths::home()
        .map(|h| h.join(".kani-install.lock"))
        .unwrap_or_else(|_| std::env::temp_dir().join("justrust-kani-install.lock"));
    let script = format!(
        "exec 9>{lock}; flock 9; \
         \"$CARGO\" kani --version >/dev/null 2>&1 && exit 0; \
         \"$CARGO\" install --locked kani-verifier >&2 && \"$CARGO\" kani setup >&2",
        lock = crate::remote_build::shell_quote(&lock.display().to_string())
    );
    Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("CARGO", cargo)
        .envs(menv.iter().map(|(k, v)| (k, v)))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Execute `justrust verify <args...>`.
pub fn run(args: Vec<OsString>) -> Result<i32> {
    let tla = args.iter().take_while(|a| *a != "--").any(|a| a == "--tla");
    if tla && wants_help(&args) {
        print!("{}", crate::tla::HELP);
        return Ok(0);
    }
    if wants_help(&args) {
        print!("{HELP}");
        return Ok(0);
    }
    let (args, route_mode, local_why) = crate::take_route_flags(args);
    let args: Vec<String> = args
        .into_iter()
        .map(|a| {
            a.into_string()
                .map_err(|_| anyhow::anyhow!("arguments must be UTF-8"))
        })
        .collect::<Result<_>>()?;
    let on_agent = std::env::var_os(crate::route::ON_AGENT).is_some();
    let off = route_mode == Some("off")
        || route_mode.is_none() && crate::route::mode() == crate::route::Mode::Off;
    if !on_agent && !off {
        if crate::remote_backend::load().is_some() {
            let mut fwd = args.clone();
            // Hosted honors the caller's KANI_JOBS like a local run would.
            if !tla
                && let Ok(j) = std::env::var("KANI_JOBS")
                && take_jobs(fwd.clone()).1.is_none()
            {
                fwd.push(format!("--jobs={j}"));
            }
            // So does JUSTRUST_KANI_HARNESS_GB (env does not reach hosted).
            if !tla
                && let Ok(g) = std::env::var("JUSTRUST_KANI_HARNESS_GB")
                && take_harness_gb(fwd.clone()).1.is_none()
            {
                fwd.insert(0, format!("--harness-gb={g}"));
            }
            let mut result = crate::remote_build::run_remote("verify", &fwd, true);
            // A machine switch during connect is transient: retry once.
            if matches!(&result, Ok(Err(crate::remote_build::Infra(m))) if m.contains("changed during the connect"))
            {
                eprintln!("justrust verify: remote machine changed during connect, retrying");
                result = crate::remote_build::run_remote("verify", &fwd, true);
            }
            match result {
                Ok(Ok(o)) => return Ok(o.code),
                // No silent local fallback: CBMC can OOM-kill this machine.
                Ok(Err(crate::remote_build::Infra(m))) => anyhow::bail!(
                    "hosted verify unavailable: {m}. Retry, or run here with `justrust verify --local`"
                ),
                Err(e) => {
                    return Err(e.context(
                        "hosted verify failed. Retry, or run here with `justrust verify --local`",
                    ));
                }
            }
        } else if route_mode == Some("force") {
            anyhow::bail!(
                "no remote machine configured. Sign in to hosted builds: `justrust login`"
            );
        }
    }
    if let Some(w) = local_why.filter(|_| !on_agent) {
        eprintln!("justrust verify: running locally ({w})");
    }
    if tla {
        return crate::tla::run_local(args);
    }
    run_local(args)
}

/// On a hosted agent the build env points CARGO_HOME at the client's mirrored
/// path, which has no rustup. Kani's setup needs rustup, so run Kani from the
/// machine's own `~/.cargo` / `~/.rustup` when they exist.
fn machine_toolchain_env() -> Vec<(&'static str, OsString)> {
    if std::env::var_os(crate::route::ON_AGENT).is_none() {
        return Vec::new();
    }
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return Vec::new();
    };
    let cargo_home = home.join(".cargo");
    if !cargo_home.join("bin/rustup").exists() {
        return Vec::new();
    }
    let mut path = OsString::from(cargo_home.join("bin"));
    if let Some(p) = std::env::var_os("PATH") {
        path.push(":");
        path.push(p);
    }
    vec![
        ("CARGO_HOME", cargo_home.into_os_string()),
        ("RUSTUP_HOME", home.join(".rustup").into_os_string()),
        ("PATH", path),
        ("CARGO", OsString::from("cargo")),
    ]
}

fn run_local(args: Vec<String>) -> Result<i32> {
    let menv = machine_toolchain_env();
    let cargo = if menv.is_empty() {
        std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
    } else {
        OsString::from("cargo")
    };
    let (args, harness_gb) = take_harness_gb(args);
    let (mut args, jobs) = take_jobs(args);
    let requested = jobs
        .or_else(|| std::env::var("KANI_JOBS").ok().and_then(|v| v.parse().ok()))
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    let per_job = harness_gb
        .or_else(|| {
            std::env::var("JUSTRUST_KANI_HARNESS_GB")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(DEFAULT_HARNESS_GB)
        .max(1);
    let avail = mem_available_gib();
    let jobs = avail.map_or(requested, |a| memory_jobs(requested, a, per_job));
    if jobs < requested {
        eprintln!(
            "justrust verify: --jobs {requested} capped to {jobs} ({} GiB available, {per_job} GiB per harness; JUSTRUST_KANI_HARNESS_GB)",
            avail.unwrap_or(0)
        );
    }
    let insert_at = args.iter().position(|a| a == "--").unwrap_or(args.len());
    args.insert(insert_at, format!("--jobs={jobs}"));
    let start = Instant::now();

    let invoke = || {
        Command::new(&cargo)
            .arg("kani")
            .args(&args)
            .envs(menv.iter().map(|(k, v)| (k, v)))
            .output()
            .with_context(|| "failed to invoke `cargo kani`")
    };
    let mut out = invoke()?;
    let text = |o: &std::process::Output| {
        format!(
            "{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    if !out.status.success() && kani_missing(&text(&out)) {
        if install_kani(&cargo, &menv) {
            out = invoke()?;
        }
        if !out.status.success() && kani_missing(&text(&out)) {
            eprintln!(
                "justrust verify: kani-verifier is not installed. Run:\n  cargo install --locked kani-verifier && cargo kani setup"
            );
            return Ok(127);
        }
    }

    let elapsed = start.elapsed().as_secs_f64();
    let combined = text(&out);
    let summary = parse_kani_output(&combined);
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&out.status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let plural = |n: usize| if n == 1 { "" } else { "es" };

    match verdict(out.status.success(), signal, &summary) {
        Verdict::Verified => {
            println!(
                "justrust verify: ok: {} harness{} verified in {:.1}s (jobs {jobs})",
                summary.passed,
                plural(summary.passed),
                elapsed
            );
            Ok(0)
        }
        Verdict::ProofFailure => {
            for line in &summary.failed_lines {
                eprintln!("  {line}");
            }
            for line in &summary.killed_lines {
                eprintln!("  KILLED {line}");
            }
            eprintln!(
                "justrust verify: FAILED (proof failure): {} of {} harness{} failed, {} killed, in {:.1}s",
                summary.failed,
                summary.total,
                plural(summary.total),
                summary.killed_lines.len(),
                elapsed
            );
            Ok(out.status.code().unwrap_or(1).max(1))
        }
        Verdict::Killed => {
            for line in &summary.killed_lines {
                eprintln!("  KILLED {line}");
            }
            let tail: Vec<&str> = combined.lines().rev().take(15).collect();
            for l in tail.into_iter().rev() {
                eprintln!("  | {l}");
            }
            eprintln!(
                "justrust verify: KILLED (not a proof failure): {} verified, {} killed{} in {:.1}s with --jobs {jobs}. Likely out of memory: lower --jobs or raise JUSTRUST_KANI_HARNESS_GB",
                summary.passed,
                summary.killed_lines.len().max(1),
                signal.map_or(String::new(), |s| format!(", cargo kani got signal {s}")),
                elapsed
            );
            Ok(137)
        }
        Verdict::Error => {
            eprint!("{}", String::from_utf8_lossy(&out.stderr));
            eprintln!(
                "justrust verify: ERROR: cargo kani failed before a verdict in {elapsed:.1}s"
            );
            Ok(out.status.code().unwrap_or(1).max(1))
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usable_memory_counts_balloon_and_tightest_cgroup() {
        // Pool slot: 29 GiB VM, 27 GiB available, no balloon, no cgroup cap.
        assert_eq!(usable_mb(29_577, 27_400, 29_577, None), 27_400);
        // Idle slot ballooned to 5.5 GiB of 29.5: deflates once work starts.
        assert_eq!(usable_mb(5_513, 4_400, 29_577, None), 28_464);
        // A cgroup cap below the VM wins.
        assert_eq!(usable_mb(29_577, 27_400, 29_577, Some(8_192)), 8_192);
        let files = std::collections::HashMap::from([
            ("/sys/fs/cgroup/tenant.slice/memory.max", "17179869184\n"),
            ("/sys/fs/cgroup/tenant.slice/memory.current", "1073741824\n"),
            ("/sys/fs/cgroup/tenant.slice/run.scope/memory.max", "max\n"),
        ]);
        let read = |p: &str| files.get(p).map(|s| s.to_string());
        assert_eq!(
            cgroup_headroom_mb_from("0::/tenant.slice/run.scope\n", &read),
            Some(15 * 1024)
        );
        assert_eq!(
            cgroup_headroom_mb_from("0::/system.slice/ssh.service\n", &read),
            None
        );
        assert_eq!(cgroup_headroom_mb_from("", &read), None);
    }
    #[test]
    fn harness_gb_is_extracted_before_double_dash() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            take_harness_gb(v(&["--harness-gb=4", "-p", "x"])),
            (v(&["-p", "x"]), Some(4))
        );
        assert_eq!(
            take_harness_gb(v(&["--harness-gb", "8", "--", "--harness-gb=2"])),
            (v(&["--", "--harness-gb=2"]), Some(8))
        );
        assert_eq!(memory_jobs(96, 23, DEFAULT_HARNESS_GB), 3);
    }

    #[test]
    fn help_is_detected_before_double_dash_only() {
        assert!(wants_help(&["--help".into()]));
        assert!(wants_help(&["-p".into(), "hal".into(), "-h".into()]));
        assert!(!wants_help(&["--".into(), "--help".into()]));
        assert!(!wants_help(&["-p".into(), "hal".into()]));
    }

    #[test]
    fn jobs_are_extracted_and_capped_by_memory() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            take_jobs(a(&["-p", "hal", "--jobs", "16"])),
            (a(&["-p", "hal"]), Some(16))
        );
        assert_eq!(
            take_jobs(a(&["--jobs=4", "--lib"])),
            (a(&["--lib"]), Some(4))
        );
        assert_eq!(take_jobs(a(&["-j8"])), (a(&[]), Some(8)));
        assert_eq!(
            take_jobs(a(&["--", "-j", "2"])),
            (a(&["--", "-j", "2"]), None)
        );
        assert_eq!(memory_jobs(16, 62, 30), 2);
        assert_eq!(memory_jobs(16, 10, 30), 1);
        assert_eq!(memory_jobs(4, 1000, 30), 4);
    }

    #[test]
    fn oom_kill_is_not_a_proof_failure() {
        let sample = "\
Checking harness proofs::prove_a...
VERIFICATION:- SUCCESSFUL
Checking harness proofs::prove_big...
error: CBMC exited with signal: 9 (SIGKILL)
VERIFICATION:- FAILED
Summary:
Verification failed for - proofs::prove_big
Complete - 1 successfully verified harnesses, 1 failures, 2 total.
";
        let s = parse_kani_output(sample);
        assert_eq!((s.passed, s.total), (1, 2));
        assert!(s.failed_lines.is_empty(), "{:?}", s.failed_lines);
        assert!(s.killed_lines[0].contains("prove_big"));
        assert_eq!(verdict(false, None, &s), Verdict::Killed);
        assert_eq!(
            verdict(false, Some(9), &KaniSummary::default()),
            Verdict::Killed
        );
    }

    #[test]
    fn real_refutation_stays_a_proof_failure_next_to_a_kill() {
        let sample = "\
Checking harness p::bad...
Failed Checks: index out of bounds
VERIFICATION:- FAILED
Checking harness p::huge...
Killed
Complete - 0 successfully verified harnesses, 2 failures, 2 total.
";
        let s = parse_kani_output(sample);
        assert_eq!(verdict(false, None, &s), Verdict::ProofFailure);
        assert_eq!(s.killed_lines.len(), 1);
    }

    #[test]
    fn parses_successful_kani_run() {
        let sample = "\
Checking harness proofs::prove_uaccess_never_crosses_kernel_boundary...
VERIFICATION:- SUCCESSFUL
Checking harness proofs::prove_page_flags_wx_invariant...
VERIFICATION:- SUCCESSFUL
Complete - 2 successfully verified harnesses, 0 failures, 2 total.
";
        let s = parse_kani_output(sample);
        assert_eq!(s.passed, 2);
        assert_eq!(s.failed, 0);
        assert_eq!(s.total, 2);
        assert!(s.failed_lines.is_empty());
    }

    #[test]
    fn parses_failed_kani_run_with_failed_checks() {
        let sample = "\
Checking harness proofs::prove_bad_invariant...
Status: FAILURE
Failed Checks: valid user range must never overflow u64
VERIFICATION:- FAILED
";
        let s = parse_kani_output(sample);
        assert_eq!(s.passed, 0);
        assert_eq!(s.failed, 1);
        assert_eq!(s.total, 1);
        assert!(
            s.failed_lines
                .iter()
                .any(|l| l.contains("prove_bad_invariant"))
        );
        assert!(s.failed_lines.iter().any(|l| l.contains("Failed Checks:")));
    }
}
