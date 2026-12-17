//! Conservative local compile-time estimator for hosted-first routing.
//!
//! When signed in to hosted builds, the default is hosted-first so CPU, RAM,
//! and disk stay off the local machine. This module answers one narrow
//! question in under 5 ms with zero subprocesses:
//!
//! "Are we *sure* a local metadata-only `check` will finish faster than the
//! remote network round-trip floor, without triggering a heavy rebuild?"
//!
//! Any uncertainty (cold `target/`, missing local history, `Cargo.toml` /
//! `Cargo.lock` / `build.rs` edits, multi-crate edits, scan budget exceeded)
//! returns `None`, keeping the build on hosted.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::summary::IndexEntry;

/// Default remote network/dispatch floor when no recent remote timing exists.
pub const DEFAULT_REMOTE_RTT_FLOOR_SECS: f64 = 0.35;
const MIN_REMOTE_RTT_FLOOR_SECS: f64 = 0.15;
const MAX_REMOTE_RTT_FLOOR_SECS: f64 = 1.50;

/// Local estimate must beat the remote RTT floor by at least this factor.
const LOCAL_WIN_MARGIN: f64 = 0.85;

/// Estimated local wall time when a live resident `jr-rustc` worker is parked
/// and only a single `.rs` file in one crate changed.
const RESIDENT_BODY_EDIT_ESTIMATE_SECS: f64 = 0.05;

/// Maximum prior local median (seconds) for trusting a resident worker to beat
/// the remote RTT floor on a single-file edit.
const RESIDENT_MAX_PRIOR_LOCAL_SECS: f64 = 1.50;

/// Maximum age of a resident worker socket mtime to consider it warm.
const RESIDENT_SOCKET_MAX_AGE_SECS: f64 = 60.0;

/// Maximum number of `.rs` files modified since the last local build.
const MAX_DIRTY_RS_FILES: usize = 2;

/// Hard bounds on the dirty-set filesystem scan so huge repos never pay >5 ms.
const MAX_SCAN_ENTRIES: usize = 4_000;
const MAX_SCAN_DURATION: Duration = Duration::from_millis(5);

/// Result of inspecting local workspace changes since the last local build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyScope {
    /// No relevant source or manifest files changed since the last local build.
    Clean,
    /// Only 1..=MAX_DIRTY_RS_FILES `.rs` files in a single crate changed.
    SingleCrateRs { files: usize },
    /// Manifest, lockfile, build script, multiple crates, too many files, or
    /// scan budget exceeded: cannot guarantee a fast local compile.
    Unsafe(&'static str),
}

/// Inputs to the conservative local-vs-RTT-floor decision (pure, testable).
#[derive(Debug, Clone)]
pub struct LocalEstimateInput {
    pub sub: String,
    pub args: Vec<String>,
    pub cold_target: bool,
    pub local_median_secs: Option<f64>,
    pub remote_rtt_floor_secs: f64,
    pub dirty: DirtyScope,
    pub resident_warm: bool,
}

/// A confident prediction that local `check` will beat the remote RTT floor.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalFastPrediction {
    pub estimated_secs: f64,
    pub remote_floor_secs: f64,
    pub reason: String,
}

/// Return `true` if `args` represent a lightweight metadata-only `check`
/// eligible for the conservative local fast path.
pub fn is_lightweight_check(sub: &str, args: &[String]) -> bool {
    if sub != "check" {
        return false;
    }
    for arg in args.iter().skip(1).take_while(|a| a.as_str() != "--") {
        if matches!(
            arg.as_str(),
            "--release" | "-r" | "--all-targets" | "--workspace" | "--all"
        ) || arg.starts_with("--profile")
            || arg.starts_with("--target=")
            || arg == "--target"
        {
            return false;
        }
    }
    true
}

