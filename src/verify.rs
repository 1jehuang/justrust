//! Native Kani formal verification subcommand (`justrust verify`).
//!
//! Runs `cargo kani` with pass-through arguments (`-p`, `--harness`, etc.).
//! Like check/test it runs on hosted by default: CBMC can use tens of GiB per
//! harness and will OOM-kill a laptop. `--local` runs here instead. The
//! machine that runs Kani installs it if missing, caps `--jobs` by available
//! memory, and the report separates proof failures from harnesses that were
//! killed (OOM / signal) before CBMC reached a verdict.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::process::Command;
use std::time::Instant;

pub const HELP: &str = "\
Formal verification with Kani (`cargo kani`), compact verdict output.

Usage: justrust verify [--local[=WHY]|--remote] [CARGO KANI ARGS...]
       justrust verify [--local|--remote] --tla SPEC.tla [-config CFG] [TLC ARGS...]

--tla runs the TLA+ model checker (TLC, tla2tools v1.8.0) instead of Kani;
see `justrust verify --tla --help`. --miri runs unit tests under Miri
(`justrust verify --miri --help`); --verus runs the Verus verifier with
optional mutants that must fail (`justrust verify --verus --help`).

Runs on hosted builds by default (like check/test); --local runs on this
machine. All other arguments go to `cargo kani` (-p, --lib, --harness,
--output-format, -j/--jobs, ...).

The job count is capped so that jobs * per-harness memory fits in
MemAvailable. Per-harness memory is the largest CBMC peak RSS measured for
this project on past runs plus 25%, else JUSTRUST_KANI_HARNESS_GB (default 6).
A run killed with no refutation is retried at half the jobs. --harness-gb N overrides the measured size and is forwarded to hosted. KANI_JOBS sets the requested count when no -j/--jobs is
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

/// Memory a new harness can use, in MiB: `MemAvailable`, plus what a hosted
/// balloon holds of installed memory (an idle slot deflates on demand),
/// capped by the tightest cgroup `memory.max - memory.current` above us.
/// On a hosted pool slot the VM's installed memory is the tenant limit.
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

/// Insert `--jobs=N` before `--`. cargo kani rejects `--jobs` unless the
/// output format is terse, so add `--output-format=terse` when the caller
/// did not pick a format.
pub fn add_jobs_args(args: &mut Vec<String>, jobs: usize) {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let has_format = args[..end]
        .iter()
        .any(|a| a == "--output-format" || a.starts_with("--output-format="));
    args.insert(end, format!("--jobs={jobs}"));
    if !has_format {
        args.insert(end, "--output-format=terse".to_string());
    }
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
    let has = |f: &str| args.iter().take_while(|a| *a != "--").any(|a| a == f);
    let (tla, miri, verus) = (has("--tla"), has("--miri"), has("--verus"));
    if wants_help(&args) {
        if tla {
            print!("{}", crate::tla::HELP);
            return Ok(0);
        }
        if miri {
            print!("{}", crate::miri::HELP);
            return Ok(0);
        }
        if verus {
            print!("{}", crate::verus::HELP);
            return Ok(0);
        }
    }
    let kani = !(tla || miri || verus);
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
            if kani
                && let Ok(j) = std::env::var("KANI_JOBS")
                && take_jobs(fwd.clone()).1.is_none()
            {
                fwd.push(format!("--jobs={j}"));
            }
            // So does JUSTRUST_KANI_HARNESS_GB (env does not reach hosted).
            if kani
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
    if miri {
        return crate::miri::run_local(args);
    }
    if verus {
        return crate::verus::run_local(args);
    }
    run_local(args)
}

/// On a hosted agent the build env points CARGO_HOME at the client's mirrored
/// path, which has no rustup. Kani's setup needs rustup, so run Kani from the
/// machine's own `~/.cargo` / `~/.rustup` when they exist.
pub(crate) fn machine_toolchain_env() -> Vec<(&'static str, OsString)> {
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

/// Per-harness sizing: an explicit GiB value wins, else the largest
/// measured CBMC peak for this project plus 25%, else the 6 GiB default.
pub fn per_job_mib(explicit_gb: Option<u64>, learned_mib: Option<u64>) -> u64 {
    match (explicit_gb, learned_mib) {
        (Some(g), _) => g.max(1) * 1024,
        (None, Some(p)) => (p + p / 4).max(1024),
        (None, None) => DEFAULT_HARNESS_GB * 1024,
    }
}

/// Jobs that fit: `requested` capped by `avail_mib / per_job_mib` (min 1).
#[cfg(test)]
pub fn memory_jobs_mib(requested: usize, avail_mib: u64, per_job_mib: u64) -> usize {
    let fit = (avail_mib / per_job_mib.max(1)).max(1) as usize;
    requested.max(1).min(fit)
}

fn peak_project_key() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|d| d.canonicalize().ok())
        .map_or_else(String::new, |d| d.display().to_string())
}

