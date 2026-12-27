//! Turn a recorded run into a breakdown of where the time went.

use crate::record::{GitInfo, Meta, OutputLine, ProcRecord, Sample};
use crate::shim::{Pass, Unit};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Summary {
    /// Version of the initiating client, not the hosted recorder binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    pub id: String,
    pub args: Vec<String>,
    pub subcommand: String,
    pub cwd: String,
    pub git: GitInfo,
    pub agent_session: Option<String>,
    pub start: f64,
    pub wall: f64,
    pub exit: i32,
    /// CPU seconds used by cargo and everything it ran.
    pub cpu_secs: f64,
    /// Known skipped task durations, never an estimate of stock wall-clock time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub savings: Option<crate::savings::Savings>,
    /// A disclosed lower bound when detached workers escape wait4 accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_secs_note: Option<String>,
    /// Recorder observation coverage. Absent for older summaries, not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_coverage: Option<MeasurementCoverage>,
    pub ncpu: usize,
    pub phases: Phases,
    /// What ran while no compiler did, inside `phases.startup` and
    /// `phases.build_gaps` (`gaps.rs`). Absent without recorded units and in
    /// older summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gaps: Option<crate::gaps::Gaps>,
    pub units: UnitStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dashboard_profile: Option<crate::dashboard::DashboardProfile>,
    pub top_units: Vec<UnitBreakdown>,
    pub link: LinkStats,
    pub tests: TestStats,
    pub resources: Resources,
    pub diagnostics: Diagnostics,
    /// Why cargo rebuilt each unit, from its `Dirty` lines.
    #[serde(default)]
    pub rebuild_reasons: Vec<RebuildReason>,
    /// Every unit that ran, newest-first by share (`top_units` is the first 12).
    #[serde(default)]
    pub all_units: usize,
    /// Per-agent build slot (private target dir) used for this run.
    #[serde(default)]
    pub slot: Option<crate::slots::SlotInfo>,
    /// Which cargo locks the run waited on ("build directory", "package cache", ...).
    #[serde(default)]
    pub locks_waited: Vec<String>,
    /// Machine-wide CPU priority scope the build ran in (see `sched`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sched: Option<crate::sched::SchedInfo>,
    /// Set when the build ran on the remote machine (copied back locally).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteInfo>,
    /// Execution provenance, independent of the account storing this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// Specific split recommendations for the files this run edited, from
    /// the workspace's background-computed hints (`split_index`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub split_hints: Vec<SplitHint>,
    /// Pinned toolchain id the build used (`justrust.toml`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<String>,
    /// Why the build ran locally, from the router (see `Meta::route`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// Early diagnostics from the resident rust-analyzer (`early`), opt-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub early: Option<crate::early::EarlyInfo>,
    /// Everything the caller waited for, client to report (`e2e`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2e: Option<crate::e2e::E2e>,
    /// First-principles theoretical optimal wall-time floor for this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theoretical_floor: Option<crate::theoretical::TheoreticalFloor>,
    /// The build daemon's prebuild that compiled this run's units first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuild: Option<PrebuildReuse>,
    /// Resident compiler tier per crate (`resident_trace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident: Option<crate::resident_trace::ResidentReport>,
    /// Who held the file locks this run waited for (`locks_waited`), seen in
    /// `/proc/locks` while it was blocked: `pid N (command line[, run ID])`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lock_holders: Vec<String>,
    /// Units jr-cargo's interface-hash early cutoff skipped after planning
    /// them dirty (`JUSTRUST_CARGO_CUTOFF_LOG`): `<package> <mode> <target>`.
    /// Their `Dirty` reasons are dropped from `rebuild_reasons`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cutoff_skips: Vec<String>,
}

/// A compile-only prebuild whose units this run found Fresh (`buildd`). The
/// run itself reports nothing compiled: the work, and the time the request
/// waited for it, are here.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct PrebuildReuse {
    /// The prebuild's own run (`justrust show <id>`).
    pub run_id: String,
    /// Seconds the build daemon held this request back until it finished.
    /// Zero when it had finished before the request arrived.
    pub wait_secs: f64,
    /// Whether the prebuild's record was readable; the rest is zero if not.
    #[serde(default)]
    pub recorded: bool,
    /// rustc invocations the prebuild ran, and how many were workspace crates.
    /// The prebuild's resident compiler tiers: it did this run's compiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident: Option<crate::resident_trace::ResidentReport>,
    #[serde(default)]
    pub compiled: usize,
    #[serde(default)]
    pub local: usize,
    /// Wall time of the prebuild with a compiler running.
    #[serde(default)]
    pub compile_secs: f64,
    /// Sum of its units' wall times.
    #[serde(default)]
    pub rustc_wall_sum: f64,
    /// The prebuild's whole wall time.
    #[serde(default)]
    pub wall: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct MeasurementCoverage {
    pub samples: usize,
    pub processes: usize,
    pub sample_span_secs: f64,
    pub max_sample_gap_secs: f64,
}