/// Pure decision function: returns `Some(LocalFastPrediction)` only when every
/// safety check passes and predicted local time is strictly below
/// `remote_rtt_floor_secs * LOCAL_WIN_MARGIN`.
pub fn predict_local_beats_rtt_floor(input: &LocalEstimateInput) -> Option<LocalFastPrediction> {
    if !is_lightweight_check(&input.sub, &input.args) {
        return None;
    }
    if input.cold_target {
        return None;
    }
    let local_med = input.local_median_secs?;
    let floor = input
        .remote_rtt_floor_secs
        .clamp(MIN_REMOTE_RTT_FLOOR_SECS, MAX_REMOTE_RTT_FLOOR_SECS);
    let threshold = floor * LOCAL_WIN_MARGIN;

    match input.dirty {
        DirtyScope::Unsafe(_) => None,
        DirtyScope::Clean => {
            // No-op check on a warm target dir: trust local if history is
            // already under the threshold (or resident is warm and history is
            // small).
            let est = if input.resident_warm && local_med <= RESIDENT_MAX_PRIOR_LOCAL_SECS {
                local_med.min(RESIDENT_BODY_EDIT_ESTIMATE_SECS)
            } else {
                local_med
            };
            if est < threshold {
                Some(LocalFastPrediction {
                    estimated_secs: est,
                    remote_floor_secs: floor,
                    reason: format!(
                        "conservative local fast path: clean warm check ~{est:.2}s < remote RTT floor ~{floor:.2}s"
                    ),
                })
            } else {
                None
            }
        }
        DirtyScope::SingleCrateRs { files } => {
            if input.resident_warm && files == 1 && local_med <= RESIDENT_MAX_PRIOR_LOCAL_SECS {
                let est = local_med.min(RESIDENT_BODY_EDIT_ESTIMATE_SECS);
                if est < threshold {
                    return Some(LocalFastPrediction {
                        estimated_secs: est,
                        remote_floor_secs: floor,
                        reason: format!(
                            "conservative local fast path: warm resident check (1 .rs file) ~{est:.2}s < remote RTT floor ~{floor:.2}s"
                        ),
                    });
                }
            }
            if local_med < threshold {
                Some(LocalFastPrediction {
                    estimated_secs: local_med,
                    remote_floor_secs: floor,
                    reason: format!(
                        "conservative local fast path: warm single-crate check ({files} .rs) ~{local_med:.2}s < remote RTT floor ~{floor:.2}s"
                    ),
                })
            } else {
                None
            }
        }
    }
}

/// Compute the observed remote network/dispatch RTT floor from recent remote
/// runs (client waited wall minus server compile wall). Falls back to
/// [`DEFAULT_REMOTE_RTT_FLOOR_SECS`] when no samples are available.
pub fn remote_rtt_floor(
    entries: &[IndexEntry],
    now: f64,
    max_age_secs: f64,
    client_wall: impl Fn(&IndexEntry) -> f64,
) -> f64 {
    let mut overheads: Vec<f64> = entries
        .iter()
        .filter(|e| {
            e.remote.is_some()
                && e.wall > 0.0
                && !matches!(e.exit, 130 | 137 | 143)
                && now - e.start <= max_age_secs
        })
        .map(|e| (client_wall(e) - e.wall).max(0.0))
        .filter(|&o| o > 0.01)
        .collect();
    if overheads.is_empty() {
        return DEFAULT_REMOTE_RTT_FLOOR_SECS;
    }
    overheads.sort_by(f64::total_cmp);
    let med = overheads[overheads.len() / 2];
    med.clamp(MIN_REMOTE_RTT_FLOOR_SECS, MAX_REMOTE_RTT_FLOOR_SECS)
}

/// Most recent local build finish timestamp (`start + wall`) for `(cwd, args)`.
pub fn last_local_finish(
    args: &[String],
    cwd: &str,
    entries: &[IndexEntry],
    now: f64,
    max_age_secs: f64,
) -> Option<f64> {
    entries
        .iter()
        .filter(|e| {
            e.cwd == cwd
                && e.args == args
                && e.remote.is_none()
                && e.wall > 0.0
                && e.exit == 0
                && now - e.start <= max_age_secs
        })
        .map(|e| e.start + e.wall)
        .max_by(f64::total_cmp)
}