/// Measured CBMC peak RSS per harness, per project, in MiB.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct PeakStore {
    pub projects: BTreeMap<String, BTreeMap<String, u64>>,
}

impl PeakStore {
    fn path() -> Option<std::path::PathBuf> {
        crate::paths::home().ok().map(|h| h.join("kani-peaks.json"))
    }
    fn load() -> PeakStore {
        Self::path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    fn save(&self) {
        let Some(p) = Self::path() else { return };
        let _ = p.parent().map(std::fs::create_dir_all);
        let tmp = p.with_extension("json.tmp");
        if let Ok(b) = serde_json::to_vec(self)
            && std::fs::write(&tmp, b).is_ok()
        {
            let _ = std::fs::rename(tmp, p);
        }
    }
    pub fn learned_mib(&self, project: &str) -> Option<u64> {
        self.projects.get(project)?.values().copied().max()
    }
    /// Latest measurement per harness replaces the old one.
    pub fn record(&mut self, project: &str, peaks: &BTreeMap<String, u64>) {
        if peaks.is_empty() {
            return;
        }
        let e = self.projects.entry(project.to_string()).or_default();
        for (h, mib) in peaks {
            e.insert(h.clone(), *mib);
        }
    }
}

/// Harness a CBMC command line is checking: `--function F`, else the goto file stem.
pub fn cbmc_harness(cmdline: &str) -> Option<String> {
    let parts: Vec<&str> = cmdline
        .split(['\0', ' '])
        .filter(|s| !s.is_empty())
        .collect();
    let exe = parts.first()?;
    if !exe.rsplit('/').next()?.starts_with("cbmc") {
        return None;
    }
    if let Some(i) = parts.iter().position(|p| *p == "--function") {
        return parts.get(i + 1).map(|s| s.to_string());
    }
    parts
        .iter()
        .rev()
        .find(|p| p.ends_with(".out") || p.ends_with(".goto"))
        .map(|p| {
            let f = p.rsplit('/').next().unwrap_or(p);
            f.rsplit_once('.').map_or(f, |(s, _)| s).to_string()
        })
}

/// Run `cmd`, sampling RSS of CBMC descendants every 200 ms into `peaks` (MiB).
fn run_sampled(
    mut cmd: Command,
    peaks: &mut BTreeMap<String, u64>,
) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let root = child.id() as i32;
    let done = AtomicBool::new(false);
    let page = crate::procfs::page_size();
    std::thread::scope(|s| {
        let sampler = s.spawn(|| {
            let mut local: BTreeMap<String, u64> = BTreeMap::new();
            while !done.load(Ordering::Relaxed) {
                let stats: Vec<_> = crate::procfs::all_pids()
                    .into_iter()
                    .filter_map(crate::procfs::read_stat)
                    .collect();
                let parent: std::collections::HashMap<i32, i32> =
                    stats.iter().map(|p| (p.pid, p.ppid)).collect();
                for p in stats.iter().filter(|p| p.comm.starts_with("cbmc")) {
                    let (mut cur, mut hops) = (p.ppid, 0);
                    while cur > 1 && cur != root && hops < 64 {
                        cur = parent.get(&cur).copied().unwrap_or(0);
                        hops += 1;
                    }
                    if cur != root {
                        continue;
                    }
                    if let Some(h) = cbmc_harness(&crate::procfs::cmdline(p.pid)) {
                        let mib = (p.rss_pages * page) >> 20;
                        let e = local.entry(h).or_default();
                        *e = (*e).max(mib);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            local
        });
        let out = child.wait_with_output();
        done.store(true, Ordering::Relaxed);
        if let Ok(local) = sampler.join() {
            for (h, m) in local {
                let e = peaks.entry(h).or_default();
                *e = (*e).max(m);
            }
        }
        out
    })
}

/// Everything cargo kani printed, minus progress noise, for a run that
/// failed before a verdict. Compile errors arrive on stdout, not stderr.
pub fn error_text(combined: &str) -> String {
    let mut out = String::new();
    for l in combined.lines() {
        let t = l.trim_start();
        if t.starts_with("Compiling ") || t.starts_with("Checking ") || t.starts_with("Fresh ") {
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    out
}

/// Hint for `#[kani::stub]` used without `-Z stubbing`.
pub fn stubbing_hint(combined: &str) -> Option<&'static str> {
    combined.contains("unstable `stubbing` feature").then_some(
        "justrust verify: hint: this crate uses #[kani::stub]; pass `-Z stubbing` (e.g. `justrust verify -p CRATE -Z stubbing`)",
    )
}

fn run_local(args: Vec<String>) -> Result<i32> {
    let menv = machine_toolchain_env();
    let cargo = if menv.is_empty() {
        std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
    } else {
        OsString::from("cargo")
    };
    let (args, harness_gb) = take_harness_gb(args);
    let (args, jobs) = take_jobs(args);
    let requested = jobs
        .or_else(|| std::env::var("KANI_JOBS").ok().and_then(|v| v.parse().ok()))
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    let explicit_gb = harness_gb.or_else(|| {
        std::env::var("JUSTRUST_KANI_HARNESS_GB")
            .ok()
            .and_then(|v| v.parse().ok())
    });
    let project = peak_project_key();
    let mut store = PeakStore::load();
    let learned = store.learned_mib(&project);
    let per_job_mib = per_job_mib(explicit_gb, learned);
    // Concurrent verify runs on one machine (parallel agents on one hosted
    // slot) each used to size --jobs for all of MemAvailable and then
    // OOM-kill each other's CBMC minutes in. Reserve in the shared ledger.
    let max_wait = std::time::Duration::from_secs(
        std::env::var("JUSTRUST_KANI_MAX_WAIT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1800),
    );
    let (mut jobs, _reservation, waited) =
        crate::memgov::admit_verify(per_job_mib, requested, &mem_usable_mb, max_wait);
    if waited.as_secs() >= 1 {
        eprintln!(
            "justrust verify: waited {:.0}s for other verify runs' memory",
            waited.as_secs_f64()
        );
    }
    let avail_mib = mem_usable_mb();
    let source = match (explicit_gb, learned) {
        (Some(_), _) => "explicit".to_string(),
        (None, Some(p)) => format!("measured peak {p} MiB + 25%"),
        (None, None) => format!("default {DEFAULT_HARNESS_GB} GiB"),
    };
    if jobs < requested {
        eprintln!(
            "justrust verify: --jobs {requested} capped to {jobs} ({} MiB available, {per_job_mib} MiB per harness from {source}; JUSTRUST_KANI_HARNESS_GB)",
            avail_mib.unwrap_or(0)
        );
    }
    let base_args = args;
    let start = Instant::now();

    let invoke = |jobs: usize, peaks: &mut BTreeMap<String, u64>| {
        let mut a = base_args.clone();
        add_jobs_args(&mut a, jobs);
        let mut cmd = Command::new(&cargo);
        cmd.arg("kani")
            .args(&a)
            .envs(menv.iter().map(|(k, v)| (k, v)));
        run_sampled(cmd, peaks).with_context(|| "failed to invoke `cargo kani`")
    };
    let mut peaks = BTreeMap::new();
    let mut out = invoke(jobs, &mut peaks)?;
    let text = |o: &std::process::Output| {
        format!(
            "{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    if !out.status.success() && kani_missing(&text(&out)) {
        if install_kani(&cargo, &menv) {
            out = invoke(jobs, &mut peaks)?;
        }
        if !out.status.success() && kani_missing(&text(&out)) {
            eprintln!(
                "justrust verify: kani-verifier is not installed. Run:\n  cargo install --locked kani-verifier && cargo kani setup"
            );
            return Ok(127);
        }
    }

    // Killed with no refutation: retry at half the jobs until it fits.
    loop {
        let summary = parse_kani_output(&text(&out));
        #[cfg(unix)]
        let sig = std::os::unix::process::ExitStatusExt::signal(&out.status);
        #[cfg(not(unix))]
        let sig: Option<i32> = None;
        if jobs <= 1 || verdict(out.status.success(), sig, &summary) != Verdict::Killed {
            break;
        }
        let lower = (jobs / 2).max(1);
        eprintln!(
            "justrust verify: killed at --jobs {jobs} (likely out of memory), retrying at --jobs {lower}"
        );
        jobs = lower;
        out = invoke(jobs, &mut peaks)?;
    }
    store.record(&project, &peaks);
    store.save();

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
            // cargo kani prints compile errors on stdout: show both streams.
            eprint!("{}", error_text(&combined));
            if let Some(h) = stubbing_hint(&combined) {
                eprintln!("{h}");
            }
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
        assert_eq!(memory_jobs_mib(96, 23 * 1024, DEFAULT_HARNESS_GB * 1024), 3);
    }

    #[test]
    fn help_is_detected_before_double_dash_only() {
        assert!(wants_help(&["--help".into()]));
        assert!(wants_help(&["-p".into(), "hal".into(), "-h".into()]));
        assert!(!wants_help(&["--".into(), "--help".into()]));
        assert!(!wants_help(&["-p".into(), "hal".into()]));
    }

    #[test]
    fn jobs_injection_adds_terse_format() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut v = a(&["-p", "x", "--", "--foo"]);
        add_jobs_args(&mut v, 3);
        assert_eq!(
            v,
            a(&[
                "-p",
                "x",
                "--output-format=terse",
                "--jobs=3",
                "--",
                "--foo"
            ])
        );
        let mut v = a(&["--output-format", "regular"]);
        add_jobs_args(&mut v, 2);
        assert_eq!(v, a(&["--output-format", "regular", "--jobs=2"]));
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
        assert_eq!(memory_jobs_mib(16, 62 * 1024, 30 * 1024), 2);
        assert_eq!(memory_jobs_mib(16, 10 * 1024, 30 * 1024), 1);
        assert_eq!(memory_jobs_mib(4, 1000 * 1024, 30 * 1024), 4);
    }

    #[test]
    fn harness_size_prefers_explicit_then_measured_then_default() {
        assert_eq!(per_job_mib(Some(4), Some(900)), 4096);
        assert_eq!(per_job_mib(None, Some(2000)), 2500);
        assert_eq!(per_job_mib(None, Some(100)), 1024);
        assert_eq!(per_job_mib(None, None), 6144);
        // 16 GiB free: 2 jobs at the default, 6 at a measured 2 GiB peak.
        assert_eq!(memory_jobs_mib(96, 16384, per_job_mib(None, None)), 2);
        assert_eq!(memory_jobs_mib(96, 16384, per_job_mib(None, Some(2048))), 6);
    }

    #[test]
    fn peak_store_takes_max_harness_and_latest_measurement() {
        let mut st = PeakStore::default();
        assert_eq!(st.learned_mib("/p"), None);
        st.record(
            "/p",
            &BTreeMap::from([("a".into(), 800), ("b".into(), 3000)]),
        );
        st.record("/p", &BTreeMap::from([("b".into(), 1200)]));
        assert_eq!(st.learned_mib("/p"), Some(1200));
        assert_eq!(st.learned_mib("/q"), None);
    }

    #[test]
    fn cbmc_harness_from_cmdline() {
        assert_eq!(
            cbmc_harness("/k/bin/cbmc\0--unwind\0\x35\0--function\0proof_add\0/t/x.out").as_deref(),
            Some("proof_add")
        );
        assert_eq!(
            cbmc_harness("cbmc --json-ui /t/kani/crate-abc__proof_mul.out").as_deref(),
            Some("crate-abc__proof_mul")
        );
        assert_eq!(cbmc_harness("rustc --edition 2021 x.out"), None);
    }

    #[test]
    fn compile_errors_on_stdout_are_shown_with_stubbing_hint() {
        let stdout = "   Compiling kernel v0.1.0\nerror: Using the stub attribute requires activating the unstable `stubbing` feature.\n  --> crates/kernel/src/proofs.rs:142:1\n";
        let combined = format!("{stdout}\nerror: could not compile `kernel`\n");
        assert_eq!(
            verdict(false, None, &parse_kani_output(&combined)),
            Verdict::Error
        );
        let shown = error_text(&combined);
        assert!(shown.contains("requires activating the unstable `stubbing` feature"));
        assert!(shown.contains("proofs.rs:142"));
        assert!(!shown.contains("Compiling kernel"));
        assert!(stubbing_hint(&combined).unwrap().contains("-Z stubbing"));
        assert_eq!(stubbing_hint("error[E0425]: x"), None);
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