fn measurement_coverage(samples: &[Sample], procs: &[ProcRecord]) -> MeasurementCoverage {
    MeasurementCoverage {
        samples: samples.len(),
        processes: procs.len(),
        sample_span_secs: samples
            .first()
            .zip(samples.last())
            .map_or(0.0, |(first, last)| (last.t - first.t).max(0.0)),
        max_sample_gap_secs: samples
            .windows(2)
            .map(|pair| (pair[1].t - pair[0].t).max(0.0))
            .fold(0.0, f64::max),
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct SplitHint {
    /// The edited file, as cargo reported it.
    pub file: String,
    /// Estimated seconds saved per edit of this file.
    pub secs: f64,
    pub text: String,
    /// Age of the hint when attached.
    #[serde(default)]
    pub age_secs: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct RemoteInfo {
    pub machine: String,
    /// Sync left on the critical path when the build asked (ms).
    pub sync_ms: f64,
    /// Wall time the local client waited, start to exit.
    pub client_wall: f64,
    /// Where the sync daemon spent `sync_ms` (absent from older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<crate::e2e::SyncTiming>,
    /// Monotonic host-agent durations (absent from older agents).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<crate::remote_proto::RunTiming>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct RebuildReason {
    pub package: String,
    pub reason: String,
}

/// Cargo's reason for a unit whose own output file is not there, in words
/// that say what happened.
///
/// On hosted, 116 of 125 runs with "couldn't read metadata for file" in one
/// afternoon followed a build of the same unit that had failed to compile
/// (72) or was stopped (44). Cargo removes a unit's old output and empties
/// its fingerprint before it runs rustc, so after such a build the output
/// does not exist. Nothing deleted a finished output, which is what cargo's
/// wording suggests and what people went looking for. The other 9 were the
/// same run recorded twice or benchmark runs without unit records.
///
/// jr-cargo after 0.1.18 says it itself (the second form) when the
/// fingerprint shows the last build did not finish. The older wording cannot
/// tell that from a removed file, so it gets the hedged text.
pub(crate) fn unfinished_build_reason(reason: &str) -> Option<&'static str> {
    if reason.starts_with("the last build of this target failed or was stopped") {
        return Some("its last build failed or was stopped before it finished");
    }
    let file = reason.strip_prefix("couldn't read metadata for file `")?;
    let file = file.strip_suffix('`').unwrap_or(file);
    // Only the unit's own output: not a trim-paths sidecar or similar.
    let name = file.rsplit('/').next().unwrap_or(file);
    let own_output = file.contains("/deps/")
        || file.contains("/out/")
        || name.ends_with(".rlib")
        || name.ends_with(".rmeta");
    (own_output && !name.ends_with(".json")).then_some(
        "its output is missing (its last build failed or was stopped, or the file was removed)",
    )
}

/// Non-overlapping split of wall time. Sums to `wall`.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Phases {
    /// Cargo resolving, reading fingerprints, and planning before any compiler ran.
    pub startup: f64,
    /// Waiting on another cargo for the build directory lock.
    pub lock_wait: f64,
    /// At least one rustc was running.
    pub compile: f64,
    /// Inside the build, but no rustc was running (build scripts, scheduling gaps).
    pub build_gaps: f64,
    /// Running test binaries (after the build).
    pub test_run: f64,
    /// Everything else after the build (doc-tests setup, cargo shutdown, `run`).
    pub tail: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct UnitStats {
    /// Optimization level observed across recorded units, or `mixed` if they differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_level: Option<String>,
    /// rustc invocations that actually ran.
    pub compiled: usize,
    pub local: usize,
    pub dependencies: usize,
    pub build_scripts: usize,
    /// Units cargo considered up to date (only visible with `-v`).
    pub fresh: usize,
    pub rustc_cpu_secs: f64,
    /// Sum of unit wall times (exceeds compile phase when units overlap).
    pub rustc_wall_sum: f64,
    /// Crates whose compiler was still running when the run was killed: they
    /// have no unit record, so they are in none of the counts above.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut: Vec<String>,
    pub with_pass_timings: usize,
    /// Compiler phases summed over every unit with phase data. Seconds of
    /// rustc main-thread time, so parallel units add up past wall time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_split: Option<Split>,
    /// Wall time of the units `phase_split` covers. Against `rustc_wall_sum`
    /// this is how much of the compile time has a phase explanation.
    #[serde(default)]
    pub phase_wall_secs: f64,
    /// Time inside proc-macro expansion (derives, attribute and function-like
    /// macros), part of the frontend. Only the compiler's phase ledger has it.
    #[serde(default)]
    pub proc_macro_secs: f64,
    /// LLVM optimization and machine-code generation, summed over the
    /// compiler's worker threads (can exceed wall time). Phase ledger only.
    #[serde(default)]
    pub llvm_thread_secs: f64,
    /// Dependency units restored from the shared dependency cache.
    #[serde(default)]
    pub depcache_hits: usize,
    /// Eligible dependency units that had to compile.
    #[serde(default)]
    pub depcache_misses: usize,
    /// Compile time the hits would have cost (original compile wall time).
    #[serde(default)]
    pub depcache_saved_secs: f64,
    /// Wall time spent compiling the misses.
    #[serde(default)]
    pub depcache_miss_secs: f64,
    /// Keyed env vars not set by cargo, seen on missed units (names). Each
    /// splits keys from the prebuilt store and other machines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depcache_miss_env: Vec<String>,
    /// Misses by reason category (`depcache_why.rs`): (category, units,
    /// rustc seconds), costliest first. Categories only, never the detail.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depcache_miss_why: Vec<(String, usize, f64)>,
    /// Hits served by the remote cache (shared tier or the account's own
    /// uploads), included in `depcache_hits`.
    #[serde(default)]
    pub depcache_remote_hits: usize,
    /// Hits fetched from the peer machine over the remote link (the build
    /// machine for a local build, the laptop for a remote one), included in
    /// `depcache_hits`.
    #[serde(default)]
    pub depcache_peer_hits: usize,
    /// Hits downloaded from the prebuilt store (`JUSTRUST_PREBUILT`),
    /// included in `depcache_hits`.
    #[serde(default)]
    pub depcache_prebuilt_hits: usize,
    /// Workspace/path units restored from the local cache (`localcache.rs`,
    /// not included in `depcache_hits`).
    #[serde(default)]
    pub localcache_hits: usize,
    #[serde(default)]
    pub localcache_misses: usize,
    /// Compile time the local hits would have cost.
    #[serde(default)]
    pub localcache_saved_secs: f64,
    /// Source lines of the local crates that were compiled optimized and
    /// without incremental compilation (cargo's release default). Nothing of
    /// an earlier compile of such a crate can be reused, so the whole crate
    /// is the work, not the edited lines. Each package counted once.
    #[serde(default)]
    pub full_rebuild_lines: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct UnitBreakdown {
    pub name: String,
    pub kind: String,
    pub local: bool,
    pub start: f64,
    pub wall: f64,
    /// Share of the run's wall time this unit was responsible for. Time where
    /// several units overlap is divided between them.
    pub wall_share: f64,
    pub cpu: f64,
    pub max_rss_mb: f64,
    pub frontend_threads: Option<u32>,
    pub rmeta_secs: Option<f64>,
    /// Present when rustc pass timings were captured.
    pub split: Option<Split>,
    pub top_passes: Vec<Pass>,
    /// Lines of Rust under the crate's `src/`, counted for slow local units
    /// only (see `GIANT_UNIT_SECS`). Feeds the `giant_crate` finding.
    #[serde(default)]
    pub source_lines: Option<u64>,
}

/// Local units slower than this get their source lines counted.
pub const GIANT_UNIT_SECS: f64 = 3.0;

/// A non-incremental optimized unit shorter than this was restored or is
/// tiny: its source is not worth counting for `UnitStats::full_rebuild_lines`.
const FULL_REBUILD_UNIT_SECS: f64 = 1.0;

/// See `UnitStats::full_rebuild_lines`.
fn full_rebuild_lines(units: &[Unit]) -> u64 {
    let mut dirs: Vec<&str> = units
        .iter()
        .filter(|u| {
            u.local
                && !u.build_script
                && !u.incremental
                && u.wall >= FULL_REBUILD_UNIT_SECS
                && matches!(u.opt_level.as_str(), "2" | "3" | "s" | "z")
        })
        .map(|u| u.manifest_dir.as_str())
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    dirs.iter()
        .filter_map(|d| count_rust_lines(&Path::new(d).join("src")))
        .sum()
}

/// Count lines in every `.rs` file under `dir`. Skips hidden directories and
/// `target`. Bounded so a pathological tree cannot stall the report.
pub fn count_rust_lines(dir: &Path) -> Option<u64> {
    let mut lines = 0u64;
    let mut files = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !name.starts_with('.') && name != "target" {
                    stack.push(e.path());
                }
            } else if ft.is_file() && name.ends_with(".rs") {
                files += 1;
                if files > 20_000 {
                    return None;
                }
                if let Ok(b) = std::fs::read(e.path()) {
                    lines += b.iter().filter(|&&c| c == b'\n').count() as u64;
                }
            }
        }
    }
    (files > 0).then_some(lines)
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Split {
    /// Parsing, macro expansion, name resolution, type and borrow checking, lints.
    pub frontend: f64,
    /// Monomorphization, LLVM IR generation, and waiting on LLVM optimization.
    pub codegen: f64,
    pub link: f64,
    /// Loading and saving the incremental cache.
    pub incremental: f64,
    pub other: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct LinkStats {
    pub linker_processes: usize,
    pub linker_cpu_secs: f64,
    /// Sum of `link` pass time across units with pass timings.
    pub link_pass_secs: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TestStats {
    pub binaries: Vec<TestBinary>,
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
    pub filtered_out: u64,
    /// libtest's own "finished in" total.
    pub libtest_secs: f64,
    /// The slowest individual tests, slowest first (needs per-test times from
    /// `test_runner`). Wall time of a suite is bounded below by its slowest test.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slowest: Vec<TestTime>,
    /// Sum of all per-test durations, and how many tests had one.
    #[serde(default)]
    pub timed_secs: f64,
    #[serde(default)]
    pub timed: u64,
}

impl TestStats {
    /// Filtering further would leave no executed test. Its elapsed time is
    /// still reported, but is not evidence of avoidable wait.
    pub(crate) fn ran_only_one(&self) -> bool {
        self.passed + self.failed == 1
    }

    pub(crate) fn has_results(&self) -> bool {
        !self.binaries.is_empty()
            || self.passed > 0
            || self.failed > 0
            || self.ignored > 0
            || self.filtered_out > 0
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TestTime {
    pub name: String,
    /// Test binary (`TestBinary::name`).
    pub binary: String,
    pub secs: f64,
    pub passed: bool,
}

/// How many slow tests a summary keeps.
const SLOWEST_KEPT: usize = 20;

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TestBinary {
    pub name: String,
    pub start: f64,
    pub wall: f64,
    pub passed: u64,
    pub failed: u64,
    pub filtered_out: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Resources {
    pub avg_build_cores: f64,
    pub peak_build_cores: f64,
    pub peak_build_rss_mb: f64,
    pub peak_unit_rss_mb: f64,
    pub min_mem_available_mb: u64,
    /// Average cores used by other processes on the machine during the run.
    pub avg_other_cores: f64,
    pub max_foreign_rustc: usize,
    /// Seconds where some task stalled waiting for CPU, memory, or IO.
    pub psi_cpu_secs: f64,
    pub psi_mem_secs: f64,
    pub psi_io_secs: f64,
    /// No pressure stall info on this machine: the stalls above were not
    /// measured (macOS, or a kernel without PSI).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub psi_unavailable: bool,
}

impl Resources {
    /// The stall part of the report's memory line.
    pub fn stalls_line(&self) -> String {
        if self.psi_unavailable {
            "stalls not measured (no PSI on this machine)".into()
        } else {
            format!(
                "stalls cpu {:.2}s mem {:.2}s io {:.2}s",
                self.psi_cpu_secs, self.psi_mem_secs, self.psi_io_secs
            )
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Diagnostics {
    pub compile_errors: usize,
    pub warnings: usize,
    pub first_error: Option<String>,
    /// The build failed to compile (as opposed to tests failing).
    pub compile_failed: bool,
    /// Why a compile failed with no compiler error, e.g. a full disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_fault: Option<String>,
    /// Who a failed run is on (`failure`): the code, or the toolchain,
    /// machine or justrust. `None` for successful runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<crate::failure::Failure>,
    /// rustc panicked (ICE) during this run, even if cargo still exited 0
    /// (e.g. a resident compiler panicked and the fallback compile passed).
    /// The verdict is never "ok" when this is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compiler_panicked: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct IndexEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain_version: Option<String>,
    pub id: String,
    pub start: f64,
    pub cwd: String,
    pub args: Vec<String>,
    pub exit: i32,
    pub wall: f64,
    pub cpu_secs: f64,
    pub compile: f64,
    pub test_run: f64,
    pub units_compiled: usize,
    pub top_unit: Option<String>,
    pub compile_failed: bool,
    pub agent_session: Option<String>,
    /// Failure class (`user_code`, `toolchain`, `infra`, ...) for failed runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<crate::failure::Class>,
    /// Machine label when the run was remote. Absent for local runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// First-principles theoretical optimal wall-time floor in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theoretical_floor_secs: Option<f64>,
    /// Optimistic realistic wall-time estimate in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimistic_est_secs: Option<f64>,
}

/// Resolve saved provenance, never today's configured backend. Older clients
/// used the exact backend label `hosted` for managed-service runs. Other remote
/// labels (SSH destinations, AWS machines) do not imply managed service use.
pub(crate) fn execution_place<'a>(place: Option<&'a str>, remote: Option<&str>) -> &'a str {
    match place {
        Some(p @ ("local" | "remote" | "hosted")) => p,
        _ => match remote {
            Some("hosted") => "hosted",
            Some(_) => "remote",
            None => "local",
        },
    }
}

pub fn load_units(run_dir: &Path) -> Vec<Unit> {
    let Ok(s) = std::fs::read_to_string(run_dir.join("units.jsonl")) else {
        return Vec::new();
    };
    s.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Units the shim never sees: cargo runs workspace members as
/// `$RUSTC_WORKSPACE_WRAPPER $RUSTC <args>`, and clippy-driver compiles
/// in-process instead of running `$RUSTC`, so `justrust clippy` recorded no
/// workspace units and reported "0 compiled". Pointing the wrapper at the
/// shim would change the units' hashes (cargo hashes the wrapper path) and
/// stop sharing artifacts with plain `cargo clippy`, so these units are
/// reconstructed from the sampled process tree instead: timing at sample
/// resolution. Phases and the front-end thread count come from our
/// clippy-driver, which does natively what the shim does for other units
/// and leaves `phases/<pid>.tsv` (the ledger, `.reuse` beside it) and
/// `phases/<pid>.driver` in the run directory. A stock driver leaves neither.
pub fn units_from_wrapper_procs(procs: &[ProcRecord], run_dir: &Path) -> Vec<Unit> {
    procs
        .iter()
        .filter(|p| p.comm == "clippy-driver")
        .filter_map(|p| {
            let args: Vec<&str> = p.cmdline.split_whitespace().collect();
            let after = |flag: &str| {
                args.iter()
                    .position(|a| *a == flag)
                    .and_then(|i| args.get(i + 1))
                    .map(|s| s.to_string())
            };
            let crate_name = after("--crate-name")?;
            let emit = args
                .iter()
                .find_map(|a| a.strip_prefix("--emit="))
                .unwrap_or_default()
                .to_owned();
            let wall = (p.last_seen - p.first_seen).max(0.0);
            let ledger = run_dir.join("phases").join(format!("{}.tsv", p.pid));
            // Like the shim, consume the ledger files so they do not pile up in the run
            // directory.
            let read = |path: std::path::PathBuf| {
                let text = std::fs::read_to_string(&path).ok();
                let _ = std::fs::remove_file(&path);
                text
            };
            let passes = read(ledger.clone())
                .map(|text| crate::shim::parse_phase_ledger(&text))
                .unwrap_or_default();
            let frontend_threads = read(ledger.with_extension("driver"))
                .and_then(|text| {
                    text.lines()
                        .find_map(|l| l.strip_prefix("frontend_threads\t")?.trim().parse().ok())
                })
                .or_else(|| {
                    args.iter()
                        .find_map(|a| a.strip_prefix("-Zthreads=")?.parse().ok())
                });
            Some(Unit {
                frontend_threads,
                phase_coverage: if passes.is_empty() {
                    ""
                } else {
                    "native-ledger"
                }
                .into(),
                passes,
                reuse: read(ledger.with_extension("tsv.reuse"))
                    .map(|text| crate::reuse::parse(&text))
                    .unwrap_or_default(),
                package: crate_name.replace('_', "-"),
                build_script: crate_name.starts_with("build_script_"),
                crate_name,
                crate_types: after("--crate-type").into_iter().collect(),
                test: args.contains(&"--test"),
                // The workspace wrapper only runs for workspace members.
                local: true,
                emit,
                // A sampled, possibly truncated command is not evidence of -C opt-level=0.
                opt_level: args
                    .iter()
                    .rev()
                    .find_map(|arg| {
                        arg.strip_prefix("-Copt-level=")
                            .or_else(|| arg.strip_prefix("opt-level="))
                            .or_else(|| arg.strip_prefix("--codegen=opt-level="))
                            .or_else(|| (*arg == "-O").then_some("3"))
                    })
                    .filter(|level| valid_unit_opt_level(level))
                    .unwrap_or("")
                    .into(),
                start: p.first_seen,
                end: p.last_seen,
                wall,
                user: p.cpu_secs,
                max_rss_mb: p.max_rss_mb,
                ..Default::default()
            })
        })
        .collect()
}

/// Units compiled by a persistent `jr-rustc --jr-resident-cargo` worker. jr-cargo
/// sends those requests over the worker socket instead of running `$RUSTC`, so the
/// shim records nothing and the run reported "0 compiled" with the whole compile
/// shown as cargo startup. Cargo's verbose `Compiling <pkg>` line still marks the
/// start; the unit ends at `Finished` (or the last cargo line). CPU and memory are
/// the worker's for this run. Only used when a resident worker was observed, and
/// never for a package the shim already recorded.
pub fn units_from_resident_output(
    procs: &[ProcRecord],
    lines: &[crate::record::OutputLine],
    recorded: &[Unit],
    traced: bool,
) -> Vec<Unit> {
    let workers: Vec<&ProcRecord> = procs
        .iter()
        .filter(|p| p.cmdline.contains("--jr-resident-cargo"))
        .collect();
    if workers.is_empty() && !traced {
        return Vec::new();
    }
    let finished = lines
        .iter()
        .find(|l| l.l.trim_start().starts_with("Finished "))
        .or(lines.last())
        .map(|l| l.t);
    let Some(finished) = finished else {
        return Vec::new();
    };
    let mut out: Vec<Unit> = Vec::new();
    for line in lines {
        let t = line.l.trim_start();
        let Some(rest) = t
            .strip_prefix("Compiling ")
            .or_else(|| t.strip_prefix("Checking "))
        else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let (Some(package), Some(version)) = (words.next(), words.next()) else {
            continue;
        };
        let Some(version) = version.strip_prefix('v') else {
            continue;
        };
        let crate_name = package.replace('-', "_");
        if recorded
            .iter()
            .chain(out.iter())
            .any(|u| u.package == package || u.crate_name == crate_name)
        {
            continue;
        }
        let manifest_dir = rest
            .split_once(" (")
            .and_then(|(_, p)| p.strip_suffix(')'))
            .unwrap_or_default()
            .to_owned();
        let wall = (finished - line.t).max(0.0);
        out.push(Unit {
            package: package.to_owned(),
            version: version.to_owned(),
            local: manifest_dir.starts_with('/'),
            manifest_dir,
            crate_name,
            incremental: true,
            phase_coverage: "resident-output".into(),
            start: line.t,
            end: line.t + wall,
            wall,
            ..Default::default()
        });
    }
    // One worker per resident unit is the common case; attribute its CPU and
    // memory only when that pairing is unambiguous.
    if out.len() == 1 && workers.len() == 1 {
        out[0].user = workers[0].cpu_secs;
        out[0].max_rss_mb = workers[0].max_rss_mb;
    }
    out
}

/// A rustc internal compiler error banner on cargo's stderr.
pub fn is_ice_line(t: &str) -> bool {
    t.starts_with("error: the compiler unexpectedly panicked")
        || t.starts_with("error: internal compiler error")
        || t.starts_with("thread 'rustc'") && t.contains("panicked at")
}

/// `rustc-ice-2026-12-05T01_10_58-3819458.txt` -> (UTC epoch secs, pid).
fn ice_file_stamp(line: &str) -> Option<(f64, i32)> {
    let i = line.find("rustc-ice-")?;
    let rest = &line[i + "rustc-ice-".len()..];
    let end = rest.find(".txt")?;
    let (stamp, pid) = rest[..end].rsplit_once('-')?;
    let t = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H_%M_%S").ok()?;
    Some((t.and_utc().timestamp() as f64, pid.parse().ok()?))
}

/// Whether a rustc of *this* run panicked. Cargo and justrust caches can
/// replay an old ICE (its `rustc-ice-<time>-<pid>.txt` note predates the run
/// and names a process this run never saw); that must not fail a passing
/// run. An ICE with no file note, a note from during the run, or a pid this
/// run observed counts.
pub fn run_compiler_panicked(lines: &[OutputLine], start: f64, procs: &[ProcRecord]) -> bool {
    let stderr: Vec<&str> = lines
        .iter()
        .filter(|l| l.s == "e")
        .map(|l| l.l.trim_start())
        .collect();
    if !stderr.iter().any(|t| is_ice_line(t)) {
        return false;
    }
    let stamps: Vec<(f64, i32)> = stderr.iter().filter_map(|t| ice_file_stamp(t)).collect();
    if stamps.is_empty() {
        return true;
    }
    // ICE file names have one-second resolution.
    stamps
        .iter()
        .any(|&(t, pid)| t >= start.floor() - 1.0 || procs.iter().any(|p| p.pid == pid))
}

/// Map rustc `-Ztime-passes` output onto frontend/codegen/link/incremental.
///
/// Passes nest, so only passes that run directly on the main thread and do not
/// contain each other are summed. LLVM optimization runs on worker threads in
/// parallel with `codegen_crate`. The main thread's wait for it shows up as
/// `finish_ongoing_codegen`.
pub fn split_passes(passes: &[Pass]) -> Option<Split> {
    let get = |n: &str| {
        passes
            .iter()
            .filter(|p| p.name == n)
            .map(|p| p.secs)
            .sum::<f64>()
    };
    let total = get("total");
    if total <= 0.0 {
        return None;
    }
    let codegen = get("codegen_crate") + get("finish_ongoing_codegen");
    let link = get("link");
    let incremental = passes
        .iter()
        .filter(|p| {
            matches!(
                p.name.as_str(),
                "incr_comp_prepare_session_directory"
                    // Wraps incr_comp_persist_dep_graph and
                    // incr_comp_persist_result_cache, so those are not added.
                    | "serialize_dep_graph"
                    | "incr_comp_garbage_collect_session_directories"
                    | "incr_comp_finalize_session_directory"
                    | "load_dep_graph"
                    | "serialize_work_products"
                    | "copy_all_cgu_workproducts_to_incr_comp_cache_dir"
            )
        })
        .map(|p| p.secs)
        .sum::<f64>();
    // Outermost phases only. `coherence_checking` runs inside
    // `type_check_crate`, and `lint_checking` and `privacy_checking_modules`
    // inside `misc_checking_3`: adding them counted that time twice and put
    // the frontend above the unit's total (serde_core: 2.72s of 2.47s).
    let frontend_parts = [
        "parse_crate",
        "expand_crate",
        "resolve_crate",
        "AST_validation",
        "misc_checking_1",
        "type_check_crate",
        "MIR_borrow_checking",
        "MIR_effect_checking",
        "misc_checking_3",
        "generate_crate_metadata",
        "drop_ast",
        "maybe_building_test_harness",
    ];
    let frontend: f64 = frontend_parts.iter().map(|n| get(n)).sum();
    let other = (total - frontend - codegen - link - incremental).max(0.0);
    Some(Split {
        frontend,
        codegen,
        link,
        incremental,
        other,
    })
}

fn sum_splits(splits: impl Iterator<Item = Split>) -> Option<Split> {
    splits.fold(None, |acc, s| {
        let a = acc.unwrap_or_default();
        Some(Split {
            frontend: a.frontend + s.frontend,
            codegen: a.codegen + s.codegen,
            link: a.link + s.link,
            incremental: a.incremental + s.incremental,
            other: a.other + s.other,
        })
    })
}

/// Seconds every unit spent in the named phases.
fn pass_secs(units: &[Unit], names: &[&str]) -> f64 {
    units
        .iter()
        .flat_map(|u| &u.passes)
        .filter(|p| names.contains(&p.name.as_str()))
        .map(|p| p.secs)
        .sum()
}

fn unit_kind(u: &Unit) -> String {
    if u.build_script {
        return "build-script".into();
    }
    if u.test {
        return "test".into();
    }
    if u.crate_types.iter().any(|t| t == "bin") {
        return "bin".into();
    }
    if u.crate_types.iter().any(|t| t == "proc-macro") {
        return "proc-macro".into();
    }
    if !u.emit.contains("link") {
        return "check".into();
    }
    "lib".into()
}

/// Split each moment of `[lo, hi]` evenly between the intervals covering it.
/// Returns (per-interval share, total time covered by at least one interval).
fn share_time(intervals: &[(f64, f64)], lo: f64, hi: f64) -> (Vec<f64>, f64) {
    let mut events: Vec<(f64, i32, usize)> = Vec::new();
    for (i, &(s, e)) in intervals.iter().enumerate() {
        let s = s.clamp(lo, hi);
        let e = e.clamp(lo, hi);
        if e > s {
            events.push((s, 1, i));
            events.push((e, -1, i));
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut active: Vec<usize> = Vec::new();
    let mut share = vec![0.0; intervals.len()];
    let mut covered = 0.0;
    let mut last = lo;
    for (t, kind, i) in events {
        if !active.is_empty() && t > last {
            let each = (t - last) / active.len() as f64;
            for &a in &active {
                share[a] += each;
            }
            covered += t - last;
        }
        last = t;
        if kind > 0 {
            active.push(i);
        } else if let Some(pos) = active.iter().position(|&a| a == i) {
            active.swap_remove(pos);
        }
    }
    (share, covered)
}

/// Report lines naming the slowest tests, when one test is a notable part of
/// the run: at least 1s and 10% of the test phase. Empty otherwise.
pub fn slow_test_lines(t: &TestStats, test_run: f64) -> Vec<String> {
    let notable = |s: f64| s >= 1.0 && s >= 0.1 * test_run;
    let shown: Vec<&TestTime> = t
        .slowest
        .iter()
        .filter(|x| notable(x.secs))
        .take(5)
        .collect();
    if shown.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!(
        "slowest tests ({} timed, {:.1}s summed; a suite cannot finish before its slowest test):",
        t.timed, t.timed_secs
    )];
    for x in shown {
        out.push(format!(
            "  {:>6.2}s  {}{}",
            x.secs,
            x.name,
            if x.passed { "" } else { " (FAILED)" }
        ));
    }
    out
}

fn keep_slowest(v: &mut Vec<TestTime>) {
    v.sort_by(|a, b| b.secs.total_cmp(&a.secs));
    v.truncate(SLOWEST_KEPT);
}

/// libtest's `running 3 tests` / `running 1 test` block opener.
fn is_libtest_running(l: &str) -> bool {
    l.strip_prefix("running ")
        .and_then(|r| r.strip_suffix(" tests").or_else(|| r.strip_suffix(" test")))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_test_result(l: &str) -> Option<(u64, u64, u64, u64, f64)> {
    let rest = l.trim().strip_prefix("test result: ")?;
    let num = |key: &str| -> u64 {
        rest.split(';')
            .find_map(|part| part.trim().strip_suffix(key).map(|n| n.trim()))
            .and_then(|n| n.rsplit(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    let secs = rest
        .rsplit("finished in ")
        .next()
        .and_then(|s| s.trim().strip_suffix('s'))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    Some((
        num(" passed"),
        num(" failed"),
        num(" ignored"),
        num(" filtered out"),
        secs,
    ))
}

/// Exit codes of a run ended by a signal (HUP, INT, KILL, TERM): it did not
/// finish, so its wall time is not the time its build takes.
pub fn signal_exit(exit: i32) -> bool {
    matches!(exit, 129 | 130 | 137 | 143)
}

/// How long after its last sample a compiler may have lived for it to count
/// as running until the run ended.
const CUT_SAMPLE_SLACK: f64 = 1.5;

/// Compilers the sampler saw that never wrote a unit record and were still
/// alive when the run ended at `end`: (crate, first seen, end).
fn cut_compiles(procs: &[ProcRecord], units: &[Unit], end: f64) -> Vec<(String, f64, f64)> {
    let mut cut: Vec<(String, f64, f64)> = Vec::new();
    for p in procs {
        if p.kind != "rustc"
            || !p.first_seen.is_finite()
            || !p.last_seen.is_finite()
            || p.last_seen + CUT_SAMPLE_SLACK < end
        {
            continue;
        }
        let mut words = p.cmdline.split_whitespace();
        let Some(name) = words
            .by_ref()
            .find(|w| *w == "--crate-name")
            .and_then(|_| words.next())
        else {
            continue;
        };
        // The same crate compiles more than once (lib, test): one that
        // finished after this process started is this process's record.
        if units
            .iter()
            .any(|u| u.crate_name == name && u.end >= p.first_seen)
        {
            continue;
        }
        // The shim and the compiler it runs are two processes of one unit.
        match cut.iter_mut().find(|c| c.0 == name) {
            Some(c) => c.1 = c.1.min(p.first_seen),
            None => cut.push((name.to_owned(), p.first_seen, end)),
        }
    }
    cut
}

#[allow(clippy::too_many_arguments)]
pub fn build(
    meta: &Meta,
    git: GitInfo,
    start: f64,
    end: f64,
    exit: i32,
    cpu_secs: f64,
    lines: &[OutputLine],
    samples: &[Sample],
    procs: &[ProcRecord],
    units: &[Unit],
    pooled_spans: &[(f64, f64)],
) -> Summary {
    // Parked Cargo workers are outside wait4's child tree. These measurements
    // overlap, so never add them. Sampled processes cover detached linkers too.
    let sampled_cpu: f64 = procs.iter().map(|p| p.cpu_secs).sum();
    let compiler_cpu: f64 = units.iter().map(|u| u.user + u.sys).sum();
    let lower_bound = sampled_cpu.max(compiler_cpu);
    let (cpu_secs, cpu_secs_note) = if lower_bound > cpu_secs {
        (
            lower_bound,
            Some(if sampled_cpu >= compiler_cpu {
                "sampled process lower bound".to_owned()
            } else {
                "compiler CPU lower bound".to_owned()
            }),
        )
    } else {
        (cpu_secs, None)
    };
    let wall = (end - start).max(0.0);
    let rel = |t: f64| (t - start).clamp(0.0, wall);

    // Units and compile window.
    let intervals: Vec<(f64, f64)> = units.iter().map(|u| (rel(u.start), rel(u.end))).collect();
    let first_unit = intervals.iter().map(|i| i.0).fold(f64::INFINITY, f64::min);
    let last_unit = intervals.iter().map(|i| i.1).fold(0.0, f64::max);
    let (shares, compile_covered) = share_time(&intervals, 0.0, wall);
    // A run ended by a signal took its compilers with it: they wrote no unit
    // record. The process sampler saw them, and that time was compiling.
    let cut = if signal_exit(exit) {
        cut_compiles(procs, units, end)
    } else {
        Vec::new()
    };
    let (first_unit, last_unit, compile_covered) = if cut.is_empty() {
        (first_unit, last_unit, compile_covered)
    } else {
        let mut all = intervals.clone();
        all.extend(cut.iter().map(|c| (rel(c.1), rel(c.2))));
        (
            all.iter().map(|i| i.0).fold(f64::INFINITY, f64::min),
            all.iter().map(|i| i.1).fold(0.0, f64::max),
            share_time(&all, 0.0, wall).1,
        )
    };

    // Lock waits: from "Blocking waiting for file lock" to the next output line.
    // Consecutive Blocking lines are one wait.
    let mut lock_wait = 0.0;
    let mut locks_waited: Vec<String> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if let Some(what) = l.l.split("Blocking waiting for file lock on ").nth(1) {
            let what = what.trim().to_owned();
            if !locks_waited.contains(&what) {
                locks_waited.push(what);
            }
            if i > 0 && lines[i - 1].l.contains("Blocking waiting for file lock") {
                continue;
            }
            let next = lines[i + 1..]
                .iter()
                .find(|n| !n.l.contains("Blocking"))
                .map(|n| n.t)
                .unwrap_or(end);
            lock_wait += (next - l.t).max(0.0);
        }
    }

    // Test binaries: "Running <path>" until the next Running/Doc-tests or end.
    let mut tests = TestStats::default();
    let mut current: Option<TestBinary> = None;
    // Test processes, for the test phase: binaries may run in parallel
    // (`test_pool`), and one binary may run as several processes.
    let mut test_spans: Vec<(f64, f64)> = Vec::new();
    let mut close = |b: Option<TestBinary>, t: f64, tests: &mut TestStats| {
        if let Some(mut b) = b {
            b.wall = (rel(t) - b.start).max(0.0);
            test_spans.push((b.start, b.start + b.wall));
            if let Some(same) = tests.binaries.iter_mut().find(|x| x.name == b.name) {
                let end = (same.start + same.wall).max(b.start + b.wall);
                same.start = same.start.min(b.start);
                same.wall = end - same.start;
                same.passed += b.passed;
                same.failed += b.failed;
                same.filtered_out += b.filtered_out;
            } else {
                tests.binaries.push(b);
            }
        }
    };
    let mut first_test_line: Option<f64> = None;
    // Every `test result:` line: (binary, tests in the binary, filtered out).
    let mut results: Vec<(Option<String>, u64, u64)> = Vec::new();
    let mut orphan_spans: Vec<(f64, f64)> = Vec::new();
    // A runner line handed to the pool: (time, binary). Normally the pool
    // prints its own header later. When the hand-off fails the runner execs
    // the binary directly and its output follows with no header, so the
    // binary starts here instead.
    let mut pooled: Option<(f64, String)> = None;
    // Parallel pool output can retain only the final attempt's header.
    let mut harnesses = std::collections::HashSet::new();
    for l in lines {
        let text = l.l.trim();
        if let Some(cmd) = text
            .strip_prefix("Running `")
            .and_then(|s| s.strip_suffix('`'))
        {
            let mut words = cmd.split_whitespace().skip(1).peekable();
            if words.next() == Some(crate::test_runner::SUBCOMMAND) {
                let pool = words
                    .next_if(|s| s.starts_with(crate::test_pool::POOL_ARG))
                    .is_some();
                if let Some(exe) = words.next() {
                    if pool {
                        pooled = Some((l.t, crate::sys::last_component(exe).to_owned()));
                    }
                    // Only unambiguous single-path headers identify a harness.
                    // Do not mistake a path containing spaces for its prefix.
                    if meta.subcommand == "test"
                        && l.s == "e"
                        && words.next().is_none()
                        && Path::new(exe).is_absolute()
                    {
                        harnesses.insert(exe);
                    }
                }
            }
        }
        if current.is_none()
            && is_libtest_running(text)
            && let Some((t, name)) = pooled.take()
        {
            let start = rel(t);
            first_test_line = Some(first_test_line.map_or(start, |f: f64| f.min(start)));
            current = Some(TestBinary {
                name,
                start,
                ..Default::default()
            });
        }
        // Test binaries appear as `Running unittests src/lib.rs (target/.../x-hash)`
        // or, with verbose output, as "Running `/.../deps/x-hash args`". Verbose
        // cargo also prints "Running `rustc ...`" for compiler invocations.
        let running_test = text.strip_prefix("Running ").and_then(|r| {
            if let Some(cmd) = r.strip_prefix('`') {
                let mut words = cmd.trim_end_matches('`').split_whitespace();
                let mut exe = words.next()?;
                // Through `test_runner`: `justrust __test-runner <binary> ...`.
                // With `--pool=`, cargo handed the binary to the test pool,
                // which prints its own header when the binary has run.
                let mut peek = words.clone();
                if peek.next() == Some(crate::test_runner::SUBCOMMAND) {
                    words = peek;
                    exe = words.next()?;
                    // An explicit runner identifies a test independently of
                    // Cargo's output layout. Forked Cargo puts test binaries
                    // under target/debug/build/<package>/<hash>/out, not deps.
                    return (!exe.starts_with(crate::test_pool::POOL_ARG)).then_some(exe);
                }
                let is_test = crate::sys::has_dir(exe, "deps") && {
                    let name = crate::sys::program_name(exe.as_ref());
                    name != "rustc" && !name.contains("rustdoc")
                };
                is_test.then_some(exe)
            } else {
                r.ends_with(')').then_some(r)
            }
        });
        if let Some(rest) = running_test.or_else(|| text.strip_prefix("Doc-tests ")) {
            pooled = None;
            close(current.take(), l.t, &mut tests);
            let t = rel(l.t);
            first_test_line = Some(first_test_line.map_or(t, |f: f64| f.min(t)));
            let name = rest
                .rsplit('(')
                .next()
                .map(|s| s.trim_end_matches(')'))
                .map(crate::sys::last_component)
                .unwrap_or(rest)
                .to_owned();
            let name = if text.starts_with("Doc-tests") {
                format!("doctest {rest}")
            } else {
                name
            };
            current = Some(TestBinary {
                name,
                start: rel(l.t),
                ..Default::default()
            });
        } else if let Some((name, secs, passed)) = crate::test_runner::parse_timed_line(text) {
            tests.timed += 1;
            tests.timed_secs += secs;
            tests.slowest.push(TestTime {
                name: name.to_owned(),
                binary: current.as_ref().map(|b| b.name.clone()).unwrap_or_default(),
                secs,
                passed,
            });
            if tests.slowest.len() >= 4 * SLOWEST_KEPT {
                keep_slowest(&mut tests.slowest);
            }
        } else if let Some((p, f, ig, fo, secs)) = parse_test_result(text) {
            results.push((
                current.as_ref().map(|b| b.name.clone()),
                p + f + ig + fo,
                fo,
            ));
            tests.passed += p;
            tests.failed += f;
            tests.ignored += ig;
            tests.filtered_out += fo;
            tests.libtest_secs += secs;
            if let Some(b) = current.as_mut() {
                b.passed += p;
                b.failed += f;
                b.filtered_out += fo;
                let t = l.t;
                close(current.take(), t, &mut tests);
            } else if secs > 0.0 {
                // No open binary: an earlier nested result (a test that ran
                // its own binary as a child) closed it. libtest's own
                // duration still bounds when this run started.
                let end = rel(l.t);
                orphan_spans.push(((end - secs).max(0.0), end));
            }
        }
    }
    close(current.take(), end, &mut tests);
    // A nested child closes the header, then the parent's unfiltered result
    // follows without a header. Only match within that block: an unrelated
    // binary or a later pool group can have exactly the same apparent size.
    let mut parents = std::collections::HashSet::new();
    for (name, total, fo) in results.iter().rev() {
        if name.is_none() && *fo == 0 {
            parents.insert(*total);
        } else if *fo > 0 && parents.contains(total) {
            tests.filtered_out -= fo;
            if let Some(b) = tests
                .binaries
                .iter_mut()
                .find(|b| Some(&b.name) == name.as_ref())
            {
                b.filtered_out = b.filtered_out.saturating_sub(*fo);
            }
        }
        if name.is_some() {
            parents.clear();
        }
    }
    test_spans.extend(orphan_spans);
    keep_slowest(&mut tests.slowest);

    // Phases.
    let build_end = if units.is_empty() {
        first_test_line.unwrap_or_else(|| {
            lines
                .iter()
                .find(|l| l.l.trim_start().starts_with("Finished"))
                .map(|l| rel(l.t))
                .unwrap_or(wall)
        })
    } else {
        last_unit.max(
            lines
                .iter()
                .find(|l| l.l.trim_start().starts_with("Finished"))
                .map(|l| rel(l.t))
                .unwrap_or(last_unit),
        )
    };
    // A run killed in its first compile has no unit record, but it was
    // compiling from when the sampler first saw that compiler.
    let startup = if units.is_empty() && cut.is_empty() {
        build_end
    } else {
        first_unit.min(build_end)
    };
    let startup_lock = lock_wait.min(startup);
    // Each record tracks one PID + process start tick. Its first and last
    // observations bound that harness's lifetime on the recorder clock.
    // Do not bridge distinct processes or extrapolate a polling interval.
    test_spans.extend(
        procs
            .iter()
            .filter(|p| {
                p.kind == "target-binary"
                    && p.cmdline
                        .split_whitespace()
                        .next()
                        .is_some_and(|exe| harnesses.contains(exe))
                    && p.first_seen.is_finite()
                    && p.last_seen.is_finite()
                    && p.last_seen > p.first_seen
            })
            .map(|p| (rel(p.first_seen), rel(p.last_seen))),
    );
    // Pooled processes may retry in isolation without replaying their output.
    // Union their observed lifetimes with log and sampler evidence, never
    // charging overlapping tests or a concurrent build twice.
    test_spans.extend(
        pooled_spans
            .iter()
            .filter(|(a, b)| a.is_finite() && b.is_finite() && b > a)
            .map(|&(a, b)| (rel(a), rel(b))),
    );
    let test_run = share_time(&test_spans, build_end, wall).1;
    let build_window = (build_end - startup).max(0.0);
    let compile = compile_covered.min(build_window);
    let phases = Phases {
        startup: startup - startup_lock,
        lock_wait: startup_lock,
        compile,
        build_gaps: (build_window - compile).max(0.0),
        test_run,
        tail: (wall - build_end - test_run).max(0.0),
    };
    let gaps = crate::gaps::attribute(units, procs, start, startup, build_end);

    // Units.
    let mut stats = UnitStats {
        opt_level: observed_opt_level(units.iter().map(|u| u.opt_level.as_str()))
            .map(str::to_owned),
        compiled: units.len(),
        cut: cut.iter().map(|c| c.0.clone()).collect(),
        local: units.iter().filter(|u| u.local && !u.build_script).count(),
        dependencies: units.iter().filter(|u| !u.local && !u.build_script).count(),
        build_scripts: units.iter().filter(|u| u.build_script).count(),
        fresh: lines
            .iter()
            .filter(|l| l.l.trim_start().starts_with("Fresh "))
            .count(),
        rustc_cpu_secs: units.iter().map(|u| u.user + u.sys).sum(),
        rustc_wall_sum: units.iter().map(|u| u.wall).sum(),
        with_pass_timings: units.iter().filter(|u| !u.passes.is_empty()).count(),
        phase_split: sum_splits(units.iter().filter_map(|u| split_passes(&u.passes))),
        phase_wall_secs: units
            .iter()
            .filter(|u| split_passes(&u.passes).is_some())
            .map(|u| u.wall)
            .sum(),
        proc_macro_secs: pass_secs(units, &["expand_proc_macro"]),
        llvm_thread_secs: pass_secs(units, &["LLVM_module_optimize", "LLVM_module_codegen"]),
        depcache_hits: units
            .iter()
            .filter(|u| matches!(u.depcache.as_str(), "hit" | "remote" | "peer" | "prebuilt"))
            .count(),
        depcache_remote_hits: units.iter().filter(|u| u.depcache == "remote").count(),
        depcache_peer_hits: units.iter().filter(|u| u.depcache == "peer").count(),
        depcache_prebuilt_hits: units.iter().filter(|u| u.depcache == "prebuilt").count(),
        depcache_misses: units.iter().filter(|u| u.depcache == "miss").count(),
        depcache_saved_secs: units
            .iter()
            .filter(|u| u.depcache != "local")
            .filter_map(|u| u.depcache_saved_secs)
            .sum(),
        localcache_hits: units.iter().filter(|u| u.depcache == "local").count(),
        localcache_misses: units.iter().filter(|u| u.depcache == "local-miss").count(),
        localcache_saved_secs: units
            .iter()
            .filter(|u| u.depcache == "local")
            .filter_map(|u| u.depcache_saved_secs)
            .sum(),
        full_rebuild_lines: full_rebuild_lines(units),
        depcache_miss_secs: units
            .iter()
            .filter(|u| u.depcache == "miss")
            .map(|u| u.wall)
            .sum(),
        depcache_miss_env: {
            let mut v: Vec<String> = units
                .iter()
                .filter(|u| u.depcache == "miss")
                .flat_map(|u| u.keyed_env.iter().cloned())
                .collect();
            v.sort();
            v.dedup();
            v
        },
        depcache_miss_why: {
            let mut m: std::collections::BTreeMap<&str, (usize, f64)> = Default::default();
            for u in units
                .iter()
                .filter(|u| u.depcache == "miss" && !u.depcache_why.is_empty())
            {
                let e = m
                    .entry(crate::depcache_why::category(&u.depcache_why))
                    .or_default();
                e.0 += 1;
                e.1 += u.wall;
            }
            let mut v: Vec<(String, usize, f64)> = m
                .into_iter()
                .map(|(k, (n, s))| (k.to_owned(), n, (s * 10.0).round() / 10.0))
                .collect();
            v.sort_by(|a, b| b.2.total_cmp(&a.2));
            v
        },
    };
    stats.rustc_cpu_secs = (stats.rustc_cpu_secs * 100.0).round() / 100.0;

    let mut top: Vec<UnitBreakdown> = units
        .iter()
        .zip(&shares)
        .map(|(u, &share)| {
            let mut passes: Vec<Pass> = u
                .passes
                .iter()
                .filter(|p| {
                    !matches!(
                        p.name.as_str(),
                        "total" | "link" | "link_crate" | "link_binary"
                    )
                })
                .cloned()
                .collect();
            passes.sort_by(|a, b| b.secs.total_cmp(&a.secs));
            passes.truncate(8);
            UnitBreakdown {
                name: if u.test {
                    format!("{} (test)", u.crate_name)
                } else {
                    u.crate_name.clone()
                },
                kind: unit_kind(u),
                local: u.local,
                start: rel(u.start),
                wall: u.wall,
                wall_share: share,
                cpu: u.user + u.sys,
                max_rss_mb: u.max_rss_mb,
                frontend_threads: u.frontend_threads,
                rmeta_secs: u.rmeta_secs,
                split: split_passes(&u.passes),
                top_passes: passes,
                source_lines: (u.local && u.wall >= GIANT_UNIT_SECS && !u.build_script)
                    .then(|| count_rust_lines(&Path::new(&u.manifest_dir).join("src")))
                    .flatten(),
            }
        })
        .collect();
    top.sort_by(|a, b| b.wall_share.total_cmp(&a.wall_share));
    top.truncate(12);

    let link = LinkStats {
        linker_processes: procs.iter().filter(|p| p.kind == "linker").count(),
        linker_cpu_secs: procs
            .iter()
            .filter(|p| p.kind == "linker")
            .map(|p| p.cpu_secs)
            .sum(),
        link_pass_secs: units
            .iter()
            .flat_map(|u| &u.passes)
            .filter(|p| p.name == "link")
            .map(|p| p.secs)
            .sum::<f64>()
            + 0.0,
    };

    // Resources. Skip the baseline sample.
    let s = if samples.len() > 1 {
        &samples[1..]
    } else {
        samples
    };
    let n = s.len().max(1) as f64;
    let resources = Resources {
        avg_build_cores: if wall > 0.0 { cpu_secs / wall } else { 0.0 },
        peak_build_cores: s.iter().map(|x| x.build_cores).fold(0.0, f64::max),
        peak_build_rss_mb: s.iter().map(|x| x.build_rss_mb).fold(0.0, f64::max),
        peak_unit_rss_mb: units.iter().map(|u| u.max_rss_mb).fold(0.0, f64::max),
        min_mem_available_mb: s
            .iter()
            .map(|x| x.mem_available_mb)
            .filter(|&m| m > 0)
            .min()
            .unwrap_or(0),
        avg_other_cores: s
            .iter()
            .map(|x| (x.sys_cores - x.build_cores).max(0.0))
            .sum::<f64>()
            / n,
        max_foreign_rustc: s.iter().map(|x| x.foreign_rustc_procs).max().unwrap_or(0),
        psi_cpu_secs: s.iter().map(|x| x.psi_cpu_ms).sum::<f64>() / 1000.0,
        psi_mem_secs: s.iter().map(|x| x.psi_mem_ms).sum::<f64>() / 1000.0,
        psi_io_secs: s.iter().map(|x| x.psi_io_ms).sum::<f64>() / 1000.0,
        psi_unavailable: !samples.is_empty() && samples.iter().all(|x| x.psi_unavailable),
    };

    // Diagnostics. "error: test failed" and "error: N target failed" are test
    // failures, not compile errors.
    let mut diagnostics = Diagnostics::default();
    for l in lines {
        let t = l.l.trim_start();
        if t.starts_with("error[E") || (t.starts_with("error:") && is_compile_error(t)) {
            diagnostics.compile_errors += 1;
            if diagnostics.first_error.is_none() {
                diagnostics.first_error = Some(t.chars().take(200).collect());
            }
        } else if t.starts_with("warning:")
            && !t.contains("generated")
            && !t.starts_with("warning: unused manifest key")
        {
            diagnostics.warnings += 1;
        }
    }
    diagnostics.compiler_panicked = run_compiler_panicked(lines, start, procs);
    // Nested compiler probes can fail intentionally inside successful tests or
    // build scripts. Preserve their records and diagnostics, but only classify
    // the outer command as a compile failure when that command failed too.
    diagnostics.compile_failed = exit != 0
        && (units.iter().any(|u| u.exit != 0)
            || lines.iter().any(|l| l.l.contains("could not compile")));
    // A compiler that dies on an environment fault (disk full, OOM) prints no
    // `error:` line. Surface the fault instead of "0 errors".
    if diagnostics.compile_failed && diagnostics.compile_errors == 0 {
        diagnostics.environment_fault = lines.iter().find_map(|l| environment_fault(&l.l));
    }
    {
        let stderr: Vec<&str> = lines
            .iter()
            .filter(|l| l.s == "e")
            .map(|l| l.l.as_str())
            .collect();
        let unit_exits: Vec<i32> = units.iter().map(|u| u.exit).filter(|&c| c != 0).collect();
        diagnostics.failure = crate::failure::classify_command(
            &meta.args,
            &crate::failure::Input {
                exit,
                subcommand: &meta.subcommand,
                lines: &stderr,
                compile_failed: diagnostics.compile_failed,
                compile_errors: diagnostics.compile_errors,
                environment_fault: diagnostics.environment_fault.as_deref(),
                tests_failed: tests.failed,
                unit_exits: &unit_exits,
                units_ran: units.len(),
            },
        );
    }

    let rebuild_reasons = lines
        .iter()
        .filter_map(|l| parse_dirty(&l.l))
        .collect::<Vec<_>>();

    let theoretical_floor = Some(crate::theoretical::compute(
        &meta.subcommand,
        &meta.args,
        &git,
        &stats,
        &phases,
        &tests,
    ));
    Summary {
        client_version: Some(crate::update::VERSION.into()),
        id: meta.id.clone(),
        args: meta.args.clone(),
        subcommand: meta.subcommand.clone(),
        cwd: meta.cwd.clone(),
        git,
        agent_session: meta.agent_session.clone(),
        start,
        wall,
        exit,
        cpu_secs,
        savings: None,
        cpu_secs_note,
        measurement_coverage: Some(measurement_coverage(samples, procs)),
        ncpu: meta.ncpu,
        phases,
        gaps,
        units: stats,
        dashboard_profile: Some(crate::dashboard::DashboardProfile::recorded(units)),
        top_units: top,
        link,
        tests,
        resources,
        diagnostics,
        rebuild_reasons,
        all_units: units.len(),
        slot: meta.slot.clone(),
        locks_waited,
        sched: None,
        remote: None,
        place: meta.place.clone(),
        split_hints: Vec::new(),
        toolchain: meta.toolchain.clone(),
        route: meta.route.clone(),
        early: None,
        e2e: None,
        theoretical_floor,
        prebuild: None,
        resident: None,
        lock_holders: Vec::new(),
        cutoff_skips: Vec::new(),
    }
}

impl Summary {
    /// Apply jr-cargo's cutoff log: remember the skipped units and drop one
    /// dependency-driven `Dirty` reason per skip, since those units never ran.
    pub(crate) fn apply_cutoff_log(&mut self, log: &str) {
        for line in log.lines() {
            let Some(desc) = line.strip_prefix("skip ") else {
                continue;
            };
            // `<package> <mode> <target>[\t<iface|items>]` (older jr-cargo: no kind).
            let desc = match desc.trim().split_once('\t') {
                Some((d, kind)) => format!("{} [{}]", d.trim(), kind.trim()),
                None => desc.trim().to_owned(),
            };
            if let Some(pkg) = desc.split_whitespace().next()
                && let Some(i) = self.rebuild_reasons.iter().position(|r| {
                    r.package == pkg
                        && (r.reason.starts_with("the dependency ")
                            || r.reason.starts_with("info of dependency"))
                })
            {
                self.rebuild_reasons.remove(i);
            }
            self.cutoff_skips.push(desc);
        }
    }
}

/// Parse cargo's `Dirty <pkg> v<ver> (...): <reason>` line.
fn parse_dirty(line: &str) -> Option<RebuildReason> {
    let rest = line.trim_start().strip_prefix("Dirty ")?;
    let package = rest.split_whitespace().next()?.to_owned();
    let (_, reason) = rest.split_once(": ")?;
    // Drop the trailing "(1791435000.83s, 58ms after last build at ...)" detail.
    let reason = match reason.find(" (") {
        Some(i) if reason[i..].contains("after last build") => &reason[..i],
        _ => reason,
    };
    Some(RebuildReason {
        package,
        reason: reason.to_owned(),
    })
}

/// A build-environment failure named in compiler output, not a code error.
fn environment_fault(line: &str) -> Option<String> {
    const FAULTS: &[(&str, &str)] = &[
        ("No space left on device", "disk full"),
        ("Disk quota exceeded", "disk quota exceeded"),
        ("memory allocation of", "out of memory"),
        ("Cannot allocate memory", "out of memory"),
        (
            "signal: 9, SIGKILL",
            "compiler killed (SIGKILL, likely OOM)",
        ),
    ];
    FAULTS
        .iter()
        .find(|(needle, _)| line.contains(needle))
        .map(|(_, what)| (*what).to_string())
}

fn is_compile_error(t: &str) -> bool {
    !(t.starts_with("error: test failed")
        || t.contains("target failed")
        || t.contains("targets failed")
        || t.starts_with("error: could not compile")
        || t.starts_with("error: aborting due to")
        || t.starts_with("error: process didn't exit successfully")
        || t.starts_with("error: no test target")
        || t.starts_with("error: Recipe"))
}

pub(crate) fn valid_unit_opt_level(level: &str) -> bool {
    matches!(level, "0" | "1" | "2" | "3" | "s" | "z")
}

fn observed_opt_level<'a>(levels: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut known = levels.filter(|level| valid_unit_opt_level(level));
    let first = known.next()?;
    Some(if known.any(|level| level != first) {
        "mixed"
    } else {
        first
    })
}

#[cfg(test)]
#[test]
fn a_run_that_reused_a_prebuild_names_it_and_is_estimated_as_a_build() {
    let mut pre = Summary {
        id: "20261127-001850999-119917-pre".into(),
        subcommand: "test".into(),
        wall: 5.1,
        ..Default::default()
    };
    pre.units.compiled = 2;
    pre.units.local = 2;
    pre.units.fresh = 182;
    pre.units.rustc_wall_sum = 6.0;
    pre.phases.compile = 4.4;
    let fresh = || {
        let mut s = Summary {
            subcommand: "test".into(),
            ..Default::default()
        };
        s.units.fresh = 184;
        s.theoretical_floor = Some(crate::theoretical::compute(
            &s.subcommand,
            &s.args,
            &s.git,
            &s.units,
            &s.phases,
            &s.tests,
        ));
        s
    };
    let mut s = fresh();
    let before = s.theoretical_floor.clone().unwrap().optimistic_est_secs;
    s.credit_prebuild(&pre.id, 3.53, Some(&pre));
    let p = s.prebuild.clone().unwrap();
    assert_eq!((p.compiled, p.local, p.recorded), (2, 2, true));
    assert_eq!((p.wait_secs, p.compile_secs, p.wall), (3.53, 4.4, 5.1));
    // The run's own units stay what it measured: nothing compiled here.
    assert_eq!((s.units.compiled, s.units.fresh), (0, 184));
    // Estimated as the incremental build the request was, not as a no-op.
    let after = s.theoretical_floor.clone().unwrap().optimistic_est_secs;
    assert!(before < 0.2 && after > 0.6, "{before} {after}");
    let footer = s.agent_footer(&Default::default());
    assert!(
        footer.contains(
            "  prebuilt prebuild 20261127-001850999-119917-pre compiled 2 units (2 local) \
             in 4.4s for this request; this run waited 3.5s for it"
        ),
        "{footer}"
    );
    // An unreadable prebuild record: named, the wait kept, estimate untouched.
    let mut s = fresh();
    s.credit_prebuild("gone-pre", 0.0, None);
    assert!(!s.prebuild.as_ref().unwrap().recorded);
    assert_eq!(
        s.theoretical_floor.as_ref().unwrap().optimistic_est_secs,
        before
    );
    assert!(
        s.agent_footer(&Default::default())
            .contains("prebuild gone-pre compiled these units; it had finished before this run")
    );
    // A run that compiled for itself keeps its own estimate.
    let mut s = fresh();
    s.units.compiled = 1;
    s.units.local = 1;
    let own = crate::theoretical::compute(
        &s.subcommand,
        &s.args,
        &s.git,
        &s.units,
        &s.phases,
        &s.tests,
    );
    s.theoretical_floor = Some(own.clone());
    s.credit_prebuild(&pre.id, 1.0, Some(&pre));
    assert_eq!(s.theoretical_floor, Some(own.clone()));
    s.credit_join(&pre);
    assert_eq!(s.theoretical_floor, Some(own));
    // A run that waited in a slot for the identical build and compiled
    // nothing is estimated as that build, with no prebuild claimed.
    let mut s = fresh();
    s.credit_join(&pre);
    assert!(s.prebuild.is_none());
    assert!(s.theoretical_floor.as_ref().unwrap().optimistic_est_secs > 0.6);
    assert_eq!((s.units.compiled, s.units.fresh), (0, 184));
    // Old records read as before.
    let old: Summary = serde_json::from_str(&serde_json::to_string(&fresh()).unwrap()).unwrap();
    assert!(old.prebuild.is_none());
    assert!(
        !serde_json::to_string(&fresh())
            .unwrap()
            .contains("prebuild")
    );
}

#[cfg(test)]
#[test]
fn operation_history_preserves_identity_without_substituting_current_defaults() {
    let run = Summary {
        client_version: Some("0.1.0-alpha.47".into()),
        toolchain: Some("jr-ac20de5e7921".into()),
        ..Default::default()
    };
    let index = run.index_entry();
    assert_eq!(index.client_version.as_deref(), Some("0.1.0-alpha.47"));
    assert_eq!(index.toolchain_version.as_deref(), Some("0.1.0"));
    assert_eq!(recorded_toolchain_label("jr-unknown"), "jr-unknown");
    let legacy = Summary::default().index_entry();
    assert!(legacy.toolchain_version.is_none() && legacy.client_version.is_none());
}

#[cfg(test)]
#[test]
fn observed_levels_ignore_unknown_units() {
    for (levels, expected) in [
        (vec!["", "unknown", "mixed"], None),
        (vec!["s", "", "s"], Some("s")),
        (vec!["0", "3", "0"], Some("mixed")),
    ] {
        assert_eq!(observed_opt_level(levels.into_iter()), expected);
    }
}

impl UnitStats {
    /// `, depcache 40 hit/3 miss (original ~12.3s of rustc)`, or empty when unused.
    pub fn depcache_line(&self) -> String {
        if self.depcache_hits + self.depcache_misses == 0 {
            return self.localcache_line();
        }
        let saved = if self.depcache_hits > 0 {
            format!(" (original ~{:.1}s of rustc)", self.depcache_saved_secs)
        } else {
            String::new()
        };
        let tiers: Vec<String> = [
            (self.depcache_prebuilt_hits, "prebuilt"),
            (self.depcache_remote_hits, "remote"),
            (self.depcache_peer_hits, "peer"),
        ]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, t)| format!("{n} {t}"))
        .collect();
        let remote = if tiers.is_empty() {
            String::new()
        } else {
            format!(" ({})", tiers.join(", "))
        };
        format!(
            ", depcache {} hit{remote}/{} miss{saved}",
            self.depcache_hits, self.depcache_misses
        ) + &self.localcache_line()
    }

    /// `, localcache 3 hit/1 miss (original ~4.2s of rustc)`, or empty when unused.
    pub fn localcache_line(&self) -> String {
        if self.localcache_hits + self.localcache_misses == 0 {
            return String::new();
        }
        let saved = if self.localcache_hits > 0 {
            format!(" (original ~{:.1}s of rustc)", self.localcache_saved_secs)
        } else {
            String::new()
        };
        format!(
            ", localcache {} hit/{} miss{saved}",
            self.localcache_hits, self.localcache_misses
        )
    }
}

/// Immutable published IDs from the toolchain release ledger. Keep unknown pins
/// intact so a newer service or dashboard can resolve them without guessing.
pub(crate) fn recorded_toolchain_label(pin: &str) -> String {
    match pin {
        "jr-ac20de5e7921" => "0.1.0",
        "jr-3e0f2d191587ef643cf715108034403ebd526178" => "0.1.2",
        "jr-7f9af92aeb1f3588a3dc40546bddb9262dffd0a9" => "0.1.3",
        "jr-07e0df7e7efa971e7c02701e3eb8ff9a63b3e9fa" => "0.1.4",
        "jr-4f130cf20aa90de08dc3bcd56da7fd9771dc762f" => "0.1.5",
        other => other,
    }
    .to_owned()
}

impl Summary {
    /// This run waited for, or followed, the prebuild `run_id` of its units
    /// (`pre`: that run's record, when readable). Name it, and estimate the
    /// request as the build it was: the units had to be compiled for it,
    /// whichever process ran the compiler.
    pub fn credit_prebuild(&mut self, run_id: &str, wait_secs: f64, pre: Option<&Summary>) {
        let mut reuse = PrebuildReuse {
            run_id: run_id.to_owned(),
            wait_secs,
            ..Default::default()
        };
        if let Some(p) = pre {
            reuse.recorded = true;
            reuse.compiled = p.units.compiled;
            reuse.local = p.units.local;
            reuse.compile_secs = p.phases.compile;
            reuse.rustc_wall_sum = p.units.rustc_wall_sum;
            reuse.wall = p.wall;
            reuse.resident = p.resident.clone();
            self.estimate_as_built_by(p);
        }
        self.prebuild = Some(reuse);
    }

    /// This run waited in a slot for `joined`, the identical build another
    /// run had started (`SlotInfo::joined_run`), and then found its units
    /// Fresh. Estimate it as that build: the request needed those units.
    pub fn credit_join(&mut self, joined: &Summary) {
        self.estimate_as_built_by(joined);
    }

    /// Recompute the estimate with the units `p` compiled, when this run
    /// compiled none because `p` had just compiled them for it.
    fn estimate_as_built_by(&mut self, p: &Summary) {
        {
            if self.units.compiled == 0 && p.units.compiled > 0 {
                let mut units = self.units.clone();
                units.compiled = p.units.compiled;
                units.local = p.units.local;
                units.dependencies = p.units.dependencies;
                units.build_scripts = p.units.build_scripts;
                units.fresh = p.units.fresh;
                units.depcache_misses = p.units.depcache_misses;
                units.full_rebuild_lines = p.units.full_rebuild_lines;
                units.opt_level = p.units.opt_level.clone().or(units.opt_level);
                self.theoretical_floor = Some(crate::theoretical::compute(
                    &self.subcommand,
                    &self.args,
                    &self.git,
                    &units,
                    &self.phases,
                    &self.tests,
                ));
            }
        }
    }

    /// The report line for [`Summary::prebuild`].
    fn prebuild_line(&self) -> Option<String> {
        let p = self.prebuild.as_ref()?;
        let waited = if p.wait_secs >= 0.05 {
            format!("this run waited {:.1}s for it", p.wait_secs)
        } else {
            "it had finished before this run".to_owned()
        };
        Some(if !p.recorded {
            format!("prebuild {} compiled these units; {waited}", p.run_id)
        } else {
            format!(
                "prebuild {} compiled {} units ({} local) in {:.1}s for this request; {waited}",
                p.run_id, p.compiled, p.local, p.compile_secs
            )
        })
    }

    /// Class and short reason of a failed run, as reported to run history.
    pub fn failure_wire(&self) -> Option<crate::failure::Wire> {
        self.diagnostics
            .failure
            .as_ref()
            .map(|f| crate::failure::wire(f, self.diagnostics.compile_errors, self.tests.failed))
    }

    pub fn index_entry(&self) -> IndexEntry {
        IndexEntry {
            client_version: self.client_version.clone(),
            toolchain_version: self.toolchain.as_deref().map(recorded_toolchain_label),
            id: self.id.clone(),
            start: self.start,
            cwd: self.cwd.clone(),
            args: self.args.clone(),
            exit: self.exit,
            wall: self.wall,
            cpu_secs: self.cpu_secs,
            compile: self.phases.compile,
            test_run: self.phases.test_run,
            units_compiled: self.units.compiled,
            top_unit: self.top_units.first().map(|u| u.name.clone()),
            compile_failed: self.diagnostics.compile_failed,
            agent_session: self.agent_session.clone(),
            failure: self.diagnostics.failure.as_ref().map(|f| f.class),
            remote: self.remote.as_ref().map(|r| r.machine.clone()),
            place: Some(
                execution_place(
                    self.place.as_deref(),
                    self.remote.as_ref().map(|r| r.machine.as_str()),
                )
                .into(),
            ),
            // A run ended by a signal did not do the build the estimate is
            // for: there is nothing to score it against.
            theoretical_floor_secs: self
                .theoretical_floor
                .as_ref()
                .map(|f| f.total_secs)
                .filter(|_| !signal_exit(self.exit)),
            optimistic_est_secs: self
                .theoretical_floor
                .as_ref()
                .map(|f| f.optimistic_est_secs)
                .filter(|&v| v > 0.0 && !signal_exit(self.exit)),
        }
    }

    /// Compact status block printed after agent-mode runs.
    pub fn agent_footer(&self, hidden: &crate::agent_output::Hidden) -> String {
        let mut out = String::from("\n");
        let verdict = if self.diagnostics.compiler_panicked && self.exit == 0 {
            "FAILED: the compiler panicked (ICE) even though cargo exited 0; do not trust this result, see the ICE above".to_owned()
        } else if let (true, Some(fault)) = (
            self.diagnostics.compile_failed,
            self.diagnostics.environment_fault.as_ref(),
        ) {
            format!("FAILED: build environment fault, not a code error ({fault})")
        } else if self.diagnostics.compile_failed {
            format!(
                "FAILED to compile ({} error{})",
                self.diagnostics.compile_errors,
                if self.diagnostics.compile_errors == 1 {
                    ""
                } else {
                    "s"
                }
            )
        } else if self.tests.failed > 0 {
            format!(
                "FAILED: {} of {} tests failed",
                self.tests.failed,
                self.tests.passed + self.tests.failed
            )
        } else if self.exit != 0 {
            match self.units.cut.as_slice() {
                [] => format!("FAILED (exit {})", self.exit),
                [one] => format!("FAILED (exit {}), killed while compiling {one}", self.exit),
                [one, rest @ ..] => format!(
                    "FAILED (exit {}), killed while compiling {one} and {} more",
                    self.exit,
                    rest.len()
                ),
            }
        } else if self.tests.has_results() {
            let mut v = format!(
                "ok: {} test{} passed",
                self.tests.passed,
                if self.tests.passed == 1 { "" } else { "s" }
            );
            if self.tests.passed == 0 && self.tests.filtered_out > 0 {
                v = "ok, but 0 tests matched the filter".to_owned();
            }
            v
        } else if let Some(status) = self.compile_only_status() {
            status.to_owned()
        } else {
            "ok".to_owned()
        };
        let verdict = match self.diagnostics.failure.as_ref() {
            Some(f)
                if f.class == crate::failure::Class::UserCode
                    && !verdict.starts_with("FAILED (exit") =>
            {
                format!("{verdict} [your code]")
            }
            Some(f) => format!("{verdict} [{}]", crate::failure::verdict_tag(f)),
            None => verdict,
        };
        out.push_str(&self.agent_report(&verdict, hidden));
        out
    }

    /// Compilation is not evidence that the resulting program was tested.
    /// Keep this derived from the recorded command so old summaries get the
    /// same truthful status without a schema or cache-key change.
    fn compile_only_status(&self) -> Option<&'static str> {
        if self.exit != 0
            || self.diagnostics.compile_failed
            || self.diagnostics.compiler_panicked
            || self.tests.has_results()
        {
            return None;
        }
        match self.subcommand.as_str() {
            "build" | "b" | "zigbuild" => Some("ok: build succeeded, tests not run"),
            "check" | "c" => Some("ok: check succeeded, tests not run"),
            "clippy" => Some("ok: lint succeeded, tests not run"),
            "test" | "t"
                if self
                    .args
                    .iter()
                    .take_while(|arg| arg.as_str() != "--")
                    .any(|arg| arg == "--no-run") =>
            {
                Some("ok: test binaries built, tests not run (--no-run)")
            }
            _ => None,
        }
    }

    /// The detailed report shown after every agent-mode run: verdict, the full
    /// wall-time breakdown, the slowest units with their compiler phases, test
    /// and resource figures, and every detected inefficiency with its cost.
    /// Bounded to roughly 20 lines. Set `JUSTRUST_REPORT=brief` for 2 lines.
    fn agent_report(&self, verdict: &str, hidden: &crate::agent_output::Hidden) -> String {
        use std::fmt::Write as _;
        let mut o = String::new();
        let findings = crate::findings::analyze(self);
        let _ = writeln!(o, "justrust: {verdict} in {:.1}s", self.wall);
        let brief = std::env::var("JUSTRUST_REPORT").as_deref() == Ok("brief");
        if brief {
            if let Some(f) = findings.first() {
                let _ = writeln!(
                    o,
                    "justrust: slowest issue: {} (~{:.1}s)",
                    f.message, f.cost_secs
                );
            }
            let _ = writeln!(o, "justrust: details `justrust show {}`", self.id);
            return o;
        }

        // Wall-time breakdown, always complete.
        let p = &self.phases;
        let mut parts = Vec::new();
        for (label, v) in [
            ("startup", p.startup),
            ("lock wait", p.lock_wait),
            ("compile", p.compile),
            ("gaps", p.build_gaps),
            ("tests", p.test_run),
            ("after", p.tail),
        ] {
            if v >= 0.01 || label == "compile" {
                parts.push(format!("{label} {v:.2}s"));
            }
        }
        let _ = writeln!(o, "  time    {}", parts.join(" | "));
        if let Some(line) = self.gaps.as_ref().and_then(|g| g.report_line(p)) {
            let _ = writeln!(o, "  idle    {line}");
        }
        if let Some(slot) = &self.slot {
            let _ = writeln!(o, "  target  {}", slot.report_line());
        }
        if let Some(tc) = &self.toolchain {
            let _ = writeln!(o, "  rustc   pinned toolchain {tc}");
        }
        if let Some(l) = self
            .early
            .as_ref()
            .and_then(|e| crate::early::report_line(e, self.diagnostics.compile_failed))
        {
            let _ = writeln!(o, "  {l}");
        }

        // Units.
        if let Some(savings) = &self.savings
            && savings.dependency_hits + savings.local_hits + savings.build_script_hits > 0
        {
            let _ = writeln!(o, "  avoided {}", savings.line());
        }
        let u = &self.units;
        let reasons = self.rebuild_summary();
        let _ = writeln!(
            o,
            "  units   {} compiled ({} local, {} deps, {} build scripts), {} fresh{}{}{}",
            u.compiled,
            u.local,
            u.dependencies,
            u.build_scripts,
            u.fresh,
            u.depcache_line(),
            if self.cutoff_skips.is_empty() {
                String::new()
            } else {
                format!(
                    ", {} cut off (dependency interface unchanged)",
                    self.cutoff_skips.len()
                )
            },
            reasons
                .map(|r| format!(". Rebuilt because: {r}"))
                .unwrap_or_default()
        );
        if let Some(l) = self.prebuild_line() {
            let _ = writeln!(o, "  prebuilt {l}");
        }
        for h in &self.lock_holders {
            let _ = writeln!(o, "  lock    waited for a file lock held by {h}");
        }
        if u.compiled > u.with_pass_timings {
            let _ = writeln!(
                o,
                "  phases  compiler timings for {}/{} compiled units; missing phase data is not zero compiler work. `justrust show {}` explains coverage",
                u.with_pass_timings, u.compiled, self.id
            );
        }
        for t in self
            .top_units
            .iter()
            .filter(|t| t.wall_share >= 0.1)
            .take(4)
        {
            let mut line = format!(
                "          {:<32} {:>6.2}s  cpu {:>5.1}s  {:>5.0} MB",
                trunc(&t.name, 32),
                t.wall_share,
                t.cpu,
                t.max_rss_mb
            );
            if let Some(sp) = &t.split {
                line.push_str(&format!(
                    "  frontend {:.2} codegen {:.2} link {:.2} incr {:.2}",
                    sp.frontend, sp.codegen, sp.link, sp.incremental
                ));
                if let Some(pass) = t.top_passes.first() {
                    line.push_str(&format!("  top {} {:.2}s", pass.name, pass.secs));
                }
            }
            let _ = writeln!(o, "{line}");
        }

        // Tests.
        let t = &self.tests;
        if t.has_results() {
            let binary_timing = if t.binaries.is_empty() {
                "binary timing unavailable".to_owned()
            } else {
                format!(
                    "{} binar{} in {:.2}s",
                    t.binaries.len(),
                    if t.binaries.len() == 1 { "y" } else { "ies" },
                    p.test_run
                )
            };
            let _ = writeln!(
                o,
                "  tests   {} passed, {} failed, {} ignored, {} filtered out, {}",
                t.passed, t.failed, t.ignored, t.filtered_out, binary_timing
            );
            for line in slow_test_lines(t, p.test_run) {
                let _ = writeln!(o, "          {line}");
            }
        }

        // Resources.
        let r = &self.resources;
        let _ = writeln!(
            o,
            "  cpu     {:.1}s total{}, avg {:.1}/peak {:.1} of {} cores; others used {:.1} cores{}",
            self.cpu_secs,
            self.cpu_secs_note
                .as_ref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default(),
            r.avg_build_cores,
            r.peak_build_cores,
            self.ncpu,
            r.avg_other_cores,
            if r.max_foreign_rustc > 0 {
                format!(
                    " ({} other rustc){}",
                    r.max_foreign_rustc,
                    self.sched
                        .as_ref()
                        .map(|s| format!(", priority weight 1000 -> {}", s.final_weight))
                        .unwrap_or_default()
                )
            } else {
                String::new()
            }
        );
        let _ = writeln!(
            o,
            "  memory  peak {:.0} MB build, {:.0} MB largest rustc, {:.1} GB free; {}",
            r.peak_build_rss_mb,
            r.peak_unit_rss_mb,
            r.min_mem_available_mb as f64 / 1024.0,
            r.stalls_line()
        );
        if hidden.warnings_hidden > 0 || hidden.warnings_shown > 0 {
            let _ = writeln!(
                o,
                "  output  {} warnings shown, {} hidden; {} progress and {} passing-test lines hidden",
                hidden.warnings_shown,
                hidden.warnings_hidden,
                hidden.progress_lines,
                hidden.passing_test_lines
            );
        }

        // Inefficiencies.
        if findings.is_empty() {
            let _ = writeln!(o, "  waste   none detected");
        } else {
            let _ = writeln!(
                o,
                "  waste   {} issue{} (estimated cost each; they can overlap):",
                findings.len(),
                if findings.len() == 1 { "" } else { "s" }
            );
            for f in findings.iter().take(6) {
                let _ = writeln!(o, "          ~{:>5.1}s  {}", f.cost_secs, f.message);
            }
            if findings.len() > 6 {
                let _ = writeln!(
                    o,
                    "          ... {} more in `justrust show`",
                    findings.len() - 6
                );
            }
        }
        let _ = writeln!(
            o,
            "  more    `justrust log {id}` full output, `justrust show {id}` full profile",
            id = self.id
        );
        o
    }

    /// Short summary of why units were rebuilt, grouped by reason.
    pub(crate) fn rebuild_summary(&self) -> Option<String> {
        if self.rebuild_reasons.is_empty() {
            return None;
        }
        let mut counts: std::collections::BTreeMap<String, Vec<&str>> = Default::default();
        for r in &self.rebuild_reasons {
            let key = if r.reason.starts_with("the dependency ") {
                r.reason
                    .split('`')
                    .nth(1)
                    .map(|d| format!("{d} changed"))
                    .unwrap_or_else(|| r.reason.clone())
            } else if r.reason.starts_with("the file ") {
                r.reason
                    .split('`')
                    .nth(1)
                    .map(|f| format!("edited {f}"))
                    .unwrap_or_else(|| r.reason.clone())
            } else if let Some(short) = unfinished_build_reason(&r.reason) {
                short.to_owned()
            } else {
                r.reason.chars().take(60).collect()
            };
            counts.entry(key).or_default().push(&r.package);
        }
        let mut v: Vec<_> = counts.into_iter().collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.1.len()));
        Some(
            v.iter()
                .take(3)
                .map(|(reason, pkgs)| {
                    if pkgs.len() == 1 {
                        format!("{} ({})", reason, pkgs[0])
                    } else {
                        format!("{} ({} crates)", reason, pkgs.len())
                    }
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    /// One-line footer printed after every recorded run.
    pub fn one_line(&self) -> String {
        let p = &self.phases;
        let mut parts = vec![format!("{:.1}s", self.wall)];
        let mut phase = |label: &str, v: f64| {
            if v >= 0.05 {
                parts.push(format!("{label} {v:.1}s"));
            }
        };
        phase("startup", p.startup);
        phase("lock", p.lock_wait);
        phase("compile", p.compile);
        phase("gaps", p.build_gaps);
        phase("tests", p.test_run);
        phase("tail", p.tail);
        let mut s = parts.join(" · ");
        if let Some(status) = self.compile_only_status() {
            s.push_str(&format!(" | {status}"));
        }
        if let Some(u) = self.top_units.first().filter(|u| u.wall_share >= 0.05) {
            s.push_str(&format!(" | top {} {:.1}s", u.name, u.wall_share));
            if let Some(sp) = &u.split {
                s.push_str(&format!(
                    " (frontend {:.1} codegen {:.1} link {:.1})",
                    sp.frontend, sp.codegen, sp.link
                ));
            }
        }
        s.push_str(&format!(
            " | cpu {:.0}s ({:.1} cores) | `justrust show {}`",
            self.cpu_secs, self.resources.avg_build_cores, self.id
        ));
        s
    }
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        let mut t: String = s.chars().take(n - 1).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod unfinished_build_tests {
    use super::*;

    #[test]
    fn cutoff_skips_drop_their_dependency_reasons_and_show_in_report() {
        let mut s = Summary::default();
        for (package, reason) in [
            ("core", "the file `src/lib.rs` has changed"),
            ("app", "the dependency `core` was rebuilt"),
            ("cli", "the dependency `core` was rebuilt"),
        ] {
            s.rebuild_reasons.push(RebuildReason {
                package: package.into(),
                reason: reason.into(),
            });
        }
        s.apply_cutoff_log("skip app Check { test: false } app\titems\nnoise\n");
        assert_eq!(
            s.cutoff_skips,
            vec!["app Check { test: false } app [items]"]
        );
        let left: Vec<_> = s
            .rebuild_reasons
            .iter()
            .map(|r| r.package.as_str())
            .collect();
        assert_eq!(left, ["core", "cli"]);
        assert!(
            s.agent_report("ok", &crate::agent_output::Hidden::default())
                .contains("1 cut off (dependency interface unchanged)")
        );
        assert!(
            !serde_json::to_string(&Summary::default())
                .unwrap()
                .contains("cutoff_skips")
        );
    }

    #[test]
    fn a_missing_output_is_reported_as_an_unfinished_build() {
        let old = "couldn't read metadata for file `target/justrust-slots/2/debug/build/justrust/2464d064e2fd6a10/out/justrust-2464d064e2fd6a10`";
        let new = "the last build of this target failed or was stopped before it finished, so `target/debug/deps/libfoo-1.rlib` does not exist";
        let mut s = Summary::default();
        for (package, reason) in [("justrust", old), ("foo", new)] {
            s.rebuild_reasons.push(RebuildReason {
                package: package.into(),
                reason: reason.into(),
            });
        }
        let line = s.rebuild_summary().unwrap();
        assert!(
            line.contains("its output is missing (its last build failed or was stopped, or the file was removed) (justrust)"),
            "{line}"
        );
        assert!(
            line.contains("its last build failed or was stopped before it finished (foo)"),
            "{line}"
        );
        assert!(!line.contains("metadata"), "{line}");
        // Other files keep cargo's words.
        assert_eq!(
            unfinished_build_reason(
                "couldn't read metadata for file `target/debug/deps/foo-1.trim-paths.json`"
            ),
            None
        );
        assert_eq!(
            unfinished_build_reason("the file `src/lib.rs` has changed"),
            None
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn execution_provenance_survives_summary_and_index_roundtrips() {
        for (place, machine, expected) in [
            (Some("hosted"), Some("fleet-17"), "hosted"),
            (Some("remote"), Some("ssh:my-box"), "remote"),
            (Some("local"), None, "local"),
            (None, Some("hosted"), "hosted"),
            (None, Some("ssh:hosted"), "remote"),
            (None, Some("aws-instance"), "remote"),
            (None, None, "local"),
            (Some("remote"), Some("hosted"), "remote"),
        ] {
            let summary = Summary {
                place: place.map(str::to_owned),
                remote: machine.map(|machine| RemoteInfo {
                    machine: machine.into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut wire = serde_json::to_value(&summary).unwrap();
            if place.is_none() {
                wire.as_object_mut().unwrap().remove("place");
            }
            let saved: Summary = serde_json::from_value(wire).unwrap();
            let index: IndexEntry =
                serde_json::from_str(&serde_json::to_string(&saved.index_entry()).unwrap())
                    .unwrap();
            assert_eq!(index.place.as_deref(), Some(expected));
            assert_eq!(execution_place(saved.place.as_deref(), machine), expected);
        }
    }

    #[test]
    fn measurement_coverage_reports_sample_gaps_and_preserves_old_unknowns() {
        let sample = |t| Sample {
            t,
            sys_cores: 0.0,
            build_cores: 0.0,
            build_rss_mb: 0.0,
            mem_available_mb: 0,
            rustc_procs: 0,
            foreign_rustc_procs: 0,
            psi_cpu_ms: 0.0,
            psi_mem_ms: 0.0,
            psi_io_ms: 0.0,
            psi_unavailable: true,
        };
        let coverage = measurement_coverage(&[sample(1.0), sample(1.2), sample(2.5)], &[]);
        assert_eq!(coverage.samples, 3);
        assert_eq!(coverage.processes, 0);
        assert_eq!(coverage.sample_span_secs, 1.5);
        assert!((coverage.max_sample_gap_secs - 1.3).abs() < 1e-9);
        let empty = measurement_coverage(&[], &[]);
        assert_eq!(empty.samples, 0);
        assert_eq!(empty.sample_span_secs, 0.0);
        let old = serde_json::to_value(Summary::default()).unwrap();
        assert!(old.get("measurement_coverage").is_none());
        let old: Summary = serde_json::from_value(old).unwrap();
        assert!(old.measurement_coverage.is_none());
    }
    use super::*;

    #[test]
    fn compile_only_commands_disclose_tests_not_run() {
        for (command, args, expected) in [
            ("build", vec![], "ok: build succeeded, tests not run"),
            ("b", vec![], "ok: build succeeded, tests not run"),
            ("zigbuild", vec![], "ok: build succeeded, tests not run"),
            ("check", vec![], "ok: check succeeded, tests not run"),
            ("clippy", vec![], "ok: lint succeeded, tests not run"),
            (
                "test",
                vec!["--no-run"],
                "ok: test binaries built, tests not run (--no-run)",
            ),
            (
                "t",
                vec!["--release", "--no-run"],
                "ok: test binaries built, tests not run (--no-run)",
            ),
        ] {
            let summary = Summary {
                subcommand: command.into(),
                args: args.into_iter().map(String::from).collect(),
                ..Default::default()
            };
            assert_eq!(summary.compile_only_status(), Some(expected));
            assert!(summary.agent_footer(&Default::default()).contains(expected));
            assert!(
                summary
                    .agent_footer(&Default::default())
                    .starts_with("\njustrust: ok:")
            );
            assert!(summary.one_line().contains(expected));
        }
    }

    #[test]
    fn compiler_panic_with_exit_zero_is_never_ok() {
        // Run 20261204-171136374-2541608: the resident compiler ICEd, the
        // fallback compile passed, cargo exited 0 and the verdict said ok.
        let mut summary = Summary {
            subcommand: "check".into(),
            ..Default::default()
        };
        summary.diagnostics.compiler_panicked = true;
        assert_eq!(summary.compile_only_status(), None);
        let footer = summary.agent_footer(&Default::default());
        assert!(
            footer.starts_with("\njustrust: FAILED: the compiler panicked"),
            "{footer}"
        );
        assert!(!summary.one_line().contains("ok:"));
        assert!(is_ice_line(
            "error: the compiler unexpectedly panicked. This is a bug"
        ));
        assert!(is_ice_line("error: internal compiler error: boom"));
        assert!(is_ice_line(
            "thread 'rustc' (3820150) panicked at compiler/rustc_errors/src/lib.rs:464:17:"
        ));
        assert!(!is_ice_line("thread 'main' panicked at src/lib.rs:1:1:"));
    }

    #[test]
    fn replayed_ice_is_ignored_but_fresh_ice_fails() {
        let line = |l: &str| OutputLine {
            t: 0.0,
            s: "e".into(),
            l: l.into(),
        };
        let note = |stamp: &str| {
            vec![
                line("error: the compiler unexpectedly panicked. This is a bug"),
                line(&format!(
                    "note: please attach the file at `/w/rustc-ice-{stamp}-3819458.txt` to your bug report"
                )),
            ]
        };
        // 2026-12-05T01:11:36Z
        let start = 1_796_433_096.2;
        assert_eq!(
            ice_file_stamp("`/w/rustc-ice-2026-12-05T01_11_36-7.txt`"),
            Some((1_796_433_096.0, 7))
        );
        // Replayed from an earlier run: older stamp, pid not seen this run.
        assert!(!run_compiler_panicked(
            &note("2026-12-05T01_10_58"),
            start,
            &[]
        ));
        // Fresh: stamped during this run.
        assert!(run_compiler_panicked(
            &note("2026-12-05T01_11_37"),
            start,
            &[]
        ));
        // Fresh: an older stamp, but from a process this run observed
        // (a long-lived compiler names the file with its own start time).
        let proc = ProcRecord {
            pid: 3819458,
            ..Default::default()
        };
        assert!(run_compiler_panicked(
            &note("2026-12-05T01_10_58"),
            start,
            &[proc]
        ));
        // No ICE file note: never assume it is stale.
        assert!(run_compiler_panicked(&note("x")[..1], start, &[]));
        assert!(!run_compiler_panicked(
            &[line("warning: unused")],
            start,
            &[]
        ));
    }

    #[test]
    fn resident_checking_line_counts_as_compiled_when_traced() {
        let line = |t: f64, l: &str| crate::record::OutputLine {
            t,
            s: "e".into(),
            l: l.into(),
        };
        let lines = vec![
            line(0.1, "    Checking kernel v0.1.0 (/w/crates/kernel)"),
            line(1.7, "    Finished `dev` profile"),
        ];
        assert!(units_from_resident_output(&[], &lines, &[], false).is_empty());
        let units = units_from_resident_output(&[], &lines, &[], true);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].package, "kernel");
        assert!(units[0].local);
    }

    #[test]
    fn compile_only_status_preserves_failures_and_real_test_results() {
        let mut summary = Summary {
            subcommand: "test".into(),
            args: vec!["--no-run".into()],
            ..Default::default()
        };
        summary.exit = 1;
        assert_eq!(summary.compile_only_status(), None);
        assert!(summary.agent_footer(&Default::default()).contains("FAILED"));
        summary.exit = 0;
        summary.diagnostics.compile_failed = true;
        assert_eq!(summary.compile_only_status(), None);
        summary.diagnostics.compile_failed = false;
        summary.tests.passed = 1;
        assert_eq!(summary.compile_only_status(), None);
        assert!(
            summary
                .agent_footer(&Default::default())
                .contains("1 test passed")
        );
        summary.tests.passed = 0;
        summary.args = vec!["--".into(), "--no-run".into()];
        assert_eq!(summary.compile_only_status(), None);
        summary.args.clear();
        assert_eq!(summary.compile_only_status(), None);
    }

    #[test]
    fn successful_test_run_ignores_nested_compile_failure() {
        for captured_errors in [false, true] {
            let mut lines = vec![OutputLine {
                t: 1.0,
                s: "o".into(),
                l: "test result: ok. 397 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out; finished in 0.39s".into(),
            }];
            if captured_errors {
                for l in [
                    "error[E0308]: mismatched types",
                    "error: could not compile `reconnect-fixture` (lib) due to 1 previous error",
                ] {
                    lines.push(OutputLine {
                        t: 0.5,
                        s: "e".into(),
                        l: l.into(),
                    });
                }
            }
            let units = [Unit {
                crate_name: "reconnect_fixture".into(),
                exit: 1,
                ..Default::default()
            }];
            let s = build(
                &Meta {
                    subcommand: "test".into(),
                    ..Default::default()
                },
                GitInfo::default(),
                0.0,
                1.1,
                0,
                0.0,
                &lines,
                &[],
                &[],
                &units,
                &[],
            );
            assert!(!s.diagnostics.compile_failed);
            assert!(!s.index_entry().compile_failed);
            assert_eq!(
                (s.tests.passed, s.tests.failed, s.tests.ignored),
                (397, 0, 3)
            );
            assert_eq!(s.all_units, 1);
            assert_eq!(units[0].exit, 1);
            assert_eq!(s.diagnostics.compile_errors, usize::from(captured_errors));
            assert_eq!(s.diagnostics.first_error.is_some(), captured_errors);
            let footer = s.agent_footer(&crate::agent_output::Hidden::default());
            assert!(footer.contains("ok: 397 tests passed"), "{footer}");
            assert!(!footer.contains("FAILED to compile"), "{footer}");
        }
    }

    #[test]
    fn recorded_hosted_disk_full_run_reports_environment_fault() {
        // Real run 20261018-211850794-3835289 (hosted builder ran out of disk).
        // Output lines and units are the recorded files, paths redacted.
        let lines: Vec<OutputLine> = include_str!("../tests/data/disk-full-output.jsonl")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let units: Vec<Unit> = include_str!("../tests/data/disk-full-units.jsonl")
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        assert!(!units.is_empty());
        let s = build(
            &Meta::default(),
            GitInfo::default(),
            0.0,
            17.9,
            101,
            0.0,
            &lines,
            &[],
            &[],
            &units,
            &[],
        );
        assert!(s.diagnostics.compile_failed);
        assert_eq!(
            s.diagnostics.environment_fault.as_deref(),
            Some("disk full")
        );
        let footer = s.agent_footer(&crate::agent_output::Hidden::default());
        assert!(footer.contains("build environment fault"), "{footer}");
        let shown = crate::runs::render(&s, std::path::Path::new("/nonexistent"));
        assert!(
            shown.contains("build environment fault: disk full"),
            "{shown}"
        );
        assert!(!shown.contains("0 errors"), "{shown}");
    }

    #[test]
    fn disk_full_compiler_crash_is_an_environment_fault_not_zero_errors() {
        let units = vec![Unit {
            crate_name: "justrust_engine".into(),
            exit: 1,
            ..Default::default()
        }];
        let lines = vec![OutputLine {
            t: 0.5,
            s: "e".into(),
            l: "rustc-LLVM ERROR: IO failure on output stream: No space left on device".into(),
        }];
        let s = build(
            &Meta::default(),
            GitInfo::default(),
            0.0,
            1.0,
            101,
            0.0,
            &lines,
            &[],
            &[],
            &units,
            &[],
        );
        assert!(s.diagnostics.compile_failed);
        assert_eq!(s.diagnostics.compile_errors, 0);
        assert_eq!(
            s.diagnostics.environment_fault.as_deref(),
            Some("disk full")
        );
        let footer = s.agent_footer(&crate::agent_output::Hidden::default());
        assert!(footer.contains("build environment fault"), "{footer}");
        assert!(footer.contains("disk full"), "{footer}");
        assert!(!footer.contains("0 errors"), "{footer}");
    }

    #[test]
    fn agent_report_exposes_missing_compiler_phase_coverage() {
        let units = [Unit {
            crate_name: "example".into(),
            start: 0.1,
            end: 1.0,
            wall: 0.9,
            ..Default::default()
        }];
        let mut s = build(
            &Meta::default(),
            GitInfo::default(),
            0.0,
            1.0,
            0,
            0.0,
            &[],
            &[],
            &[],
            &units,
            &[],
        );
        let hidden = crate::agent_output::Hidden::default();
        let report = s.agent_report("ok", &hidden);
        assert!(
            report.contains("compiler timings for 0/1 compiled units"),
            "{report}"
        );
        s.units.with_pass_timings = 1;
        assert!(!s.agent_report("ok", &hidden).contains("  phases  "));
        s.units.compiled = 0;
        s.units.with_pass_timings = 0;
        assert!(!s.agent_report("ok", &hidden).contains("  phases  "));
    }

    #[test]
    fn unsuccessful_build_keeps_unit_and_output_compile_failure_verdicts() {
        for failed_unit in [false, true] {
            let units = if failed_unit {
                vec![Unit {
                    crate_name: "broken".into(),
                    exit: 1,
                    ..Default::default()
                }]
            } else {
                vec![]
            };
            let lines = if failed_unit {
                vec![]
            } else {
                vec![OutputLine {
                    t: 0.5,
                    s: "e".into(),
                    l: "error: could not compile `broken` (lib) due to 1 previous error".into(),
                }]
            };
            let s = build(
                &Meta::default(),
                GitInfo::default(),
                0.0,
                1.0,
                101,
                0.0,
                &lines,
                &[],
                &[],
                &units,
                &[],
            );
            assert!(s.diagnostics.compile_failed);
            assert!(s.index_entry().compile_failed);
            let footer = s.agent_footer(&crate::agent_output::Hidden::default());
            assert!(footer.contains("FAILED to compile"), "{footer}");
        }
    }

    #[test]
    fn runtime_test_failure_is_not_a_compile_failure() {
        let lines = [
            OutputLine {
                t: 0.5,
                s: "o".into(),
                l: "test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s".into(),
            },
            OutputLine {
                t: 0.6,
                s: "e".into(),
                l: "error: test failed, to rerun pass `--lib`".into(),
            },
        ];
        let units = [Unit::default()];
        let s = build(
            &Meta {
                subcommand: "test".into(),
                ..Default::default()
            },
            GitInfo::default(),
            0.0,
            1.0,
            101,
            0.0,
            &lines,
            &[],
            &[],
            &units,
            &[],
        );
        assert!(!s.diagnostics.compile_failed);
        assert!(!s.index_entry().compile_failed);
        assert_eq!(s.diagnostics.compile_errors, 0);
        let footer = s.agent_footer(&crate::agent_output::Hidden::default());
        assert!(footer.contains("FAILED: 1 of 3 tests failed"), "{footer}");
        assert!(!footer.contains("FAILED to compile"), "{footer}");
    }

    #[test]
    fn timed_test_lines_become_the_slowest_tests() {
        let line = |t: f64, s: &str, l: &str| OutputLine {
            t,
            s: s.into(),
            l: l.into(),
        };
        let lines = [
            line(
                1.0,
                "e",
                "     Running `/h/.cargo/bin/justrust __test-runner /w/target/debug/deps/app-abc filter`",
            ),
            line(1.1, "o", "test fast ... ok <0.010s>"),
            line(4.0, "o", "test slow::one ... ok <2.900s>"),
            line(4.2, "o", "test broken ... FAILED <1.500s>"),
            line(4.3, "o", "test skipped ... ignored"),
            line(
                4.4,
                "o",
                "test result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 3.30s",
            ),
        ];
        let meta = Meta {
            subcommand: "test".into(),
            ..Default::default()
        };
        let s = build(
            &meta,
            GitInfo::default(),
            0.0,
            5.0,
            101,
            1.0,
            &lines,
            &[],
            &[],
            &[],
            &[],
        );
        let t = &s.tests;
        assert_eq!(t.timed, 3);
        assert!((t.timed_secs - 4.41).abs() < 1e-9);
        let names: Vec<_> = t.slowest.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["slow::one", "broken", "fast"]);
        assert_eq!(t.slowest[0].binary, "app-abc");
        assert!(!t.slowest[1].passed);
        assert_eq!((t.passed, t.failed), (2, 1));
        let shown = slow_test_lines(t, 3.4);
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert!(shown[1].contains("slow::one") && shown[2].contains("(FAILED)"));
        assert!(
            slow_test_lines(t, 60.0).is_empty(),
            "not notable in a long run"
        );
    }
    #[test]
    fn pool_handoff_fallback_counts_as_test_time() {
        // The runner could not hand the binary to the pool (unpoolable
        // arguments) and ran it directly: no pool header follows.
        let line = |t: f64, s: &str, l: &str| OutputLine {
            t,
            s: s.into(),
            l: l.into(),
        };
        let lines = [
            line(
                0.8,
                "e",
                "Finished `test` profile [unoptimized] target(s) in 0.78s",
            ),
            line(
                0.81,
                "e",
                "Running `/h/justrust __test-runner --pool=env /w/target/debug/deps/a-1 --test-threads=1`",
            ),
            line(0.82, "o", "running 3 tests"),
            line(
                8.3,
                "o",
                "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 7.48s",
            ),
            line(
                8.32,
                "e",
                "Running `/h/justrust __test-runner --pool=env /w/target/debug/deps/b-2 --test-threads=1`",
            ),
            line(8.33, "o", "running 1 test"),
            line(
                24.5,
                "o",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 16.1s",
            ),
        ];
        let s = build(
            &Meta {
                subcommand: "test".into(),
                ..Default::default()
            },
            GitInfo::default(),
            0.0,
            24.6,
            101,
            0.0,
            &lines,
            &[],
            &[],
            &[],
            &[],
        );
        let names: Vec<_> = s.tests.binaries.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["a-1", "b-2"]);
        assert_eq!((s.tests.passed, s.tests.failed), (3, 1));
        assert!(
            s.phases.test_run > 23.0,
            "test time must not land in the tail: {:?}",
            s.phases
        );
        assert!(s.phases.tail < 1.0, "{:?}", s.phases);
    }
    #[test]
    #[cfg(unix)]
    fn sampled_harness_intervals_do_not_fill_unsampled_retry_gaps() {
        let run = |t, text: &str| OutputLine {
            t,
            s: "e".into(),
            l: text.into(),
        };
        let lines = [
            run(110.0, "Running `/jr __test-runner /target/deps/suite`"),
            run(
                112.0,
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.00s",
            ),
        ];
        let proc = |pid, exe: &str, first_seen, last_seen| ProcRecord {
            pid,
            comm: "suite".into(),
            cmdline: exe.into(),
            kind: "target-binary".into(),
            first_seen,
            last_seen,
            cpu_secs: 0.0,
            max_rss_mb: 0.0,
        };
        let procs = [
            proc(1, "/target/deps/suite", 108.0, 111.0),
            proc(2, "/target/deps/suite --exact case", 111.0, 113.0),
            proc(3, "/target/deps/suite", 115.0, 118.0),
            proc(4, "/fixture/deps/suite", 113.0, 115.0),
            proc(5, "/target/deps/suite", 114.0, 114.0),
        ];
        let s = build(
            &Meta {
                subcommand: "test".into(),
                ..Default::default()
            },
            GitInfo::default(),
            100.0,
            120.0,
            0,
            0.0,
            &lines,
            &[],
            &procs,
            &[],
            &[],
        );
        assert_eq!(
            (s.phases.startup, s.phases.test_run, s.phases.tail),
            (10.0, 6.0, 4.0)
        );
    }
    #[test]
    fn pooled_retry_processes_count_once_without_output() {
        let lines = [OutputLine {
            t: 102.0,
            s: "e".into(),
            l: "Finished `test` profile in 2s".into(),
        }];
        let s = build(
            &Meta::default(),
            GitInfo::default(),
            100.,
            110.,
            0,
            0.,
            &lines,
            &[],
            &[],
            &[],
            &[(101., 105.), (104., 106.), (107., 109.)],
        );
        assert_eq!(
            (s.phases.startup, s.phases.test_run, s.phases.tail),
            (2., 6., 2.)
        );
    }
    #[test]
    fn nested_libtest_result_does_not_move_parent_time_to_tail() {
        let line = |t: f64, s: &str, l: &str| OutputLine {
            t,
            s: s.into(),
            l: l.into(),
        };
        let lines = [
            line(
                0.05,
                "e",
                "Finished `test` profile [unoptimized] target(s) in 0.05s",
            ),
            line(
                0.05,
                "e",
                "Running `/h/justrust __test-runner /w/target/debug/deps/app-1`",
            ),
            line(0.05, "o", "running 835 tests"),
            // A test runs this binary again as a child.
            line(0.77, "o", "running 1 test"),
            line(
                0.79,
                "o",
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 834 filtered out; finished in 0.02s",
            ),
            line(
                4.9,
                "o",
                "test result: ok. 823 passed; 0 failed; 12 ignored; 0 measured; 0 filtered out; finished in 4.85s",
            ),
        ];
        let s = build(
            &Meta {
                subcommand: "test".into(),
                ..Default::default()
            },
            GitInfo::default(),
            0.0,
            4.91,
            0,
            0.0,
            &lines,
            &[],
            &[],
            &[],
            &[],
        );
        assert_eq!(s.tests.passed, 824);
        assert_eq!(s.tests.filtered_out, 0, "a nested rerun filters nothing");
        assert!(s.phases.test_run > 4.8, "{:?}", s.phases);
        assert!(s.phases.tail < 0.1, "{:?}", s.phases);
    }
    #[test]
    fn split_group_filters_survive_equal_sized_unrelated_results() {
        let mut lines = Vec::new();
        for (bin, passed, filtered) in [("a", 1, 0), ("a", 3, 1), ("b", 4, 0)] {
            let t = lines.len() as f64;
            lines.push(OutputLine {
                t,
                s: "e".into(),
                l: format!("Running `/h/justrust __test-runner /w/target/debug/deps/{bin}`"),
            });
            lines.push(OutputLine {
                t: t + 0.1,
                s: "o".into(),
                l: format!("test result: ok. {passed} passed; 0 failed; 0 ignored; 0 measured; {filtered} filtered out; finished in 0.10s"),
            });
        }
        let s = build(
            &Meta {
                subcommand: "test".into(),
                ..Default::default()
            },
            GitInfo::default(),
            0.0,
            5.0,
            0,
            0.0,
            &lines,
            &[],
            &[],
            &[],
            &[],
        );
        assert_eq!(s.tests.passed, 8);
        assert_eq!(s.tests.filtered_out, 1);
        let a = s.tests.binaries.iter().find(|b| b.name == "a").unwrap();
        assert_eq!((a.passed, a.filtered_out), (4, 1));
    }

    #[test]
    fn pooled_tests_outside_deps_keep_counts_timing_and_verdict() {
        let line = |t: f64, s: &str, l: &str| OutputLine {
            t,
            s: s.into(),
            l: l.into(),
        };
        let lines = [
            line(
                0.8,
                "e",
                "Running `/h/justrust __test-runner --pool=env /w/target/debug/build/app/abc/out/app-abc alpha`",
            ),
            line(
                1.0,
                "e",
                "Running `/h/justrust __test-runner /w/target/debug/build/app/abc/out/app-abc`",
            ),
            line(1.1, "o", "test alpha::one ... ok <0.010s>"),
            line(
                1.2,
                "o",
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
            ),
        ];
        let s = build(
            &Meta {
                subcommand: "test".into(),
                ..Default::default()
            },
            GitInfo::default(),
            0.0,
            1.3,
            0,
            0.0,
            &lines,
            &[],
            &[],
            &[],
            &[],
        );
        assert_eq!(s.tests.binaries.len(), 1);
        assert_eq!(s.tests.binaries[0].name, "app-abc");
        assert_eq!(s.tests.binaries[0].passed, 1);
        assert_eq!(s.tests.slowest[0].binary, "app-abc");
        // The test phase ends at libtest's result, not at process teardown.
        assert!((s.phases.test_run - 0.2).abs() < 1e-9);
        let footer = s.agent_footer(&crate::agent_output::Hidden::default());
        assert!(footer.contains("ok: 1 test passed"), "{footer}");
        assert!(footer.contains("1 passed, 0 failed"), "{footer}");
    }

    #[test]
    fn test_results_without_binary_headers_are_not_hidden() {
        let lines = [OutputLine {
            t: 1.0, s: "o".into(),
            l: "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.01s".into(),
        }];
        let s = build(
            &Meta {
                subcommand: "test".into(),
                ..Default::default()
            },
            GitInfo::default(),
            0.0,
            1.1,
            0,
            0.0,
            &lines,
            &[],
            &[],
            &[],
            &[],
        );
        assert!(s.tests.binaries.is_empty());
        let footer = s.agent_footer(&crate::agent_output::Hidden::default());
        assert!(footer.contains("ok: 2 tests passed"), "{footer}");
        assert!(footer.contains("2 passed, 0 failed"), "{footer}");
        assert!(footer.contains("binary timing unavailable"), "{footer}");
    }

    #[test]
    fn a_compile_cut_by_a_kill_is_compile_time_and_the_run_is_not_scored() {
        // Replay of 20261126-161149786-229306: jcode_base finished at 37.3s,
        // jcode_app_core's compiler ran from 37.4s until SIGTERM at 57.1s.
        let proc = |cmdline: &str, first_seen, last_seen| ProcRecord {
            pid: 1,
            cpu_secs: 0.0,
            comm: "rustc".into(),
            cmdline: cmdline.into(),
            kind: "rustc".into(),
            first_seen,
            last_seen,
            max_rss_mb: 0.0,
        };
        let procs = [
            proc(
                "/shim/rustc --crate-name jcode_base --edition=2024",
                25.4,
                37.18,
            ),
            proc(
                "/tc/bin/rustc --crate-name jcode_base --edition=2024",
                25.6,
                37.18,
            ),
            proc(
                "/shim/rustc --crate-name jcode_app_core --edition=2024",
                37.39,
                57.04,
            ),
            proc(
                "/tc/bin/rustc --crate-name jcode_app_core --edition=2024",
                37.59,
                57.04,
            ),
            // Gone long before the kill: whatever it was, the kill did not cut it.
            proc("/tc/bin/rustc --crate-name probe -", 0.5, 0.6),
        ];
        let units = [Unit {
            crate_name: "jcode_base".into(),
            local: true,
            start: 25.42,
            end: 37.3,
            wall: 11.88,
            ..Default::default()
        }];
        let make = |exit| {
            build(
                &Meta::default(),
                GitInfo::default(),
                0.0,
                57.09,
                exit,
                0.0,
                &[],
                &[],
                &procs,
                &units,
                &[],
            )
        };
        let s = make(143);
        assert_eq!(s.units.cut, ["jcode_app_core"]);
        assert_eq!(s.units.compiled, 1);
        assert!(s.phases.tail < 1e-9, "{:?}", s.phases);
        assert!(
            (s.phases.compile - (11.88 + 19.7)).abs() < 1e-6,
            "{:?}",
            s.phases
        );
        assert!((s.phases.build_gaps - 0.09).abs() < 1e-6, "{:?}", s.phases);
        let footer = s.agent_footer(&crate::agent_output::Hidden::default());
        assert!(
            footer.contains("FAILED (exit 143), killed while compiling jcode_app_core"),
            "{footer}"
        );
        let entry = s.index_entry();
        assert!(s.theoretical_floor.is_some());
        assert_eq!(
            (entry.optimistic_est_secs, entry.theoretical_floor_secs),
            (None, None)
        );
        for exit in [129, 130, 137] {
            assert_eq!(make(exit).units.cut.len(), 1, "{exit}");
        }
        // Killed in its only compile, so no unit record at all (hosted run
        // 20261127-015524445-2949563-pre): that time was compiling, not
        // Cargo starting.
        let only = [proc(
            "/tc/bin/rustc --crate-name justrust --edition=2024",
            0.05,
            2.08,
        )];
        let s = build(
            &Meta::default(),
            GitInfo::default(),
            0.0,
            2.27,
            143,
            0.0,
            &[],
            &[],
            &only,
            &[],
            &[],
        );
        assert_eq!(s.units.cut, ["justrust"]);
        assert!((s.phases.startup - 0.05).abs() < 1e-6, "{:?}", s.phases);
        assert!((s.phases.compile - 2.22).abs() < 1e-6, "{:?}", s.phases);
        // A run that ended by itself is measured as before: a process still
        // sampled at the end is not evidence of a compile.
        for exit in [0, 101] {
            let s = make(exit);
            assert!(s.units.cut.is_empty(), "{exit}");
            assert!(
                (s.phases.tail - (57.09 - 37.3)).abs() < 1e-6,
                "{:?}",
                s.phases
            );
            assert!(s.index_entry().optimistic_est_secs.is_some());
            assert!(!serde_json::to_string(&s.units).unwrap().contains("cut"));
        }
    }

    #[test]
    fn detached_cpu_is_a_disclosed_lower_bound_not_double_counted() {
        let proc = |pid, cpu_secs| ProcRecord {
            pid,
            cpu_secs,
            comm: "cargo".into(),
            cmdline: "cargo test".into(),
            kind: "other".into(),
            first_seen: 0.0,
            last_seen: 2.0,
            max_rss_mb: 0.0,
        };
        let procs = [proc(1, 3.0), proc(2, 2.0)];
        let units = [Unit {
            user: 4.0,
            ..Default::default()
        }];
        let make = |waited, procs: &[ProcRecord]| {
            build(
                &Meta::default(),
                GitInfo::default(),
                0.0,
                2.0,
                0,
                waited,
                &[],
                &[],
                procs,
                &units,
                &[],
            )
        };
        let sampled = make(0.02, &procs);
        assert_eq!(sampled.cpu_secs, 5.0);
        assert_eq!(sampled.resources.avg_build_cores, 2.5);
        assert_eq!(
            sampled.cpu_secs_note.as_deref(),
            Some("sampled process lower bound")
        );
        let normal = make(7.0, &procs);
        assert_eq!(normal.cpu_secs, 7.0);
        assert_eq!(normal.cpu_secs_note, None);
        let short = make(0.02, &[]);
        assert_eq!(short.cpu_secs, 4.0);
        assert_eq!(
            short.cpu_secs_note.as_deref(),
            Some("compiler CPU lower bound")
        );
    }

    #[test]
    fn resident_worker_compiles_become_units() {
        let worker = ProcRecord {
            pid: 9,
            comm: "rustc".into(),
            cmdline: "/t/jr-1/bin/rustc --jr-resident-cargo".into(),
            kind: "rustc".into(),
            first_seen: 0.6,
            last_seen: 57.9,
            cpu_secs: 55.6,
            max_rss_mb: 3581.0,
        };
        let line = |t: f64, l: &str| crate::record::OutputLine {
            t,
            s: "e".into(),
            l: l.into(),
        };
        let lines = [
            line(0.1, "       Fresh jcode-core v0.1.0 (/w/crates/jcode-core)"),
            line(0.14, "   Compiling jcode-tui v0.1.0 (/w/crates/jcode-tui)"),
            line(
                57.79,
                "    Finished `test` profile [unoptimized] target(s) in 57.79s",
            ),
            line(57.9, "     Running `/w/target/debug/deps/jcode_tui-d6`"),
        ];
        let units = units_from_resident_output(std::slice::from_ref(&worker), &lines, &[], false);
        assert_eq!(units.len(), 1);
        let u = &units[0];
        assert_eq!(
            (u.package.as_str(), u.crate_name.as_str()),
            ("jcode-tui", "jcode_tui")
        );
        assert!(u.local);
        assert!((u.wall - 57.65).abs() < 1e-9);
        assert_eq!(u.user, 55.6);
        assert_eq!(u.phase_coverage, "resident-output");
        // Without a worker, or when the shim already recorded the unit, nothing is added.
        assert!(units_from_resident_output(&[], &lines, &[], false).is_empty());
        assert!(units_from_resident_output(&[worker], &lines, &units, false).is_empty());
    }

    #[test]
    fn clippy_driver_processes_become_units() {
        let p = |comm: &str, cmd: &str| ProcRecord {
            pid: 1,
            comm: comm.into(),
            cmdline: cmd.into(),
            kind: "rustc".into(),
            first_seen: 10.0,
            last_seen: 12.5,
            cpu_secs: 4.0,
            max_rss_mb: 700.0,
        };
        let dir =
            std::env::temp_dir().join(format!("justrust-clippy-units-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("phases")).unwrap();
        std::fs::write(
            dir.join("phases/7.tsv"),
            "type_check_crate\t1.5\t1\nmisc_checking_3\t0.5\t1\ntotal\t2.4\t1\n",
        )
        .unwrap();
        std::fs::write(dir.join("phases/7.driver"), "frontend_threads\t16\n").unwrap();
        let mut linted = p(
            "clippy-driver",
            "/t/jr-1/bin/clippy-driver /h/shim/rustc --crate-name my_app src/lib.rs",
        );
        linted.pid = 7;
        let units = units_from_wrapper_procs(
            &[
                p("cargo", "/usr/bin/cargo check"),
                p(
                    "clippy-driver",
                    "/usr/bin/clippy-driver /h/.justrust/bin/shim/rustc --crate-name my_app \
                 --edition=2024 src/lib.rs --crate-type lib --emit=dep-info,metadata --test",
                ),
                p("rustc", "/h/.justrust/bin/shim/rustc --crate-name serde"),
                linted,
            ],
            &dir,
        );
        // The ledger files are consumed, like the shim's.
        let left = std::fs::read_dir(dir.join("phases")).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(left, 0);
        assert_eq!(units.len(), 2);
        // Our driver's ledger and thread count, found by process id.
        let timed = &units[1];
        assert_eq!(timed.frontend_threads, Some(16));
        assert_eq!(timed.phase_coverage, "native-ledger");
        assert_eq!(split_passes(&timed.passes).unwrap().frontend, 2.0);
        // A stock driver leaves no ledger: single-threaded, no phases.
        let u = &units[0];
        assert_eq!(u.frontend_threads, None);
        assert!(u.passes.is_empty() && u.phase_coverage.is_empty());
        assert_eq!(
            (u.crate_name.as_str(), u.package.as_str()),
            ("my_app", "my-app")
        );
        assert_eq!(u.emit, "dep-info,metadata");
        assert_eq!(u.crate_types, ["lib"]);
        assert!(u.local && u.test && !u.build_script);
        assert_eq!((u.wall, u.user), (2.5, 4.0));
    }

    #[test]
    fn shares_overlapping_time() {
        let (share, covered) = share_time(&[(0.0, 4.0), (2.0, 6.0)], 0.0, 10.0);
        assert_eq!(covered, 6.0);
        assert_eq!(share, vec![3.0, 3.0]);
    }

    #[test]
    fn splits_passes_without_double_counting() {
        let p = |n: &str, s: f64| Pass {
            name: n.into(),
            secs: s,
            rss_end_mb: 0.0,
            calls: 0,
        };
        let passes = vec![
            p("type_check_crate", 2.0),
            p("coherence_checking", 0.7),
            p("misc_checking_3", 0.0),
            p("lint_checking", 0.0),
            p("MIR_borrow_checking", 1.0),
            p("codegen_crate", 3.0),
            p("codegen_to_LLVM_IR", 2.5),
            p("LLVM_passes", 4.0),
            p("finish_ongoing_codegen", 1.0),
            p("run_linker", 0.9),
            p("link", 1.0),
            p("serialize_dep_graph", 0.5),
            p("incr_comp_persist_dep_graph", 0.3),
            p("total", 9.0),
        ];
        let s = split_passes(&passes).unwrap();
        assert_eq!(s.frontend, 3.0);
        assert_eq!(s.codegen, 4.0);
        assert_eq!(s.link, 1.0);
        assert_eq!(s.incremental, 0.5);
        assert_eq!(s.other, 0.5);
    }

    #[test]
    fn sums_phases_over_units_and_reports_ledger_only_phases() {
        let p = |n: &str, s: f64, calls: u64| Pass {
            name: n.into(),
            secs: s,
            rss_end_mb: 0.0,
            calls,
        };
        let units = [
            Unit {
                passes: vec![
                    p("expand_crate", 2.0, 1),
                    p("expand_proc_macro", 1.5, 40),
                    p("codegen_crate", 1.0, 1),
                    p("LLVM_module_optimize", 3.0, 16),
                    p("LLVM_module_codegen", 2.0, 16),
                    p("total", 4.0, 1),
                ],
                ..Default::default()
            },
            Unit {
                passes: vec![
                    p("type_check_crate", 1.0, 1),
                    p("expand_proc_macro", 0.5, 3),
                    p("link", 0.25, 1),
                    p("total", 1.5, 1),
                ],
                ..Default::default()
            },
            // No phase data: contributes nothing and is not counted as explained.
            Unit::default(),
        ];
        let s = sum_splits(units.iter().filter_map(|u| split_passes(&u.passes))).unwrap();
        assert_eq!(s.frontend, 3.0);
        assert_eq!(s.codegen, 1.0);
        assert_eq!(s.link, 0.25);
        // Worker-thread LLVM time is not on the main thread, so it stays out
        // of the split: the parts still add up to the units' totals.
        assert_eq!(s.other, 1.25);
        assert_eq!(
            s.frontend + s.codegen + s.link + s.incremental + s.other,
            5.5
        );
        assert_eq!(pass_secs(&units, &["expand_proc_macro"]), 2.0);
        assert_eq!(
            pass_secs(&units, &["LLVM_module_optimize", "LLVM_module_codegen"]),
            5.0
        );
        assert!(sum_splits(std::iter::empty()).is_none());
    }

    #[test]
    fn full_rebuild_lines_count_each_optimized_non_incremental_package_once() {
        let dir = std::env::temp_dir().join(format!("jr-full-rebuild-{}", std::process::id()));
        for (pkg, body) in [("a", "fn a() {}\nfn b() {}\n"), ("b", "fn c() {}\n")] {
            std::fs::create_dir_all(dir.join(pkg).join("src")).unwrap();
            std::fs::write(dir.join(pkg).join("src/lib.rs"), body).unwrap();
        }
        let unit = |pkg: &str, opt: &str, incremental: bool, wall: f64| Unit {
            local: true,
            manifest_dir: dir.join(pkg).to_string_lossy().into_owned(),
            opt_level: opt.into(),
            incremental,
            wall,
            ..Default::default()
        };
        // The lib and the bin of one release package: its source counts once.
        let release = [unit("a", "3", false, 16.0), unit("a", "3", false, 9.0)];
        assert_eq!(full_rebuild_lines(&release), 2);
        // Incremental, unoptimized, restored (instant), dependency and build
        // script units are not whole-crate work.
        let others = [
            unit("b", "3", true, 16.0),
            unit("b", "0", false, 16.0),
            unit("b", "3", false, 0.02),
            Unit {
                local: false,
                ..unit("b", "3", false, 16.0)
            },
            Unit {
                build_script: true,
                ..unit("b", "3", false, 16.0)
            },
        ];
        assert_eq!(full_rebuild_lines(&others), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_libtest_results() {
        let r = parse_test_result(
            "test result: ok. 12 passed; 1 failed; 2 ignored; 0 measured; 900 filtered out; finished in 0.31s",
        )
        .unwrap();
        assert_eq!(r, (12, 1, 2, 900, 0.31));
    }

    #[test]
    fn test_failures_are_not_compile_errors() {
        assert!(!is_compile_error(
            "error: test failed, to rerun pass `--lib`"
        ));
        assert!(!is_compile_error(
            "error: could not compile `x` (lib) due to 2 previous errors"
        ));
        assert!(is_compile_error(
            "error: cannot find value `x` in this scope"
        ));
    }
}