/// Check whether a native `jr-cargo` resident `jr-rustc` worker socket exists
/// and was touched recently (within [`RESIDENT_SOCKET_MAX_AGE_SECS`]).
pub fn resident_worker_warm(now: f64) -> bool {
    let dir = std::env::var_os("JUSTRUST_CARGO_RESIDENT_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(|d| PathBuf::from(d).join("justrust-cargo-resident"))
        });
    let Some(dir) = dir else {
        return false;
    };
    resident_dir_has_warm_socket(&dir, now)
}

fn resident_dir_has_warm_socket(dir: &Path, now: f64) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
            let age = now - dur.as_secs_f64();
            if (-5.0..=RESIDENT_SOCKET_MAX_AGE_SECS).contains(&age) {
                return true;
            }
        }
    }
    false
}

/// Bounded filesystem scan of `root` for files modified after `since_epoch_secs`.
/// Returns `DirtyScope::Unsafe` on any manifest/lockfile/build-script change,
/// multi-crate `.rs` edit, >`MAX_DIRTY_RS_FILES` edits, or budget exceeded.
pub fn scan_dirty_scope(root: &Path, since_epoch_secs: f64) -> DirtyScope {
    let deadline = Instant::now() + MAX_SCAN_DURATION;
    scan_dirty_scope_until(root, since_epoch_secs, || Instant::now() >= deadline)
}

fn scan_dirty_scope_until(
    root: &Path,
    since_epoch_secs: f64,
    expired: impl Fn() -> bool,
) -> DirtyScope {
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    let mut dirty_rs_files = 0usize;
    let mut dirty_crates: HashSet<PathBuf> = HashSet::new();

    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > MAX_SCAN_ENTRIES || expired() {
                return DirtyScope::Unsafe("workspace scan budget exceeded");
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if matches!(
                    name_str,
                    "target" | ".git" | "node_modules" | ".jj" | "toolchain" | "build"
                ) {
                    continue;
                }
                stack.push(entry.path());
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(mtime) = meta.modified() else {
                continue;
            };
            let Some(secs) = system_time_secs(mtime) else {
                continue;
            };
            if secs <= since_epoch_secs {
                continue;
            }
            // File was modified after the last local build.
            if is_unsafe_build_file(name_str, &entry.path()) {
                return DirtyScope::Unsafe("manifest, lockfile, or build script changed");
            }
            if name_str.ends_with(".rs") {
                dirty_rs_files += 1;
                if dirty_rs_files > MAX_DIRTY_RS_FILES {
                    return DirtyScope::Unsafe("too many .rs files changed");
                }
                let crate_root = nearest_crate_root(&entry.path(), root);
                dirty_crates.insert(crate_root);
                if dirty_crates.len() > 1 {
                    return DirtyScope::Unsafe("multiple crates changed");
                }
            }
        }
    }

    if dirty_rs_files == 0 {
        DirtyScope::Clean
    } else {
        DirtyScope::SingleCrateRs {
            files: dirty_rs_files,
        }
    }
}

fn system_time_secs(t: SystemTime) -> Option<f64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

fn is_unsafe_build_file(name: &str, path: &Path) -> bool {
    if matches!(
        name,
        "Cargo.toml" | "Cargo.lock" | "build.rs" | "rust-toolchain" | "rust-toolchain.toml"
    ) {
        return true;
    }
    if (name == "config.toml" || name == "config")
        && path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some(".cargo")
    {
        return true;
    }
    false
}

fn nearest_crate_root(file: &Path, stop_at: &Path) -> PathBuf {
    let mut cur = file.parent();
    while let Some(dir) = cur {
        if dir.join("Cargo.toml").is_file() {
            return dir.to_path_buf();
        }
        if dir == stop_at {
            break;
        }
        cur = dir.parent();
    }
    stop_at.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> LocalEstimateInput {
        LocalEstimateInput {
            sub: "check".into(),
            args: vec!["check".into(), "-p".into(), "demo".into()],
            cold_target: false,
            local_median_secs: Some(0.18),
            remote_rtt_floor_secs: 0.40,
            dirty: DirtyScope::SingleCrateRs { files: 1 },
            resident_warm: false,
        }
    }

    #[test]
    fn fast_single_crate_check_beats_rtt_floor() {
        let pred = predict_local_beats_rtt_floor(&base_input()).expect("should route local");
        assert!(pred.estimated_secs < pred.remote_floor_secs);
    }

    #[test]
    fn rejects_non_check_and_release_and_all_targets() {
        for (sub, args) in [
            ("test", vec!["test", "-p", "demo"]),
            ("build", vec!["build", "--release"]),
            ("clippy", vec!["clippy", "-p", "demo"]),
            ("check", vec!["check", "--release"]),
            ("check", vec!["check", "--all-targets"]),
            ("check", vec!["check", "--workspace"]),
            ("check", vec!["check", "--profile=release"]),
        ] {
            let mut inp = base_input();
            inp.sub = sub.into();
            inp.args = args.into_iter().map(str::to_string).collect();
            assert!(
                predict_local_beats_rtt_floor(&inp).is_none(),
                "should stay hosted for {sub} {:?}",
                inp.args
            );
        }
    }

    #[test]
    fn rejects_cold_target_and_missing_history_and_unsafe_dirty() {
        let mut cold = base_input();
        cold.cold_target = true;
        assert!(predict_local_beats_rtt_floor(&cold).is_none());

        let mut no_hist = base_input();
        no_hist.local_median_secs = None;
        assert!(predict_local_beats_rtt_floor(&no_hist).is_none());

        let mut unsafe_dirty = base_input();
        unsafe_dirty.dirty = DirtyScope::Unsafe("Cargo.toml changed");
        assert!(predict_local_beats_rtt_floor(&unsafe_dirty).is_none());
    }

    #[test]
    fn rejects_when_local_does_not_beat_rtt_floor_margin() {
        let mut slow = base_input();
        slow.local_median_secs = Some(0.38); // 0.38 >= 0.40 * 0.85 (0.34)
        assert!(predict_local_beats_rtt_floor(&slow).is_none());
    }

    #[test]
    fn warm_resident_allows_single_rs_file_edit() {
        let mut res = base_input();
        res.local_median_secs = Some(0.90); // prior cold-ish check was 0.9s
        res.resident_warm = true;
        res.dirty = DirtyScope::SingleCrateRs { files: 1 };
        let pred =
            predict_local_beats_rtt_floor(&res).expect("resident single-file should route local");
        assert!((pred.estimated_secs - RESIDENT_BODY_EDIT_ESTIMATE_SECS).abs() < 1e-6);

        // Two dirty files with slow prior median must NOT trigger resident shortcut.
        res.dirty = DirtyScope::SingleCrateRs { files: 2 };
        assert!(predict_local_beats_rtt_floor(&res).is_none());
    }

    #[test]
    fn scan_dirty_scope_detects_clean_single_crate_and_unsafe_edits() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path();
        let crate_a = tmp.join("crate-a");
        let crate_b = tmp.join("crate-b");
        std::fs::create_dir_all(crate_a.join("src")).unwrap();
        std::fs::create_dir_all(crate_b.join("src")).unwrap();
        std::fs::write(crate_a.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        std::fs::write(crate_b.join("Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
        std::fs::write(crate_a.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(crate_b.join("src/lib.rs"), "pub fn b() {}\n").unwrap();

        // Scheduling a parallel test can take longer than the production
        // scan budget. Test classification and expiry independently.
        let since = SystemTime::now() + Duration::from_secs(60);
        let scan = || scan_dirty_scope_until(tmp, system_time_secs(since).unwrap(), || false);
        assert_eq!(scan(), DirtyScope::Clean);
        assert_eq!(
            scan_dirty_scope_until(tmp, f64::MAX, || true),
            DirtyScope::Unsafe("workspace scan budget exceeded")
        );
        let edit = |path| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(since + Duration::from_secs(60))
                .unwrap();
        };
        edit(crate_a.join("src/lib.rs"));
        assert_eq!(scan(), DirtyScope::SingleCrateRs { files: 1 });
        assert_eq!(
            scan_dirty_scope_until(tmp, 0.0, || false),
            DirtyScope::Unsafe("manifest, lockfile, or build script changed")
        );
        edit(crate_b.join("src/lib.rs"));
        assert_eq!(scan(), DirtyScope::Unsafe("multiple crates changed"));
    }
}
