//! Per-agent build slots: private cargo target directories so concurrent
//! agents never wait on each other's build-directory lock, and one agent's
//! upstream edit does not churn everyone else's incremental state.
//!
//! ```text
//! <target-dir>/justrust-slots/
//!   0/            a full cargo target dir (passed as --target-dir)
//!   0.lock        flock held for the whole run by the agent using slot 0
//!   0.json        owner session, last use, seed info
//!   1/ ...
//! ```
//!
//! Rules:
//! - Only agent-mode `check`, `test`, and `clippy`. `build` and `run` stay on
//!   the shared target dir because people and scripts expect the binaries in
//!   `target/<profile>/` (set `JUSTRUST_SLOTS_ALL=1` to include them).
//! - Never when the user picked a target dir (`CARGO_TARGET_DIR`,
//!   `CARGO_BUILD_TARGET_DIR`, `--target-dir`, `--config ...target-dir...`).
//! - A session (`JCODE_SESSION_ID`, else the Unix session id) sticks to its
//!   slot so its incremental cache stays warm. If that slot is busy it takes
//!   a free one, preferring an idle slot with the same request key before
//!   creating up to `JUSTRUST_SLOTS` (default 4) slots. If all are
//!   busy it falls back to the shared dir and never waits.
//!   `JUSTRUST_SLOT_WARM_REUSE=0` restores allocation-before-idle-reuse for
//!   controlled comparisons. It does not disable existing join behavior.
//! - A new slot is seeded with a reflink copy when the shared profile is idle.
//!   On a local Mac without an explicit session or existing slots, keep an
//!   idle shared target rather than cloning it for the first ordinary check.
//!   Without reflinks, an uncontended command keeps the shared fast path; a
//!   contended command starts a private slot without copying mutable artifacts
//!   or the large incremental cache. Later commands reuse that warm slot.
//! - Fails open: any error means "use the shared target dir".

use crate::paths;
use crate::sys::Detach;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

#[cfg(test)]
#[path = "slots_contention_tests.rs"]
mod contention_tests;

const DEFAULT_SLOTS: usize = 4;
/// Subcommands that use slots by default.
const SLOT_SUBCOMMANDS: &[&str] = &["check", "c", "test", "t", "clippy"];
/// Added with `JUSTRUST_SLOTS_ALL=1`.
const SLOT_SUBCOMMANDS_ALL: &[&str] = &["build", "b", "run", "r"];
/// Incremental caches untouched for longer than this are not copied when
/// seeding. On the Desktop, 129 of 1970 crate dirs (11 of 181 GB) were used
/// in the last two days. A crate without a copied cache is still fresh; it
/// only loses incremental reuse the next time it is edited.
const INCREMENTAL_MAX_AGE: Duration = Duration::from_secs(3 * 24 * 3600);

/// What happened with slots for one run. Stored in the run summary.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SlotInfo {
    /// Slot number, or None when the run used the shared target dir.
    pub slot: Option<usize>,
    /// The target dir cargo used.
    pub target_dir: String,
    /// "sticky" (this session's slot), "new", "warm" (idle matching request),
    /// "reused" (another session's LRU slot), "joined", or "fallback".
    pub how: String,
    /// Seconds spent seeding the slot before cargo started.
    #[serde(default)]
    pub seed_secs: f64,
    /// Slots that were busy when this run looked for one.
    #[serde(default)]
    pub busy: usize,
    #[serde(default)]
    pub capacity: usize,
    /// Seconds spent bringing units the shared dir built since the seed
    /// into the slot (see `refresh`).
    #[serde(default)]
    pub refresh_secs: f64,
    /// Units copied by that refresh.
    #[serde(default)]
    pub refreshed_units: usize,
    /// Seconds waited for an identical run in another session to finish
    /// (then this run reused its slot instead of compiling the same crates).
    #[serde(default)]
    pub join_wait_secs: f64,
    /// The run this one waited for, when it joined (`justrust show <id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined_run: Option<String>,
}

impl SlotInfo {
    pub fn report_line(&self) -> String {
        match self.slot {
            Some(n) => {
                let mut s = format!("slot {n} ({}) {}", self.how, self.target_dir);
                if self.seed_secs > 0.0 {
                    s.push_str(&format!(", seeded in {:.1}s", self.seed_secs));
                }
                if self.refreshed_units > 0 {
                    s.push_str(&format!(
                        ", {} newer units from shared in {:.1}s",
                        self.refreshed_units, self.refresh_secs
                    ));
                }
                if self.how == "joined" {
                    s.push_str(&format!(
                        ", waited {:.1}s for the identical build running there{}",
                        self.join_wait_secs,
                        self.joined_run
                            .as_deref()
                            .map(|r| format!(" (run {r})"))
                            .unwrap_or_default()
                    ));
                }
                s
            }
            None => format!(
                "shared {} (all {} slots busy)",
                self.target_dir, self.capacity
            ),
        }
    }
}

/// A held slot. The flock is released when this is dropped (or the process exits).
pub struct Slot {
    pub info: SlotInfo,
    /// Cargo arguments with `--target-dir <slot>` added.
    pub args: Vec<OsString>,
    _lock: Option<File>,
}

impl Slot {
    /// Release the slot lock once Cargo has exited (for example, while pooled
    /// test binaries are still running) so a waiting joiner can reuse the
    /// built artifacts without waiting for unrelated tests to finish.
    pub fn release(&mut self) {
        if let Some(f) = self._lock.take() {
            let _ = f.unlock();
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SlotMeta {
    owner: String,
    last_used: f64,
    #[serde(default)]
    seeded: bool,
    #[serde(default)]
    seed_secs: f64,
    #[serde(default)]
    seeded_from: String,
    /// `shared_stamp` of the shared profile dir at the last seed or refresh.
    #[serde(default)]
    shared_stamp: f64,
    /// [`TOOLCHAIN`] of the last run in this slot. Empty for slots from
    /// older clients, which match any toolchain.
    #[serde(default)]
    toolchain: String,
}

fn subcommand_index(args: &[OsString]) -> Option<usize> {
    let sub = crate::record::subcommand(args)?;
    args.iter().position(|a| a.to_string_lossy() == sub)
}

fn env_set(k: &str) -> bool {
    std::env::var_os(k).is_some_and(|v| !v.is_empty())
}

/// Whether this run may use a slot, from the arguments and environment only.
pub fn eligible(args: &[OsString]) -> bool {
    if std::env::var("JUSTRUST_SLOTS").as_deref() == Ok("0") {
        return false;
    }
    if env_set("CARGO_TARGET_DIR")
        || env_set("CARGO_BUILD_TARGET_DIR")
        || env_set("CARGO_BUILD_BUILD_DIR")
    {
        return false;
    }
    if std::env::var("CARGO_UNSTABLE_FINE_GRAIN_LOCKING").as_deref() == Ok("true") {
        return false;
    }
    let all = std::env::var_os("JUSTRUST_SLOTS_ALL").is_some_and(|v| v != "0");
    eligible_args(args, all)
}

fn eligible_args(args: &[OsString], all: bool) -> bool {
    // Native per-unit locks allow independent builds to share artifacts without
    // copying. More importantly, their shared build-directory lock no longer
    // guarantees a stable source tree for slot seeding or refresh.
    let mut flags = args.iter().take_while(|a| *a != "--");
    while let Some(arg) = flags.next() {
        let feature = if arg == "-Z" {
            flags.next().and_then(|s| s.to_str())
        } else {
            arg.to_str().and_then(|s| s.strip_prefix("-Z"))
        };
        if feature == Some("fine-grain-locking") {
            return false;
        }
    }
    let Some(sub) = crate::record::subcommand(args) else {
        return false;
    };
    if !SLOT_SUBCOMMANDS.contains(&sub.as_str())
        && !(all && SLOT_SUBCOMMANDS_ALL.contains(&sub.as_str()))
    {
        return false;
    }
    let cargo_args = args
        .iter()
        .map(|a| a.to_string_lossy())
        .take_while(|a| a != "--");
    for a in cargo_args {
        if a == "--target-dir"
            || a.starts_with("--target-dir=")
            || a.contains("target-dir")
            || a == "--build-dir"
            || a.starts_with("--build-dir=")
            || a.contains("build.build-dir")
        {
            return false;
        }
    }
    true
}

/// The profile directory name cargo will use (`debug`, `release`, custom),
/// prefixed by `<triple>/` when a single `--target` is given.
pub fn profile_dir(args: &[OsString]) -> PathBuf {
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .take_while(|a| a != "--")
        .collect();
    let mut profile = "debug".to_owned();
    let mut target = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let value = |name: &str| -> Option<String> {
            if a == name {
                args.get(i + 1).cloned()
            } else {
                a.strip_prefix(&format!("{name}=")).map(str::to_owned)
            }
        };
        if a == "--release" || a == "-r" {
            profile = "release".to_owned();
        } else if let Some(p) = value("--profile") {
            profile = match p.as_str() {
                "dev" | "test" => "debug".to_owned(),
                "bench" => "release".to_owned(),
                other => other.to_owned(),
            };
        } else if let Some(t) = value("--target") {
            target = Some(t);
        }
        i += 1;
    }
    match target {
        Some(t) => Path::new(crate::remote_artifacts::rust_target(&t)).join(profile),
        None => PathBuf::from(profile),
    }
}

/// The session a run belongs to. Runs from one agent session share a slot.
pub fn session_key() -> String {
    // Set by the build daemon's client: the agent that asked owns the slot.
    if let Ok(s) = std::env::var("JUSTRUST_SLOT_SESSION")
        && !s.is_empty()
    {
        return s;
    }
    if let Ok(s) = std::env::var("JCODE_SESSION_ID")
        && !s.is_empty()
    {
        return s;
    }
    format!("sid-{}", crate::sys::session_id())
}

fn capacity() -> usize {
    std::env::var("JUSTRUST_SLOTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_SLOTS)
}

/// The shared target dir for the workspace, as cargo resolves it (config,
/// workspace root). About 20 ms.
pub(crate) fn shared_target_dir(args: &[OsString]) -> Option<PathBuf> {
    let metadata = directory_metadata(Path::new("."), args).ok()?;
    shared_target_from_metadata(&metadata)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CargoDirectories {
    target_directory: Option<PathBuf>,
    build_directory: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DirMetaCacheEntry {
    version: u32,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    files: Vec<(PathBuf, Option<(i128, u64)>)>,
    directories: CargoDirectories,
}

const DIR_META_CACHE_VERSION: u32 = 1;

fn dir_meta_env() -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            k == "CARGO_TARGET_DIR"
                || k == "CARGO_HOME"
                || k == "HOME"
                || k.starts_with("CARGO_BUILD_")
        })
        .collect();
    vars.sort();
    vars
}

fn file_stamp(path: &Path) -> Option<(i128, u64)> {
    let md = std::fs::metadata(path).ok()?;
    let (s, ns) = crate::sys::mtime(&md);
    Some((s as i128 * 1_000_000_000 + ns as i128, md.len()))
}

fn dir_meta_watched_files(
    canonical_cwd: &Path,
    extra_manifest: Option<&Path>,
) -> Vec<(PathBuf, Option<(i128, u64)>)> {
    let mut paths = Vec::new();
    for dir in canonical_cwd.ancestors() {
        paths.push(dir.join("Cargo.toml"));
        paths.push(dir.join(".cargo/config.toml"));
        paths.push(dir.join(".cargo/config"));
    }
    let cargo_home = std::env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
    if let Some(ch) = cargo_home {
        paths.push(ch.join("config.toml"));
        paths.push(ch.join("config"));
    }
    if let Some(m) = extra_manifest
        && !paths.iter().any(|p| p == m)
    {
        paths.push(m.to_path_buf());
    }
    paths
        .into_iter()
        .map(|p| {
            let stamp = file_stamp(&p);
            (p, stamp)
        })
        .collect()
}

fn dir_meta_cache_path(canonical_cwd: &Path) -> Option<PathBuf> {
    let home = paths::home().ok()?;
    let key = crate::remote_checkpoint::digest(canonical_cwd.as_os_str().as_encoded_bytes());
    Some(home.join("dir-meta-cache").join(format!("{key}.json")))
}

fn load_cached_directories(canonical_cwd: &Path) -> Option<CargoDirectories> {
    let path = dir_meta_cache_path(canonical_cwd)?;
    let bytes = std::fs::read(&path).ok()?;
    let entry: DirMetaCacheEntry = serde_json::from_slice(&bytes).ok()?;
    if entry.version != DIR_META_CACHE_VERSION || entry.cwd != canonical_cwd {
        return None;
    }
    if entry.env != dir_meta_env() {
        return None;
    }
    for (file, expected) in &entry.files {
        if file_stamp(file) != *expected {
            return None;
        }
    }
    Some(entry.directories)
}

fn save_cached_directories(canonical_cwd: &Path, directories: &CargoDirectories) {
    let Some(path) = dir_meta_cache_path(canonical_cwd) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let extra_manifest = directories
        .target_directory
        .as_deref()
        .and_then(|t| t.parent())
        .map(|p| p.join("Cargo.toml"));
    let entry = DirMetaCacheEntry {
        version: DIR_META_CACHE_VERSION,
        cwd: canonical_cwd.to_path_buf(),
        env: dir_meta_env(),
        files: dir_meta_watched_files(canonical_cwd, extra_manifest.as_deref()),
        directories: directories.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&entry) else {
        return;
    };
    let tmp = parent.join(format!(
        ".tmp-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    let _ = std::fs::remove_file(&tmp);
}

fn shared_target_from_metadata(metadata: &CargoDirectories) -> Option<PathBuf> {
    let target = metadata.target_directory.as_ref()?;
    // A configured separate build dir would still serialize all targets and
    // makes the target-profile lock an invalid snapshot guard.
    if metadata
        .build_directory
        .as_ref()
        .is_some_and(|build| build != target)
    {
        return None;
    }
    Some(target.clone())
}

/// Resolve Cargo's output root, retaining causal diagnostics for artifact
/// downloads. Slot selection intentionally discards these errors and fails open.
pub fn target_dir_in_result(cwd: &Path, args: &[OsString]) -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    let metadata = directory_metadata(cwd, args)?;
    metadata
        .target_directory
        .context("Cargo metadata returned no target_directory")
}

fn directory_metadata(cwd: &Path, args: &[OsString]) -> anyhow::Result<CargoDirectories> {
    let (metadata_args, explicit_target) = target_metadata_options(args)?;
    let cacheable_cwd = if metadata_args.is_empty() {
        std::fs::canonicalize(cwd).ok()
    } else {
        None
    };
    let mut v = if let Some(ref canonical) = cacheable_cwd
        && let Some(cached) = load_cached_directories(canonical)
    {
        cached
    } else {
        let fetched = run_cargo_directory_metadata(cwd, &metadata_args)?;
        if let Some(ref canonical) = cacheable_cwd {
            save_cached_directories(canonical, &fetched);
        }
        fetched
    };
    // `metadata` has no --target-dir option. The build's explicit selector
    // takes precedence over environment and config, relative to its cwd.
    if let Some(target) = explicit_target {
        let target = if target.is_absolute() {
            target
        } else {
            cwd.join(target)
        };
        v.target_directory = Some(target);
    }
    Ok(v)
}

fn run_cargo_directory_metadata(
    cwd: &Path,
    metadata_args: &[OsString],
) -> anyhow::Result<CargoDirectories> {
    use anyhow::{Context, bail};
    // Artifact commands run outside the recorded-build environment. Managed-only
    // hosted machines intentionally have no system Cargo on PATH, so honor the
    // same explicit pin as the build without installing a different toolchain.
    let managed = crate::toolchain::resolve(cwd)?
        .and_then(|pin| crate::toolchain::available_for_build(&pin.spec));
    let cargo = match &managed {
        Some(tc) => tc.cargo(),
        None => paths::real_cargo().context("locating Cargo for target-directory metadata")?,
    };
    let mut cmd = Command::new(cargo);
    if let Some(tc) = managed {
        cmd.env("RUSTC", tc.bin("rustc"));
    }
    cmd.current_dir(cwd)
        .env("JUSTRUST_METADATA_DIRECTORIES_V1", "1");
    cmd.args([
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
        "--offline",
    ]);
    cmd.args(metadata_args);
    let out = cmd
        .stderr(Stdio::piped())
        .output()
        .context("running Cargo metadata to resolve target directory")?;
    if !out.status.success() {
        bail!(
            "Cargo metadata for {} failed ({}): {}",
            cwd.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    serde_json::from_slice(&out.stdout).context("decoding Cargo metadata target directory")
}

fn target_metadata_options(args: &[OsString]) -> anyhow::Result<(Vec<OsString>, Option<PathBuf>)> {
    let mut metadata = Vec::new();
    let mut target = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "--target-dir" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing --target-dir value"))?;
            anyhow::ensure!(!value.is_empty(), "empty --target-dir value");
            target = Some(PathBuf::from(value));
        } else if let Some(value) = arg.to_str().and_then(|s| s.strip_prefix("--target-dir=")) {
            anyhow::ensure!(!value.is_empty(), "empty --target-dir value");
            target = Some(PathBuf::from(value));
        } else if arg == "--manifest-path" || arg == "--config" || arg == "-m" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing value for {arg:?}"))?;
            metadata.push(arg.clone());
            metadata.push(value.clone());
        } else if arg
            .to_str()
            .is_some_and(|s| s.starts_with("--manifest-path=") || s.starts_with("--config="))
        {
            metadata.push(arg.clone());
        }
    }
    Ok((metadata, target))
}

fn try_lock(path: &Path) -> Option<File> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    f.try_lock().is_ok().then_some(f)
}

fn read_meta(path: &Path) -> Option<SlotMeta> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// How the run picked a slot from the pool.
#[derive(Debug, PartialEq)]
enum Pick {
    Sticky(usize),
    New(usize),
    Warm(usize),
    Reused(usize),
    /// Another run of the identical command held this slot; we waited for it.
    Joined(usize),
}

/// Pick a slot: this session's own, else an unused number below the cap,
/// else the least recently used existing one. `metas[i]` is None for slot
/// numbers that do not exist yet. `free(i)` tries to lock slot i.
#[cfg(test)]
fn pick(
    metas: &[Option<SlotMeta>],
    me: &str,
    free: impl FnMut(usize) -> bool,
) -> (Option<Pick>, usize) {
    pick_compatible(metas, me, |_| false, |_| true, free)
}

/// Prefer an idle slot that last ran this request before creating another
/// target tree. Compatibility is a locality hint, never a freshness proof:
/// Cargo still executes and validates every input, including build-script env.
/// `same_toolchain(i)`: slot i was last built by this run's compiler. The
/// session's own slot is only reused across requests with the same compiler:
/// a different rustc rebuilds every unit, so a cold slot costs no more and
/// keeps the old toolchain's tree warm for when it is selected again.
fn pick_compatible(
    metas: &[Option<SlotMeta>],
    me: &str,
    mut compatible: impl FnMut(usize) -> bool,
    mut same_toolchain: impl FnMut(usize) -> bool,
    mut free: impl FnMut(usize) -> bool,
) -> (Option<Pick>, usize) {
    let mut busy = 0;
    let mut tried = vec![false; metas.len()];
    let owned = metas
        .iter()
        .position(|m| m.as_ref().is_some_and(|m| m.owner == me));
    if let Some(i) = owned.filter(|&i| compatible(i)) {
        tried[i] = true;
        if free(i) {
            return (Some(Pick::Sticky(i)), busy);
        }
        busy += 1;
    }
    // Most recently used matching state is the best warm-cache candidate.
    // Probe under the same exclusive lease used for the whole build, so a
    // concurrent caller cannot allocate the same target tree.
    let mut warm: Vec<usize> = (0..metas.len())
        .filter(|&i| !tried[i] && metas[i].as_ref().is_some_and(|m| m.seeded) && compatible(i))
        .collect();
    warm.sort_by(|&a, &b| {
        metas[b]
            .as_ref()
            .unwrap()
            .last_used
            .total_cmp(&metas[a].as_ref().unwrap().last_used)
    });
    for i in warm {
        tried[i] = true;
        if free(i) {
            return (Some(Pick::Warm(i)), busy);
        }
        busy += 1;
    }
    // Session ownership alone does not mean the previous package set is warm.
    // Prefer exact matches above, but keep the sticky slot as the next choice.
    if let Some(i) = owned.filter(|&i| !tried[i] && same_toolchain(i)) {
        tried[i] = true;
        if free(i) {
            return (Some(Pick::Sticky(i)), busy);
        }
        busy += 1;
    }
    for i in 0..metas.len() {
        if metas[i].is_none() && !tried[i] {
            tried[i] = true;
            if free(i) {
                return (Some(Pick::New(i)), busy);
            }
            busy += 1;
        }
    }
    let mut order: Vec<usize> = (0..metas.len()).filter(|&i| !tried[i]).collect();
    order.sort_by(|&a, &b| {
        let t = |i: usize| metas[i].as_ref().map_or(0.0, |m| m.last_used);
        t(a).total_cmp(&t(b))
    });
    for i in order {
        if free(i) {
            return (Some(Pick::Reused(i)), busy);
        }
        busy += 1;
    }
    (None, busy)
}

/// `cp` flags for a copy-on-write clone that fails rather than copying:
/// GNU `--reflink=always`, macOS `-c` (clonefile on APFS).
const CP_CLONE: &str = if cfg!(target_os = "macos") {
    "-c"
} else {
    "--reflink=always"
};

/// `cp` flag to unlink the destination first instead of writing through
/// it: GNU `--remove-destination`; BSD `-f` does exactly that.
const CP_REMOVE_DESTINATION: &str = if cfg!(target_os = "macos") {
    "-f"
} else {
    "--remove-destination"
};

/// Filesystems that structurally do not support copy-on-write reflinks.
/// On these (e.g. hosted ext4 account disks, tmpfs), probing on every build
/// wastes a probe and produces noisy warnings.
#[cfg(target_os = "linux")]
fn known_non_reflink_fs(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: cpath is a valid NUL-terminated path and stat is a valid writable struct.
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    const EXT4_SUPER_MAGIC: i64 = 0xEF53;
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58F6;
    matches!(
        stat.f_type as i64,
        EXT4_SUPER_MAGIC | TMPFS_MAGIC | RAMFS_MAGIC
    )
}

#[cfg(not(target_os = "linux"))]
fn known_non_reflink_fs(_dir: &Path) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn reflink_supported(dir: &Path) -> bool {
    use std::os::fd::AsRawFd;
    if known_non_reflink_fs(dir) {
        return false;
    }
    let a = dir.join(format!(".reflink-probe-{}", std::process::id()));
    let b = dir.join(format!(".reflink-probe-{}.copy", std::process::id()));
    // Linux FICLONE ioctl (`_IOW(0x94, 9, int)`): zero subprocess overhead.
    const FICLONE: libc::Ioctl = 0x4004_9409;
    let ok = std::fs::write(&a, b"probe").is_ok()
        && File::open(&a)
            .and_then(|src| {
                let dst = File::create(&b)?;
                // SAFETY: src and dst are valid open file descriptors on the same fs.
                let rc = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE, src.as_raw_fd()) };
                Ok(rc == 0)
            })
            .unwrap_or(false);
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    ok
}

#[cfg(not(target_os = "linux"))]
fn reflink_supported(dir: &Path) -> bool {
    let a = dir.join(format!(".reflink-probe-{}", std::process::id()));
    let b = dir.join(format!(".reflink-probe-{}.copy", std::process::id()));
    let ok = std::fs::write(&a, b"probe").is_ok()
        && Command::new("cp")
            .arg(CP_CLONE)
            .arg(&a)
            .arg(&b)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    ok
}

fn cp_reflink(srcs: &[PathBuf], dst: &Path, extra: &[&str]) -> bool {
    if srcs.is_empty() {
        return true;
    }
    srcs.chunks(500).all(|chunk| {
        Command::new("cp")
            .arg("-a")
            .arg(CP_CLONE)
            .args(extra)
            .args(chunk)
            .arg(dst)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Reflink-copy many entries with several `cp` processes. Copying is bound
/// by per-file metadata work in the filesystem, which parallelizes: on the
/// Desktop target (28k deps files) 6 processes took 5.0s vs 8.8s for one.
const SEED_JOBS: usize = 6;

fn cp_parallel(jobs: &[(PathBuf, PathBuf)], extra: &[&str]) -> bool {
    use std::collections::BTreeMap;
    let mut by_dst: BTreeMap<&Path, Vec<PathBuf>> = BTreeMap::new();
    for (src, dst) in jobs {
        by_dst.entry(dst.as_path()).or_default().push(src.clone());
    }
    // Small batches pulled from a shared queue by SEED_JOBS workers, so one
    // huge directory does not leave the other workers idle.
    let mut work: Vec<(Vec<PathBuf>, PathBuf)> = Vec::new();
    for (dst, srcs) in by_dst {
        for chunk in srcs.chunks(256) {
            work.push((chunk.to_vec(), dst.to_path_buf()));
        }
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let ok = std::sync::atomic::AtomicBool::new(true);
    std::thread::scope(|s| {
        for _ in 0..SEED_JOBS.min(work.len()) {
            s.spawn(|| {
                use std::sync::atomic::Ordering::Relaxed;
                while let Some((srcs, dst)) = work.get(next.fetch_add(1, Relaxed)) {
                    if !ok.load(Relaxed) {
                        return;
                    }
                    if !cp_reflink(srcs, dst, extra) {
                        ok.store(false, Relaxed);
                    }
                }
            });
        }
    });
    ok.into_inner()
}

fn children(dir: &Path, max_age: Option<Duration>) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    rd.flatten()
        .filter(|e| {
            max_age.is_none_or(|max| {
                e.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age <= max)
            })
        })
        .map(|e| e.path())
        .collect()
}

/// Unit dirs of Cargo's per-package build layout (stable since 1.100):
/// `build/<package>/<hash>/` holds `fingerprint/` beside `out/` and `run/`,
/// and there is no `.fingerprint/` or `deps/`. Empty for the older layout,
/// whose `build/<package>-<hash>/` dirs have no `fingerprint` child.
fn package_units(package: &Path) -> Vec<PathBuf> {
    children(package, None)
        .into_iter()
        .filter(|unit| unit.join("fingerprint").is_dir())
        .collect()
}

/// Whether a profile dir holds built units in either layout, so there is
/// something to seed a slot from (or the slot was seeded).
fn has_units(profile: &Path) -> bool {
    profile.join(".fingerprint").is_dir()
        || children(&profile.join("build"), None)
            .iter()
            .any(|package| !package_units(package).is_empty())
}

/// Copy jobs for `build/`, split so fingerprints can go first:
/// (fingerprint dirs, everything else). Old-layout dirs are copied whole.
/// Creates the destination unit dirs. None if one cannot be created.
type CopyJobs = Vec<(PathBuf, PathBuf)>;
fn build_jobs(shared: &Path, slot: &Path) -> Option<(CopyJobs, CopyJobs)> {
    let (mut fingerprints, mut rest) = (Vec::new(), Vec::new());
    let dst_build = slot.join("build");
    std::fs::create_dir_all(&dst_build).ok()?;
    for package in children(&shared.join("build"), None) {
        let units = package_units(&package);
        let Some(name) = package.file_name() else {
            continue;
        };
        if units.is_empty() {
            rest.push((package, dst_build.clone()));
            continue;
        }
        let dst_package = dst_build.join(name);
        std::fs::create_dir_all(&dst_package).ok()?;
        for entry in children(&package, None) {
            let Some(name) = entry.file_name() else {
                continue;
            };
            if !units.contains(&entry) {
                rest.push((entry, dst_package.clone()));
                continue;
            }
            let dst_unit = dst_package.join(name);
            std::fs::create_dir_all(&dst_unit).ok()?;
            for part in children(&entry, None) {
                if part.file_name().is_some_and(|n| n == "fingerprint") {
                    fingerprints.push((part, dst_unit.clone()));
                } else {
                    rest.push((part, dst_unit.clone()));
                }
            }
        }
    }
    Some((fingerprints, rest))
}

/// Only skip a copy the recording shim will redirect back to this exact
/// shared tree. Clippy has its own in-process driver, and wrappers or Cargo
/// configuration can bypass the shim or disable sharing after slot selection.
fn redirects_incremental(
    shared: &Path,
    slot: &Path,
    args: &[OsString],
    get: impl Fn(&str) -> Option<OsString>,
) -> bool {
    matches!(
        crate::record::subcommand(args).as_deref(),
        Some("check" | "c" | "test" | "t" | "build" | "b" | "run" | "r")
    ) && !args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--config" || a.as_encoded_bytes().starts_with(b"--config="))
        && get("JUSTRUST_SHARED_INCREMENTAL").is_none_or(|v| v != "0")
        && [
            "JUSTRUST_CARGO_RESIDENT_DIR",
            "JUSTRUST_SHARED_INCREMENTAL_DIR",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        ]
        .iter()
        .all(|name| get(name).is_none())
        && slot.to_str().is_some()
        && crate::shim::shared_incremental_dir(&slot.join("incremental"), None)
            == Some(shared.join("incremental"))
}

/// Reflink-copy the shared profile dir into the slot's profile dir.
///
/// Order matters because the shared dir may be in use by another cargo:
/// fingerprints are copied before the artifacts they describe, so a copied
/// fingerprint never claims an artifact newer than the copied one. An artifact
/// newer than its fingerprint only makes cargo rebuild that unit. That holds
/// in both layouts: `.fingerprint/` first in the old one, each unit's
/// `fingerprint/` first in the per-package one.
fn seed(shared: &Path, slot: &Path, copy_incremental: bool) -> bool {
    let stage = |subs: &[(&str, Option<Duration>)]| -> bool {
        let mut jobs = Vec::new();
        for (sub, max_age) in subs {
            let dst = slot.join(sub);
            if std::fs::create_dir_all(&dst).is_err() {
                return false;
            }
            if *sub == "incremental" && !copy_incremental {
                continue;
            }
            for src in children(&shared.join(sub), *max_age) {
                jobs.push((src, dst.clone()));
            }
        }
        cp_parallel(&jobs, &[])
    };
    let Some((fingerprints, build)) = build_jobs(shared, slot) else {
        return false;
    };
    stage(&[(".fingerprint", None)])
        && cp_parallel(&fingerprints, &[])
        && cp_parallel(&build, &[])
        && stage(&[
            ("deps", None),
            ("examples", None),
            ("incremental", Some(INCREMENTAL_MAX_AGE)),
        ])
}

/// The unit hash in an artifact file name: `libfoo-<16 hex>.rlib`,
/// `foo-<16 hex>.d`, `foo-<16 hex>` (test binary). Crate names in `deps/`
/// use underscores, so the first `-<16 hex>` followed by `.` or the end is it.
fn artifact_hash(name: &str) -> Option<&str> {
    let b = name.as_bytes();
    // Byte-wise: `str::get` would abort the whole search when a 16-byte
    // window ends inside a multi-byte char before the real hash (proven
    // model: verify/verus/src/unit_hash.rs).
    for (i, _) in name.match_indices('-') {
        let Some(h) = b.get(i + 1..i + 17) else {
            break;
        };
        let end_ok = b.get(i + 17).is_none_or(|&c| c == b'.');
        if end_ok
            && h.iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            // All-ASCII window right after an ASCII '-': valid boundaries.
            return name.get(i + 1..i + 17);
        }
    }
    None
}

/// The unit hash of a `.fingerprint/<name>-<hash>` or `build/<name>-<hash>` dir.
fn dir_hash(name: &str) -> Option<&str> {
    let (_, h) = name.rsplit_once('-')?;
    // Lowercase only, like `artifact_hash`, so both parsers agree on a unit.
    (h.len() == 16
        && h.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
    .then_some(h)
}

/// Unit dirs under `.fingerprint`, keyed by name, with the newest mtime of
/// the files inside (cargo rewrites them in place, so the dir's own mtime
/// does not move).
fn fingerprint_units(profile: &Path) -> std::collections::HashMap<String, SystemTime> {
    let mut out = std::collections::HashMap::new();
    let Ok(rd) = std::fs::read_dir(profile.join(".fingerprint")) else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if dir_hash(&name).is_none() {
            continue;
        }
        let newest = std::fs::read_dir(e.path())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| f.metadata().ok()?.modified().ok())
            .max()
            .unwrap_or(SystemTime::UNIX_EPOCH);
        out.insert(name, newest);
    }
    out
}

/// Units to bring from the shared dir into a slot: those the slot lacks and
/// those the shared dir rebuilt after the slot's copy. A unit the slot built
/// itself more recently is never touched.
fn stale_units(
    shared: &std::collections::HashMap<String, SystemTime>,
    slot: &std::collections::HashMap<String, SystemTime>,
) -> (Vec<String>, Vec<String>) {
    let mut missing = Vec::new();
    let mut newer = Vec::new();
    for (name, &t) in shared {
        match slot.get(name) {
            None => missing.push(name.clone()),
            Some(&mine) if t > mine => newer.push(name.clone()),
            Some(_) => {}
        }
    }
    missing.sort();
    newer.sort();
    (missing, newer)
}

/// Mtime of the shared dirs cargo writes into whenever it builds anything.
/// If unchanged since the last refresh there is nothing new to copy.
fn shared_stamp(shared: &Path) -> f64 {
    [".fingerprint", "deps", "build"]
        .iter()
        .filter_map(|d| std::fs::metadata(shared.join(d)).ok()?.modified().ok())
        .filter_map(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .fold(0.0, f64::max)
}

/// Whether two copies of one unit's fingerprint dir record the same state:
/// the hash files (no extension, not `dep-*` or `invoked.timestamp`) match.
fn same_fingerprint(a: &Path, b: &Path) -> bool {
    let hashes = |d: &Path| -> Option<Vec<(String, Vec<u8>)>> {
        let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(d)
            .ok()?
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                (!n.contains('.') && !n.starts_with("dep-"))
                    .then(|| Some((n, std::fs::read(e.path()).ok()?)))
                    .flatten()
            })
            .collect();
        v.sort();
        Some(v)
    };
    matches!((hashes(a), hashes(b)), (Some(x), Some(y)) if !x.is_empty() && x == y)
}

/// What a refresh did.
#[derive(Debug, Default, PartialEq)]
struct Refresh {
    missing: usize,
    newer: usize,
    files: usize,
}

/// Bring a slot up to date with units the shared dir built since the slot
/// was seeded (Cargo.lock bump, gpui rev, an upstream crate rebuilt by
/// `cargo build`). The unit is the safe granule: its fingerprint dir, its
/// `build/` dir, and every `deps/` file carrying its hash, copied together
/// with mtimes preserved. Cargo's fingerprints then decide freshness as
/// usual: a copied unit whose inputs or dependencies differ in the slot is
/// simply rebuilt.
///
/// Only the `.fingerprint/` layout is refreshed. Units in the per-package
/// layout (Cargo 1.100+) are not listed here, so a slot seeded from one is
/// left alone and Cargo rebuilds what changed inside the slot: correct, but
/// without the copy shortcut.
///
/// The caller holds the slot's flock and a shared flock on the shared dir's
/// build lock, so neither side is being written. Crash safety: a replaced
/// unit's old fingerprint is deleted first and the new fingerprint is copied
/// last, so an interrupted refresh leaves units without a fingerprint, which
/// cargo always rebuilds.
fn refresh(shared: &Path, slot: &Path) -> Option<Refresh> {
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| fingerprint_units(shared));
        let b = fingerprint_units(slot);
        (a.join().unwrap_or_default(), b)
    });
    let (mut missing, mut newer) = stale_units(&a, &b);
    // Workspace-local units are never taken from the shared dir: their unit
    // hash does not depend on the checkout, so a `git worktree` building with
    // CARGO_TARGET_DIR=<this target> writes its own sources' artifacts under
    // the same names. Copied in, they carry fresh mtimes and look up to date
    // for this checkout's sources (wrong code, or E0463/E0460 when the
    // rmeta/rlib set is mixed; FINDINGS 2026-10-10). The slot builds its own
    // local crates; refresh exists for dependency changes.
    let local = LocalUnits::new(shared);
    missing.retain(|u| !local.is_local(u));
    newer.retain(|u| !local.is_local(u));
    // Same unit, rebuilt in both places to the same state: copying would only
    // bump mtimes and make the slot's dependents look stale.
    newer.retain(|u| {
        !same_fingerprint(
            &shared.join(".fingerprint").join(u),
            &slot.join(".fingerprint").join(u),
        )
    });
    let mut r = Refresh {
        missing: missing.len(),
        newer: newer.len(),
        files: 0,
    };
    if missing.is_empty() && newer.is_empty() {
        return Some(r);
    }
    let units: Vec<&String> = missing.iter().chain(&newer).collect();
    let hashes: std::collections::HashSet<&str> =
        units.iter().filter_map(|u| dir_hash(u)).collect();

    // Drop the slot's older copies of units being replaced.
    if !newer.is_empty() {
        let replaced: std::collections::HashSet<&str> =
            newer.iter().filter_map(|u| dir_hash(u)).collect();
        for u in &newer {
            std::fs::remove_dir_all(slot.join(".fingerprint").join(u)).ok();
            std::fs::remove_dir_all(slot.join("build").join(u)).ok();
        }
        for f in std::fs::read_dir(slot.join("deps"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if artifact_hash(&f.file_name().to_string_lossy()).is_some_and(|h| replaced.contains(h))
            {
                let p = f.path();
                if p.is_dir() {
                    std::fs::remove_dir_all(&p).ok();
                } else {
                    std::fs::remove_file(&p).ok();
                }
            }
        }
    }

    // Artifacts first.
    let mut jobs = Vec::new();
    for sub in ["build", "deps"] {
        let dst = slot.join(sub);
        std::fs::create_dir_all(&dst).ok()?;
        for e in std::fs::read_dir(shared.join(sub))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let h = if sub == "build" {
                dir_hash(&name)
            } else {
                artifact_hash(&name)
            };
            if h.is_some_and(|h| hashes.contains(h)) {
                jobs.push((e.path(), dst.clone()));
            }
        }
    }
    r.files = jobs.len();
    let fp_dst = slot.join(".fingerprint");
    let fp_jobs: Vec<(PathBuf, PathBuf)> = units
        .iter()
        .map(|u| (shared.join(".fingerprint").join(u), fp_dst.clone()))
        .collect();
    // --remove-destination: never write through a hardlink (deps files are
    // hardlinked to uplifted outputs) or into a mapped binary.
    if !cp_parallel(&jobs, &[CP_REMOVE_DESTINATION]) {
        return None;
    }
    // Then the fingerprints that vouch for them.
    if !cp_parallel(&fp_jobs, &[CP_REMOVE_DESTINATION]) {
        for u in &units {
            std::fs::remove_dir_all(fp_dst.join(u)).ok();
        }
        return None;
    }
    Some(r)
}

/// Decides whether a unit belongs to a workspace member: rustc writes
/// workspace sources into dep-info as relative paths and everything else
/// (registry, git, path deps outside the workspace) as absolute ones. Decided
/// per package, so run-build-script units (no dep-info of their own) follow
/// their package's lib. Only the dep-info files of the packages asked about
/// are read.
struct LocalUnits {
    /// `.d` file names in `deps/`, by crate-name prefix.
    dinfo: std::collections::HashMap<String, Vec<PathBuf>>,
    cache: std::cell::RefCell<std::collections::HashMap<String, bool>>,
}

impl LocalUnits {
    fn new(shared: &Path) -> Self {
        let mut dinfo: std::collections::HashMap<String, Vec<PathBuf>> = Default::default();
        for e in std::fs::read_dir(shared.join("deps"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if let Some(stem) = name.strip_suffix(".d")
                && let Some((krate, h)) = stem.rsplit_once('-')
                && dir_hash(stem) == Some(h)
            {
                dinfo.entry(krate.to_owned()).or_default().push(e.path());
            }
        }
        LocalUnits {
            dinfo,
            cache: Default::default(),
        }
    }

    fn is_local(&self, unit: &str) -> bool {
        let Some((pkg, _)) = unit.rsplit_once('-') else {
            return false;
        };
        if let Some(&v) = self.cache.borrow().get(pkg) {
            return v;
        }
        let krate = pkg.replace('-', "_");
        let v = self
            .dinfo
            .get(&krate)
            .into_iter()
            .flatten()
            .find_map(|p| {
                use std::io::Read;
                // The first source is near the start; .d files run to MBs.
                let mut head = Vec::with_capacity(4096);
                File::open(p).ok()?.take(4096).read_to_end(&mut head).ok()?;
                dep_info_is_local(&String::from_utf8_lossy(&head))
            })
            .unwrap_or(false);
        self.cache.borrow_mut().insert(pkg.to_owned(), v);
        v
    }
}

/// Whether a dep-info file's first source is relative (a workspace member).
/// None when it lists no sources.
fn dep_info_is_local(text: &str) -> Option<bool> {
    let line = text.lines().next()?;
    // `<target>: <src> <src> ...`; the target is absolute and may contain ':'
    // only in exotic paths, so split at the first ": ".
    let (_, srcs) = line.split_once(": ")?;
    let first = srcs.split_whitespace().next()?;
    Some(!first.starts_with('/'))
}

/// Crates rustc could not load from a slot: `E0463 can't find crate for
/// `x`` (the extern file is unreadable or inconsistent) and `E0460 found
/// possibly newer version of crate `x` which `y` depends on` (an rmeta/rlib
/// set mixing two builds). Both mean the slot's artifacts disagree with its
/// fingerprints, which cargo cannot detect by itself.
fn unloadable_crates<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    let tick =
        |s: &str| -> Vec<String> { s.split('`').skip(1).step_by(2).map(str::to_owned).collect() };
    for l in lines {
        if let Some(rest) = l.strip_prefix("error[E0463]: can't find crate for ") {
            out.extend(tick(rest).into_iter().take(1));
        } else if let Some(rest) =
            l.strip_prefix("error[E0460]: found possibly newer version of crate ")
        {
            out.extend(tick(rest).into_iter().take(2));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// After a failed slot run: if rustc could not load crates that the slot
/// claims are fresh, delete those crates' fingerprints in the slot so the
/// next run rebuilds them, and say so. A crate that is genuinely missing
/// (a typo in `use`) has no units in the slot and is left alone.
pub fn heal_after_failure<'a>(
    info: &SlotInfo,
    args: &[OsString],
    lines: impl Iterator<Item = &'a str>,
) {
    if info.slot.is_none() {
        return;
    }
    let crates = unloadable_crates(lines);
    if crates.is_empty() {
        return;
    }
    let fp = Path::new(&info.target_dir)
        .join(profile_dir(args))
        .join(".fingerprint");
    let mut removed = 0;
    for e in std::fs::read_dir(&fp).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some((pkg, _)) = name.rsplit_once('-') else {
            continue;
        };
        if dir_hash(&name).is_some() && crates.iter().any(|c| *c == pkg.replace('-', "_")) {
            std::fs::remove_dir_all(e.path()).ok();
            removed += 1;
        }
    }
    if removed > 0 {
        eprintln!(
            "justrust: slot {}: rustc could not load {} although cargo considered them fresh \
             (inconsistent artifacts in the slot). Invalidated {removed} units; the next run \
             rebuilds them.",
            info.slot.unwrap_or_default(),
            crates.join(", ")
        );
    }
}

/// Exclude native, fine-grained, and legacy Cargo writers without waiting.
fn snapshot_guard(profile: &Path) -> Option<(File, File)> {
    let native = try_lock(&profile.join(".cargo-build-lock"))?;
    let legacy = try_lock(&profile.join(".cargo-lock"))?;
    Some((native, legacy))
}

/// Only ordinary local invocations may avoid starting a private pool on APFS.
/// Explicit session ownership, hosted workers and compiler overrides keep the
/// existing selection policy, including its compiler-specific sticky slots.
fn automatic_mac_request(args: &[OsString], get: impl Fn(&str) -> Option<OsString>) -> bool {
    if [
        crate::route::ON_AGENT,
        "JUSTRUST_SLOTS",
        "JUSTRUST_SLOTS_ALL",
        "JUSTRUST_SLOT_SESSION",
        "JCODE_SESSION_ID",
        "RUSTC",
        "CARGO_BUILD_RUSTC",
        "RUSTUP_TOOLCHAIN",
    ]
    .iter()
    .any(|name| get(name).is_some())
    {
        return false;
    }
    get("JUSTRUST_TOOLCHAIN")
        .is_none_or(|tc| matches!(tc.to_str(), Some("" | "system" | "off" | "0" | "none")))
        && !args.iter().take_while(|a| *a != "--").any(|arg| {
            arg.to_str().is_some_and(|s| {
                s.starts_with('+') || s == "--config" || s.starts_with("--config=")
            })
        })
}

/// Never bypass a private lease (even one still seeding, before its metadata
/// exists). The probe is advisory: Cargo still locks and validates every input.
fn idle_before_first_slot(root: &Path, shared: &Path) -> bool {
    let empty = match std::fs::read_dir(root) {
        Ok(mut entries) => entries.next().is_none(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    if !empty {
        return false;
    }
    let Some((native, legacy)) = snapshot_guard(shared) else {
        return false;
    };
    // A concurrent fork can briefly share our open descriptors until exec.
    let _ = native.unlock();
    let _ = legacy.unlock();
    true
}

/// This can only decline a slot. Never use an inferred directory to allocate,
/// seed or refresh a slot, cache Cargo metadata, or locate returned artifacts.
/// The first check after `build` has no directory cache yet. At a plain
/// workspace root we can prove the existing shared fallback without spawning
/// `cargo metadata`. Any ambiguity takes the normal path, including contention.
fn idle_default_workspace(
    cwd: &Path,
    args: &[OsString],
    daemon_child: bool,
    get: impl Fn(&str) -> Option<OsString>,
    shares_idle_target: impl FnOnce(&Path) -> bool,
) -> bool {
    let mut argv = args.iter().take_while(|a| *a != "--");
    if !matches!(
        argv.next().and_then(|a| a.to_str()),
        Some("check" | "test" | "c" | "t")
    ) || !argv.all(|arg| {
        arg.to_str().is_some_and(|s| {
            !s.starts_with(['-', '+'])
                || matches!(
                    s,
                    "--offline"
                        | "--locked"
                        | "--frozen"
                        | "--lib"
                        | "--tests"
                        | "--no-run"
                        | "--all-targets"
                        | "--workspace"
                        | "--release"
                        | "-r"
                        | "-p"
                        | "--package"
                )
        })
    }) {
        return false;
    }
    // Linux buildd propagates even the implicit client SID. This exception
    // only applies on filesystems that would keep an idle target shared anyway.
    if !automatic_mac_request(args, |k| {
        let v = get(k)?;
        if daemon_child
            && k == "JUSTRUST_SLOT_SESSION"
            && v.to_str()
                .and_then(|s| s.strip_prefix("sid-"))
                .is_some_and(|sid| sid.parse::<u32>().is_ok())
        {
            return None;
        }
        Some(v)
    }) || [
        "JUSTRUST_REAL_CARGO",
        "CARGO",
        "CARGO_BUILD_TARGET",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_TARGET_DIR",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        crate::buildd::GUESS_ENV,
    ]
    .iter()
    .any(|k| get(k).is_some())
    {
        return false;
    }
    let target = cwd.join("target");
    let root = target.join("justrust-slots");
    let shared = target.join(profile_dir(args));
    let absent = |p: &Path| matches!(p.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if !absent(&root) || crate::toolchain::project_pinned(cwd) {
        return false;
    }
    let cargo_home = get("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| get("HOME").map(|home| PathBuf::from(home).join(".cargo")));
    let clean = |dir: &Path| absent(&dir.join("config")) && absent(&dir.join("config.toml"));
    if !cargo_home.is_some_and(|home| home.is_absolute() && clean(&home))
        || !cwd.ancestors().all(|dir| clean(&dir.join(".cargo")))
    {
        return false;
    }
    // A member can have a stale local target. Require a real workspace
    // table, or a standalone package with no possible parent workspace.
    let manifest = cwd.join("Cargo.toml");
    if !manifest
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 16 * 1024)
    {
        return false;
    }
    let Some(t) = std::fs::read_to_string(manifest)
        .ok()
        .and_then(|s| toml::from_str::<toml::Table>(&s).ok())
    else {
        return false;
    };
    if !t.get("workspace").is_some_and(toml::Value::is_table)
        && !(t
            .get("package")
            .and_then(toml::Value::as_table)
            .is_some_and(|p| !p.contains_key("workspace"))
            && cwd
                .ancestors()
                .skip(1)
                .all(|d| absent(&d.join("Cargo.toml"))))
    {
        return false;
    }
    // Nothing can be seeded before the very first build. Do not create the
    // target directory or even a lock file when checking an inferred path.
    if absent(&target) {
        return true;
    }
    if !target.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return false;
    }
    if absent(&shared) {
        return true;
    }
    if !shared.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !shares_idle_target(&target)
        || !has_units(&shared)
    {
        return false;
    }
    let probe = |name: &str| -> Option<File> {
        let path = shared.join(name);
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let f = std::fs::OpenOptions::new().write(true).open(path).ok()?;
        f.try_lock().ok()?;
        Some(f)
    };
    let Some(native) = probe(".cargo-build-lock") else {
        return false;
    };
    let legacy = probe(".cargo-lock");
    let _ = native.unlock();
    legacy.is_some_and(|file| file.unlock().is_ok()) && absent(&root)
}

fn same_compile_request(a: &str, b: &str) -> bool {
    // Idle-slot locality only. In-flight joins still require exact equality.
    fn fields(key: &str) -> impl Iterator<Item = &str> {
        key.split('\0')
            .filter(|arg| *arg != "--no-run" && !arg.starts_with("--message-format="))
    }
    a == b || fields(a).eq(fields(b))
}

fn has_compatible_profile(
    root: &Path,
    profile: &Path,
    metas: &[Option<SlotMeta>],
    owner: &str,
    key: &str,
    warm_reuse: bool,
) -> bool {
    metas.iter().enumerate().any(|(n, meta)| {
        meta.as_ref().is_some_and(|meta| {
            (meta.owner == owner
                || (warm_reuse
                    && std::fs::read_to_string(root.join(format!("{n}.req")))
                        .is_ok_and(|request| same_compile_request(&request, key))))
                && has_units(&root.join(n.to_string()).join(profile))
        })
    })
}

/// Locality hint for joining and idle reuse: working dir, cargo arguments
/// (before `--`: test filters do not change what is compiled), and common
/// compiler environment inputs. Not an artifact cache key: arbitrary inputs
/// such as build-script environment and source edits are validated by Cargo,
/// which always runs again. Never use this to share a result or skip a build.
fn request_key(args: &[OsString]) -> String {
    let tc = TOOLCHAIN.lock().unwrap().clone();
    request_key_for(args, &tc)
}

fn request_key_for(args: &[OsString], tc: &str) -> String {
    let mut k = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    for a in args
        .iter()
        .map(|a| a.to_string_lossy())
        .take_while(|a| a != "--")
    {
        k.push('\0');
        k.push_str(&a);
    }
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(n, _)| {
            n.starts_with("CARGO_") && !n.starts_with("CARGO_TERM_") && n != "CARGO_HOME"
                || [
                    "RUSTFLAGS",
                    "RUSTDOCFLAGS",
                    "RUSTC_WRAPPER",
                    "RUSTC",
                    "RUSTUP_TOOLCHAIN",
                ]
                .contains(&n.as_str())
        })
        .collect();
    env.sort();
    for (n, v) in env {
        k.push_str(&format!("\0{n}={v}"));
    }
    if !tc.is_empty() {
        k.push_str(&format!("\0toolchain={tc}"));
    }
    k
}

/// Longest wait for an identical run before compiling in parallel anyway.
fn join_max_wait() -> Duration {
    Duration::from_secs_f64(env_f64("JUSTRUST_JOIN_WAIT", 300.0).max(0.0))
}

/// The run id of the build this process records, for `<n>.run`.
static OWNER_RUN: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Identity of the compiler this build runs: a hash of the resolved rustc
/// binary and its driver library (path, size, times), so a promoted
/// toolchain installed under the same name is a different toolchain. Part
/// of the request key, so warm reuse and joins never cross compilers.
static TOOLCHAIN: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The [`TOOLCHAIN`] key for a rustc: its identity hashed, else its path.
pub fn toolchain_key(rustc: &Path) -> String {
    let id = crate::depcache::rustc_identity(rustc)
        .unwrap_or_else(|| rustc.to_string_lossy().into_owned());
    let mut h = crate::depcache::H128::new();
    h.field(b"slot-toolchain-v1");
    h.field(id.as_bytes());
    h.hex()[..16].to_owned()
}

/// [`acquire`], naming the run in the slot so a run that joins it can say
/// which build it waited for.
/// `toolchain` identifies the compiler the build runs (see [`TOOLCHAIN`]).
pub fn acquire_for(args: &[OsString], run_id: &str, toolchain: &str) -> Option<Slot> {
    *OWNER_RUN.lock().unwrap() = run_id.to_owned();
    *TOOLCHAIN.lock().unwrap() = toolchain.to_owned();
    acquire(args)
}

/// The build daemon's stamp of the sources this build was started for
/// (`buildd::STAMP_ENV`); empty when it has none.
fn source_stamp() -> String {
    crate::buildd::build_stamp().unwrap_or_default()
}

/// `<n>.run`: the run building in slot `n` and its source stamp.
fn read_owner(root: &Path, n: usize) -> (String, String) {
    let s = std::fs::read_to_string(root.join(format!("{n}.run"))).unwrap_or_default();
    let mut l = s.lines();
    (
        l.next().unwrap_or_default().to_owned(),
        l.next().unwrap_or_default().to_owned(),
    )
}

/// If a slot is held right now by a run with the same request key, wait for
/// it to finish and take that slot. Two identical builds in parallel compile
/// the same crates twice and compete for the CPU (pair 15s vs 10-12s when
/// the second waited on the shared dir's lock, FINDINGS section 7). Waiting
/// and then running cargo in the finished slot costs one no-op cargo.
fn join_identical(root: &Path, cap: usize, key: &str) -> (Option<(usize, File)>, f64) {
    join_identical_at(root, cap, key, &source_stamp())
}

/// [`join_identical`] for a run whose sources have `stamp`. The same command
/// started before an edit builds other sources: this run would wait and
/// then compile anyway (in a week on the hosted machine 30 of 47 joined runs
/// compiled after waiting, 13 of them because a source file had changed),
/// so it takes another slot instead. Unknown stamps join.
fn join_identical_at(
    root: &Path,
    cap: usize,
    key: &str,
    stamp: &str,
) -> (Option<(usize, File)>, f64) {
    if std::env::var("JUSTRUST_JOIN").as_deref() == Ok("0") {
        return (None, 0.0);
    }
    let Some(n) = (0..cap).find(|n| {
        std::fs::read_to_string(root.join(format!("{n}.req"))).is_ok_and(|k| k == key)
            && try_lock_probe(&root.join(format!("{n}.lock")))
    }) else {
        return (None, 0.0);
    };
    let theirs = read_owner(root, n).1;
    if !stamp.is_empty() && !theirs.is_empty() && theirs != stamp {
        eprintln!(
            "justrust: the same command is running in slot {n} on other sources; \
             not waiting for it"
        );
        return (None, 0.0);
    }
    eprintln!(
        "justrust: an identical build is running in slot {n}; waiting for it instead of \
         compiling the same crates twice (JUSTRUST_JOIN=0 disables)"
    );
    wait_for_identical(root, n, key, join_max_wait())
}

fn wait_for_identical(
    root: &Path,
    n: usize,
    key: &str,
    max: Duration,
) -> (Option<(usize, File)>, f64) {
    let t = Instant::now();
    loop {
        if !std::fs::read_to_string(root.join(format!("{n}.req"))).is_ok_and(|k| k == key) {
            return (None, t.elapsed().as_secs_f64());
        }
        if let Some(f) = try_lock(&root.join(format!("{n}.lock"))) {
            // The previous owner may have finished and a different request
            // may have acquired this slot during our polling interval.
            if !std::fs::read_to_string(root.join(format!("{n}.req"))).is_ok_and(|k| k == key) {
                return (None, t.elapsed().as_secs_f64());
            }
            return (Some((n, f)), t.elapsed().as_secs_f64());
        }
        if t.elapsed() >= max {
            eprintln!(
                "justrust: still running after {:.0}s, building in parallel",
                max.as_secs_f64()
            );
            return (None, t.elapsed().as_secs_f64());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// True when someone holds the lock (non-blocking probe, released at once).
fn try_lock_probe(path: &Path) -> bool {
    match try_lock(path) {
        Some(f) => {
            // Unlock explicitly instead of on close: a child another thread
            // is forking shares this open file until it execs, and would
            // hold the probe's lock until then (seen in CI as a slot that
            // looked busy right after an idle probe).
            let _ = f.unlock();
            false
        }
        None => path.exists(),
    }
}

/// Check the existing success marker or probe once. Do not cache failures:
/// permissions, mount configuration, or the copy tool can change later.
/// The injected probe keeps the diagnostic tests independent of filesystem type.
fn reflink_available(
    root: &Path,
    probe: impl FnOnce(&Path) -> bool,
    diagnostic: &mut impl std::io::Write,
) -> bool {
    let marker = root.join(".reflink-ok");
    if marker.exists() {
        return true;
    }
    if !probe(root) {
        // Best effort only: a diagnostic write failure must not affect allocation.
        let _ = writeln!(
            diagnostic,
            "justrust: reflink probe failed; isolated build slots cannot be seeded or refreshed \
             (no artifact copies)"
        );
        return false;
    }
    let _ = std::fs::write(marker, b"");
    true
}

/// Choose and lock a slot for this run. None means "run exactly as before".
pub fn acquire(args: &[OsString]) -> Option<Slot> {
    acquire_with_probe_and_fs(args, reflink_supported, known_non_reflink_fs)
}

#[cfg(test)]
fn acquire_with_probe(args: &[OsString], probe: impl FnOnce(&Path) -> bool) -> Option<Slot> {
    acquire_with_probe_and_fs(args, probe, |_| false)
}

fn acquire_with_probe_and_fs(
    args: &[OsString],
    probe: impl FnOnce(&Path) -> bool,
    non_reflink_fs: impl Fn(&Path) -> bool,
) -> Option<Slot> {
    if !eligible(args) {
        return None;
    }
    if cfg!(any(target_os = "linux", target_os = "macos"))
        && std::env::current_dir().is_ok_and(|cwd| {
            idle_default_workspace(
                &cwd,
                args,
                cfg!(target_os = "linux") && crate::buildd::is_child(),
                |k| std::env::var_os(k),
                |target| cfg!(target_os = "macos") || non_reflink_fs(target),
            )
        })
    {
        return None;
    }
    let target = shared_target_dir(args)?;
    let profile = profile_dir(args);
    let shared_profile = target.join(&profile);
    // Nothing to seed from: building deps into a slot from zero would cost
    // as much as the shared build and then double the disk use.
    if !has_units(&shared_profile) {
        return None;
    }
    let root = target.join("justrust-slots");
    let automatic_mac =
        cfg!(target_os = "macos") && automatic_mac_request(args, |k| std::env::var_os(k));
    if automatic_mac
        && idle_before_first_slot(&root, &shared_profile)
        && std::env::current_dir().is_ok_and(|cwd| !crate::toolchain::project_pinned(&cwd))
    {
        return None;
    }
    std::fs::create_dir_all(&root).ok()?;
    let can_seed = if non_reflink_fs(&root) {
        false
    } else {
        reflink_available(&root, probe, &mut std::io::stderr().lock())
    };
    let shared_idle = !can_seed && snapshot_guard(&shared_profile).is_some();

    let cap = capacity();
    let me = session_key();
    let toolchain = TOOLCHAIN.lock().unwrap().clone();
    let key = request_key(args);
    let warm_reuse = std::env::var("JUSTRUST_SLOT_WARM_REUSE").as_deref() != Ok("0");
    let metas: Vec<Option<SlotMeta>> = (0..cap)
        .map(|i| read_meta(&root.join(format!("{i}.json"))))
        .collect();
    // Do not trade a warm uncontended ext4 call for an unnecessary cold build.
    // The availability probe is advisory only; Cargo still enforces locking.
    if !can_seed
        && shared_idle
        && !has_compatible_profile(&root, &profile, &metas, &me, &key, warm_reuse)
    {
        return None;
    }
    let (joined, join_wait) = join_identical(&root, cap, &key);
    let mut locks: Vec<Option<File>> = (0..cap).map(|_| None).collect();
    let (picked, busy) = match joined {
        Some((n, lock)) => {
            locks[n] = Some(lock);
            (Some(Pick::Joined(n)), 0)
        }
        None => pick_compatible(
            &metas,
            &me,
            |i| {
                warm_reuse
                    && std::fs::read_to_string(root.join(format!("{i}.req")))
                        .is_ok_and(|k| same_compile_request(&k, &key))
            },
            |i| {
                metas[i]
                    .as_ref()
                    .is_none_or(|m| m.toolchain.is_empty() || m.toolchain == toolchain)
            },
            |i| {
                locks[i] = try_lock(&root.join(format!("{i}.lock")));
                locks[i].is_some()
            },
        ),
    };

    let Some(picked) = picked else {
        return Some(Slot {
            info: SlotInfo {
                slot: None,
                target_dir: target.to_string_lossy().into_owned(),
                how: "fallback".to_owned(),
                seed_secs: 0.0,
                busy,
                capacity: cap,
                ..Default::default()
            },
            args: args.to_vec(),
            _lock: None,
        });
    };
    if !can_seed
        && matches!(picked, Pick::New(_) | Pick::Reused(_))
        && snapshot_guard(&shared_profile).is_some()
    {
        // The compatible slot may have been leased between the advisory check
        // and selection. Don't start cold when shared Cargo is available.
        return None;
    }
    let (n, how) = match picked {
        Pick::Sticky(n) => (n, "sticky"),
        Pick::New(n) => (n, "new"),
        Pick::Warm(n) => (n, "warm"),
        Pick::Reused(n) => (n, "reused"),
        Pick::Joined(n) => (n, "joined"),
    };
    let lock = locks[n].take();
    drop(locks);
    // Still the finished owner's: this run writes its own below.
    let joined_run = (how == "joined")
        .then(|| read_owner(&root, n).0)
        .filter(|r| !r.is_empty());
    let slot_dir = root.join(n.to_string());
    let meta_path = root.join(format!("{n}.json"));
    let mut meta = metas[n]
        .as_ref()
        .map_or_else(SlotMeta::default, |m| SlotMeta {
            owner: m.owner.clone(),
            last_used: m.last_used,
            seeded: m.seeded,
            seed_secs: m.seed_secs,
            seeded_from: m.seeded_from.clone(),
            shared_stamp: m.shared_stamp,
            toolchain: m.toolchain.clone(),
        });

    let mut seed_secs = 0.0;
    let mut refresh_secs = 0.0;
    let mut refreshed_units = 0;
    let slot_profile = slot_dir.join(&profile);
    // Do not hold shared-directory locks across identical-request joining.
    let shared_guard = can_seed.then(|| snapshot_guard(&shared_profile)).flatten();
    // Never copy a profile while Cargo can mutate its artifacts. Native
    // fine-grained Cargo writers hold a shared build lock, so snapshot_guard
    // excludes them as well as older directory-locking Cargo versions.
    let stamp = shared_guard.as_ref().map(|_| shared_stamp(&shared_profile));
    if let Some(stamp) = stamp {
        if !meta.seeded || !has_units(&slot_profile) {
            eprintln!(
                "justrust: seeding build slot {n} from {} (reflink copy, once per slot)",
                shared_profile.display()
            );
            let t = Instant::now();
            let redirect = cfg!(target_os = "macos")
                && matches!(picked, Pick::New(_))
                && redirects_incremental(&shared_profile, &slot_profile, args, |k| {
                    std::env::var_os(k)
                })
                && std::env::current_dir().is_ok_and(|cwd| {
                    dir_meta_watched_files(&cwd, None)
                        .iter()
                        .all(|(path, stamp)| path.ends_with("Cargo.toml") || stamp.is_none())
                });
            let ok = seed(&shared_profile, &slot_profile, !redirect);
            seed_secs = t.elapsed().as_secs_f64();
            if !ok {
                eprintln!("justrust: seeding slot {n} failed, using the shared target dir");
                return None;
            }
            meta.seeded = true;
            meta.seed_secs = seed_secs;
            meta.seeded_from = shared_profile.to_string_lossy().into_owned();
            meta.shared_stamp = stamp;
        } else if stamp > meta.shared_stamp
            && std::env::var("JUSTRUST_SLOT_REFRESH").as_deref() != Ok("0")
        {
            let t = Instant::now();
            match refresh(&shared_profile, &slot_profile) {
                Some(r) => {
                    refresh_secs = t.elapsed().as_secs_f64();
                    refreshed_units = r.missing + r.newer;
                    meta.shared_stamp = stamp;
                    if refreshed_units > 0 {
                        eprintln!(
                            "justrust: slot {n}: copied {} new and {} rebuilt units ({} files) \
                         from the shared target dir in {refresh_secs:.1}s",
                            r.missing, r.newer, r.files
                        );
                    }
                }
                None => {
                    eprintln!("justrust: slot {n}: refresh from the shared dir failed, skipped")
                }
            }
        }
    } else {
        // The slot lease protects the private profile. Without a guarded source
        // there is nothing to copy, but existing warm artifacts are still usable.
        std::fs::create_dir_all(&slot_profile).ok()?;
        meta.seeded = true;
    }
    drop(shared_guard);
    // A joined slot stays its owner's sticky slot.
    if how != "joined" {
        meta.owner = me;
    }
    meta.last_used = paths::now();
    if !toolchain.is_empty() {
        meta.toolchain = toolchain;
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
        let _ = std::fs::write(&meta_path, bytes);
    }
    // What this slot is building now, so an identical request can join it.
    let _ = std::fs::write(root.join(format!("{n}.req")), &key);
    let _ = std::fs::write(
        root.join(format!("{n}.run")),
        format!("{}\n{}\n", OWNER_RUN.lock().unwrap(), source_stamp()),
    );

    let mut new_args = args.to_vec();
    let at = subcommand_index(args).map_or(new_args.len(), |i| i + 1);
    new_args.insert(at, OsString::from("--target-dir"));
    new_args.insert(at + 1, slot_dir.clone().into_os_string());
    Some(Slot {
        info: SlotInfo {
            slot: Some(n),
            target_dir: slot_dir.to_string_lossy().into_owned(),
            how: how.to_owned(),
            seed_secs,
            busy,
            capacity: cap,
            refresh_secs,
            refreshed_units,
            join_wait_secs: join_wait,
            joined_run,
        },
        args: new_args,
        _lock: lock,
    })
}

/// Default GC limits. Slots idle longer than this are removed.
const GC_MAX_AGE_DAYS: f64 = 7.0;
/// Default budget for the bytes slots do not share with the shared dir
/// (btrfs exclusive). On the Desktop four slots used 0.3 to 8 GB each.
const GC_MAX_GB: f64 = 40.0;
/// Opportunistic GC runs at most this often per workspace.
const GC_INTERVAL: Duration = Duration::from_secs(3600);

/// Disk use of one slot: exclusive bytes (not shared with any other file)
/// and total, from `btrfs filesystem du`, else apparent size from `du` for
/// both (no sharing information off btrfs).
fn slot_size(dir: &Path) -> Option<(u64, u64)> {
    let out = Command::new("btrfs")
        .args(["filesystem", "du", "-s", "--raw"])
        .arg(dir)
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = out
        && out.status.success()
        && let Some(line) = String::from_utf8_lossy(&out.stdout).lines().last()
    {
        let f: Vec<u64> = line
            .split_whitespace()
            .take(2)
            .filter_map(|x| x.parse().ok())
            .collect();
        if let [total, excl] = f[..] {
            return Some((excl, total));
        }
    }
    // Apparent bytes (GNU `-b`); BSD du has no such flag: allocated KiB.
    let (flag, unit) = if cfg!(target_os = "macos") {
        ("-sk", 1024)
    } else {
        ("-sb", 1)
    };
    let out = Command::new("du")
        .arg(flag)
        .arg(dir)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let b: u64 = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        * unit;
    Some((b, b))
}

/// One slot as seen by GC.
#[derive(Debug, Clone, PartialEq)]
struct GcSlot {
    n: usize,
    idle_secs: f64,
    exclusive: u64,
    in_use: bool,
}

/// Which slots to remove: free slots idle past `max_age`, then free slots
/// least recently used first until exclusive bytes fit `budget`. A slot in
/// use is never chosen (it still counts toward the budget).
fn gc_plan(slots: &[GcSlot], max_age_secs: f64, budget: u64) -> Vec<usize> {
    let mut remove: Vec<usize> = slots
        .iter()
        .filter(|s| !s.in_use && s.idle_secs > max_age_secs)
        .map(|s| s.n)
        .collect();
    let mut used: u64 = slots
        .iter()
        .filter(|s| !remove.contains(&s.n))
        .map(|s| s.exclusive)
        .sum();
    // A slot used in the last hour is some agent's warm cache: over budget
    // or not, leave it.
    let mut lru: Vec<&GcSlot> = slots
        .iter()
        .filter(|s| !s.in_use && !remove.contains(&s.n) && s.idle_secs >= GC_INTERVAL.as_secs_f64())
        .collect();
    lru.sort_by(|a, b| b.idle_secs.total_cmp(&a.idle_secs));
    for s in lru {
        if used <= budget {
            break;
        }
        used -= s.exclusive;
        remove.push(s.n);
    }
    remove.sort_unstable();
    remove
}

fn env_f64(k: &str, default: f64) -> f64 {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Slot numbers present under `root` (dir or meta file).
fn slot_numbers(root: &Path) -> Vec<usize> {
    let mut v: Vec<usize> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".json").unwrap_or(&name).parse().ok()
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Remove a free slot. The slot's flock is held while its dir is renamed
/// away and its meta deleted, so no agent can pick it half-removed; the
/// slow delete of the renamed tree happens after.
fn remove_slot(root: &Path, n: usize) -> bool {
    let Some(lock) = try_lock(&root.join(format!("{n}.lock"))) else {
        return false;
    };
    let trash = root.join(format!(".trash-{n}-{}", std::process::id()));
    let dir = root.join(n.to_string());
    let moved = !dir.exists() || std::fs::rename(&dir, &trash).is_ok();
    if moved {
        std::fs::remove_file(root.join(format!("{n}.json"))).ok();
        std::fs::remove_file(root.join(format!("{n}.req"))).ok();
        std::fs::remove_file(root.join(format!("{n}.run"))).ok();
    }
    drop(lock);
    if trash.exists() {
        std::fs::remove_dir_all(&trash).ok();
    }
    moved
}

/// Garbage-collect the slots under `root`. Returns the removed slot numbers
/// and the exclusive bytes they held.
pub fn gc(root: &Path) -> (Vec<usize>, u64) {
    // Leftovers of an interrupted removal.
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(".trash-") {
            std::fs::remove_dir_all(e.path()).ok();
        }
    }
    let now = paths::now();
    let ns = slot_numbers(root);
    let sizes = slot_sizes(root, &ns);
    let slots: Vec<GcSlot> = ns
        .iter()
        .zip(sizes)
        .map(|(&n, size)| {
            let in_use = try_lock(&root.join(format!("{n}.lock"))).is_none();
            let meta = read_meta(&root.join(format!("{n}.json"))).unwrap_or_default();
            let exclusive = size.map_or(0, |s| s.0);
            GcSlot {
                n,
                idle_secs: (now - meta.last_used).max(0.0),
                exclusive,
                in_use,
            }
        })
        .collect();
    let max_age = env_f64("JUSTRUST_SLOTS_MAX_AGE_DAYS", GC_MAX_AGE_DAYS) * 86400.0;
    let budget = (env_f64("JUSTRUST_SLOTS_MAX_GB", GC_MAX_GB) * 1e9) as u64;
    let mut freed = 0;
    let mut removed = Vec::new();
    for n in gc_plan(&slots, max_age, budget) {
        if remove_slot(root, n) {
            freed += slots.iter().find(|s| s.n == n).map_or(0, |s| s.exclusive);
            removed.push(n);
        }
    }
    (removed, freed)
}

/// After a run: start a detached GC of this workspace's slots if none ran
/// in the last hour. Never blocks or fails the build.
pub fn maybe_gc_background(info: &SlotInfo) {
    if std::env::var("JUSTRUST_SLOTS_GC").as_deref() == Ok("0") {
        return;
    }
    let target = Path::new(&info.target_dir);
    let root = match info.slot {
        Some(_) => match target.parent() {
            Some(p) => p.to_path_buf(),
            None => return,
        },
        None => target.join("justrust-slots"),
    };
    if !gc_due(&root, SystemTime::now()) {
        return;
    }
    // Claim the hour before spawning so concurrent runs start only one GC.
    if std::fs::write(root.join(".gc-stamp"), b"").is_err() {
        return;
    }
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    let _ = Command::new(me)
        .arg("slots")
        .arg("--gc-root")
        .arg(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .detached()
        .spawn();
}

fn gc_due(root: &Path, now: SystemTime) -> bool {
    if !root.is_dir() {
        return false;
    }
    match std::fs::metadata(root.join(".gc-stamp")).and_then(|m| m.modified()) {
        Ok(t) => now.duration_since(t).is_ok_and(|d| d >= GC_INTERVAL),
        Err(_) => true,
    }
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

/// `slot_size` of several slots at once (each is a few seconds of btrfs
/// metadata walking on a 170 GB slot; btrfs serializes them, so this mainly
/// helps the `du` fallback). Results are cached in `.sizes.json` for listing.
fn slot_sizes(root: &Path, ns: &[usize]) -> Vec<Option<(u64, u64)>> {
    let sizes: Vec<Option<(u64, u64)>> = std::thread::scope(|s| {
        let hs: Vec<_> = ns
            .iter()
            .map(|n| s.spawn(move || slot_size(&root.join(n.to_string()))))
            .collect();
        hs.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    let cache: SizeMap = ns
        .iter()
        .zip(&sizes)
        .filter_map(|(n, s)| Some((n.to_string(), (*s)?)))
        .collect();
    if let Ok(b) = serde_json::to_vec(&(paths::now(), cache)) {
        let _ = std::fs::write(root.join(".sizes.json"), b);
    }
    sizes
}

/// Per-slot `(exclusive, total)` bytes, keyed by slot number.
type SizeMap = std::collections::BTreeMap<String, (u64, u64)>;

/// Sizes from the last GC or listing, and when they were measured.
fn cached_sizes(root: &Path) -> Option<(f64, SizeMap)> {
    serde_json::from_slice(&std::fs::read(root.join(".sizes.json")).ok()?).ok()
}

/// `justrust slots`: list the slots of the current workspace, or remove them.
pub fn command(
    clean: bool,
    run_gc: bool,
    du: bool,
    gc_root: Option<PathBuf>,
) -> anyhow::Result<()> {
    if let Some(root) = gc_root {
        gc(&root);
        return Ok(());
    }
    let target = shared_target_dir(&[])
        .ok_or_else(|| anyhow::anyhow!("not in a cargo workspace (cargo metadata failed)"))?;
    let root = target.join("justrust-slots");
    if !root.is_dir() {
        println!("no build slots under {}", target.display());
        return Ok(());
    }
    if run_gc {
        let (removed, freed) = gc(&root);
        println!(
            "gc: removed {} slot(s) {:?}, freed about {} exclusive",
            removed.len(),
            removed,
            gb(freed)
        );
    }
    let mut n = 0;
    let mut total_excl = 0;
    let ns = slot_numbers(&root);
    // Measuring is seconds per slot on btrfs: use the sizes the last GC
    // recorded unless asked or there are none.
    let cached = cached_sizes(&root).filter(|_| !du && !run_gc);
    let sizes_age = cached.as_ref().map(|c| (paths::now() - c.0).max(0.0));
    let sizes = if clean {
        vec![None; ns.len()]
    } else if let Some((_, c)) = &cached {
        ns.iter().map(|n| c.get(&n.to_string()).copied()).collect()
    } else {
        slot_sizes(&root, &ns)
    };
    for (&i, size) in ns.iter().zip(sizes) {
        let dir = root.join(i.to_string());
        let meta_path = root.join(format!("{i}.json"));
        n += 1;
        let lock = try_lock(&root.join(format!("{i}.lock")));
        let in_use = lock.is_none();
        let meta = read_meta(&meta_path).unwrap_or_default();
        if clean {
            drop(lock);
            if remove_slot(&root, i) {
                println!("slot {i}: removed");
            } else {
                println!("slot {i}: in use, kept");
            }
            continue;
        }
        let age = (paths::now() - meta.last_used).max(0.0);
        total_excl += size.map_or(0, |s| s.0);
        println!(
            "slot {i}: {}  owner {}  last used {} ago  {}  seeded in {:.1}s  {}",
            if in_use { "IN USE" } else { "free  " },
            meta.owner,
            human_age(age),
            size.map_or("size ?".to_owned(), |(e, t)| format!(
                "{} exclusive of {}",
                gb(e),
                gb(t)
            )),
            meta.seed_secs,
            dir.display()
        );
    }
    if n == 0 {
        println!("no build slots under {}", target.display());
    } else if !clean {
        println!(
            "{} exclusive in total{}; the rest shares disk extents with {} (reflink copies).\n\
             GC (hourly, after runs): free slots idle over {} days, then least recently used \
             until exclusive use is under {} GB (JUSTRUST_SLOTS_MAX_AGE_DAYS, \
             JUSTRUST_SLOTS_MAX_GB). `--gc` runs it now, `--du` re-measures sizes, \
             `--clean` removes all free slots.",
            gb(total_excl),
            sizes_age.map_or(String::new(), |a| format!(
                " (sizes measured {} ago)",
                human_age(a)
            )),
            target.display(),
            env_f64("JUSTRUST_SLOTS_MAX_AGE_DAYS", GC_MAX_AGE_DAYS),
            env_f64("JUSTRUST_SLOTS_MAX_GB", GC_MAX_GB),
        );
    }
    Ok(())
}

fn human_age(secs: f64) -> String {
    if secs < 120.0 {
        format!("{secs:.0}s")
    } else if secs < 7200.0 {
        format!("{:.0}m", secs / 60.0)
    } else if secs < 172800.0 {
        format!("{:.0}h", secs / 3600.0)
    } else {
        format!("{:.0}d", secs / 86400.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_metadata_preserves_config_and_explicit_directory() {
        let (forwarded, target) = target_metadata_options(&os(&[
            "test",
            "--no-run",
            "--manifest-path",
            "project/Cargo.toml",
            "--config",
            "build.target-dir='configured'",
            "--config=profile.test.debug=0",
            "--target-dir",
            "chosen",
            "--",
            "--target-dir=ignored",
        ]))
        .unwrap();
        assert_eq!(
            forwarded,
            os(&[
                "--manifest-path",
                "project/Cargo.toml",
                "--config",
                "build.target-dir='configured'",
                "--config=profile.test.debug=0",
            ])
        );
        assert_eq!(target, Some(PathBuf::from("chosen")));
        let (_, target) =
            target_metadata_options(&os(&["test", "--target-dir=/absolute"])).unwrap();
        assert_eq!(target, Some(PathBuf::from("/absolute")));
        for malformed in [
            os(&["test", "--target-dir"]),
            os(&["test", "--target-dir="]),
            os(&["test", "--config"]),
        ] {
            assert!(target_metadata_options(&malformed).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn target_metadata_works_with_managed_cargo_without_system_path() {
        const CHILD: &str = "JUSTRUST_METADATA_MANAGED_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            assert_eq!(
                target_dir_in_result(&root, &os(&["build"])).unwrap(),
                root.join("target")
            );
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("justrust-managed-metadata-{}", std::process::id()));
        let tc = root.join("toolchains/1.99.0");
        std::fs::create_dir_all(tc.join("bin")).unwrap();
        let info = crate::toolchain::Installed {
            id: "1.99.0".into(),
            ..Default::default()
        };
        std::fs::write(
            tc.join("justrust-toolchain.json"),
            serde_json::to_vec(&info).unwrap(),
        )
        .unwrap();
        let expected = root.join("target");
        let cargo = format!(
            "#!/bin/sh\n[ \"$RUSTC\" = '{}' ] || exit 9\nprintf '%s' '{}'\n",
            tc.join("bin/rustc").display(),
            serde_json::json!({"target_directory": expected}),
        );
        for (name, body) in [("cargo", cargo.as_str()), ("rustc", "#!/bin/sh\nexit 0\n")] {
            let path = tc.join("bin").join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "slots::tests::target_metadata_works_with_managed_cargo_without_system_path",
                "--nocapture",
            ])
            .env(CHILD, &root)
            .env("JUSTRUST_HOME", &root)
            .env("JUSTRUST_TOOLCHAIN", "1.99.0")
            .env("PATH", "")
            .env_remove("JUSTRUST_REAL_CARGO")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn target_metadata_resolves_build_output_root() {
        let root =
            std::env::temp_dir().join(format!("justrust-target-metadata-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='target-metadata-probe'\nversion='0.0.0'\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        // Windows canonicalize yields a \\?\ verbatim path Cargo never reports.
        #[cfg(unix)]
        let root = root.canonicalize().unwrap();
        let configured = os(&["test", "--config", "build.target-dir='configured'"]);
        assert_eq!(
            target_dir_in_result(&root, &configured).unwrap(),
            root.join("configured")
        );
        let mut explicit = configured.clone();
        explicit.extend(os(&["--target-dir", "explicit"]));
        assert_eq!(
            target_dir_in_result(&root, &explicit).unwrap(),
            root.join("explicit")
        );
        let absolute = root.join("absolute");
        explicit.extend([
            OsString::from("--target-dir"),
            absolute.clone().into_os_string(),
        ]);
        assert_eq!(target_dir_in_result(&root, &explicit).unwrap(), absolute);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reflink_probe_failure_explains_fallback_without_caching_failure() {
        let root = std::env::temp_dir().join(format!(
            "justrust-slot-reflink-failure-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut diagnostic = Vec::new();
        assert!(!reflink_available(&root, |_| false, &mut diagnostic));
        let message = String::from_utf8(diagnostic).unwrap();
        assert_eq!(message.lines().count(), 1);
        assert!(message.len() < 200);
        assert!(message.contains("reflink probe failed"));
        assert!(message.contains("isolated build slots"));
        assert!(message.contains("no artifact copies"));
        assert!(!root.join(".reflink-ok").exists());

        let mut diagnostic = Vec::new();
        assert!(reflink_available(&root, |_| true, &mut diagnostic));
        assert!(diagnostic.is_empty());
        assert!(root.join(".reflink-ok").exists());
        assert!(reflink_available(
            &root,
            |_| panic!("cached success must not probe again"),
            &mut diagnostic
        ));
        assert!(diagnostic.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reflink_probe_failure_still_falls_back_if_diagnostic_write_fails() {
        let root = std::env::temp_dir().join(format!(
            "justrust-slot-reflink-write-failure-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        // A zero-capacity slice reports WriteZero instead of accepting output.
        let mut diagnostic: &mut [u8] = &mut [];
        assert!(!reflink_available(&root, |_| false, &mut diagnostic));
        assert!(!root.join(".reflink-ok").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    fn meta(owner: &str, last_used: f64) -> Option<SlotMeta> {
        Some(SlotMeta {
            owner: owner.to_owned(),
            last_used,
            seeded: true,
            ..Default::default()
        })
    }

    #[test]
    fn eligibility_respects_user_target_dir_and_subcommand() {
        // Env vars are process-global; only test argument rules here.
        let eligible = |a: &[OsString]| eligible_args(a, false);
        assert!(eligible_args(&os(&["build"]), true));
        assert!(eligible(&os(&["test", "-p", "x", "--", "filter"])));
        assert!(eligible(&os(&["check"])));
        assert!(eligible(&os(&["clippy", "--all-targets"])));
        assert!(!eligible(&os(&["check", "--target-dir", "/tmp/x"])));
        assert!(!eligible(&os(&["check", "--target-dir=/tmp/x"])));
        assert!(!eligible(&os(&[
            "--config",
            "build.target-dir=\"t\"",
            "check"
        ])));
        assert!(!eligible(&os(&["build"])));
        assert!(!eligible(&os(&["metadata"])));
        // Arguments after `--` belong to the test binary.
        assert!(eligible(&os(&["test", "--", "--target-dir"])));
        assert!(!eligible(&os(&[
            "check",
            "--config",
            "build.build-dir='other'"
        ])));
        assert!(!eligible(&os(&["check", "--build-dir", "other"])));
        assert!(!eligible(&os(&["check", "--build-dir=other"])));
        assert!(eligible(&os(&["test", "--", "--build-dir"])));
    }

    #[test]
    fn snapshots_exclude_legacy_and_fine_grained_cargo_writers() {
        let root =
            std::env::temp_dir().join(format!("justrust-slot-snapshot-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for name in [".cargo-build-lock", ".cargo-lock"] {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(root.join(name))
                .unwrap();
            file.try_lock_shared().unwrap();
            assert!(snapshot_guard(&root).is_none(), "shared writer lock {name}");
            // Other parallel tests spawn children. Explicit unlock also releases
            // any copy briefly inherited between fork and exec.
            file.unlock().unwrap();
            drop(file);
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(guard) = snapshot_guard(&root) {
                    guard.0.unlock().unwrap();
                    guard.1.unlock().unwrap();
                    break;
                }
                assert!(Instant::now() < deadline, "released writer lock {name}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let snapshot = snapshot_guard(&root).unwrap();
        for name in [".cargo-build-lock", ".cargo-lock"] {
            assert!(try_lock(&root.join(name)).is_none());
        }
        snapshot.0.unlock().unwrap();
        snapshot.1.unlock().unwrap();
        drop(snapshot);
        assert!(snapshot_guard(&root).is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn configured_separate_build_directory_disables_slot_snapshotting() {
        for (metadata, expected) in [
            (
                serde_json::json!({"target_directory": "/work/target"}),
                Some("/work/target"),
            ),
            (
                serde_json::json!({"target_directory": "/work/target", "build_directory": "/work/target"}),
                Some("/work/target"),
            ),
            (
                serde_json::json!({"target_directory": "/work/target", "build_directory": "/shared/build"}),
                None,
            ),
            (
                serde_json::json!({"build_directory": "/shared/build"}),
                None,
            ),
        ] {
            assert_eq!(
                shared_target_from_metadata(&serde_json::from_value(metadata).unwrap()),
                expected.map(PathBuf::from)
            );
        }
    }

    #[test]
    fn native_unit_locking_bypasses_slot_copying() {
        for args in [
            os(&["check", "-Zfine-grain-locking"]),
            os(&["-Z", "fine-grain-locking", "test"]),
            os(&["clippy", "-Z", "fine-grain-locking"]),
        ] {
            assert!(!eligible_args(&args, false), "{args:?}");
        }
        assert!(eligible_args(
            &os(&["check", "-Zbuild-dir-new-layout"]),
            false
        ));
        assert!(eligible_args(
            &os(&["test", "--", "-Zfine-grain-locking"]),
            false
        ));
    }

    #[test]
    fn mac_shared_fast_path_only_applies_to_implicit_local_requests() {
        let check = os(&["check"]);
        assert!(automatic_mac_request(&check, |_| None));
        assert!(automatic_mac_request(
            &os(&["test", "--", "--config", "+arg"]),
            |k| { (k == "JUSTRUST_TOOLCHAIN").then(|| "system".into()) }
        ));
        for key in [
            crate::route::ON_AGENT,
            "JUSTRUST_SLOTS",
            "JUSTRUST_SLOTS_ALL",
            "JUSTRUST_SLOT_SESSION",
            "JCODE_SESSION_ID",
            "JUSTRUST_TOOLCHAIN",
            "RUSTUP_TOOLCHAIN",
            "RUSTC",
            "CARGO_BUILD_RUSTC",
        ] {
            assert!(
                !automatic_mac_request(&check, |k| (k == key).then(|| "1".into())),
                "{key}"
            );
        }
        for args in [
            os(&["+nightly", "check"]),
            os(&["check", "--config", "build.rustc='other'"]),
            os(&["test", "--config=other.toml"]),
        ] {
            assert!(!automatic_mac_request(&args, |_| None));
        }
    }

    #[test]
    fn mac_shared_fast_path_requires_idle_cargo_and_no_private_pool() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("justrust-slots");
        let shared = tmp.path().join("debug");
        std::fs::create_dir(&shared).unwrap();
        assert!(idle_before_first_slot(&root, &shared));
        assert!(!root.exists());
        std::fs::create_dir(&root).unwrap();
        assert!(idle_before_first_slot(&root, &shared));
        for name in ["0.json", "0.req", "0.lock"] {
            std::fs::write(root.join(name), b"").unwrap();
            assert!(!idle_before_first_slot(&root, &shared), "{name}");
            std::fs::remove_file(root.join(name)).unwrap();
        }
        for name in [".cargo-build-lock", ".cargo-lock"] {
            let writer = try_lock(&shared.join(name)).unwrap();
            assert!(!idle_before_first_slot(&root, &shared), "{name}");
            writer.unlock().unwrap();
        }
    }

    #[test]
    fn implicit_workspace_skips_only_an_idle_unclaimed_default_target() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        let shared = cwd.join("target/debug");
        let root = cwd.join("target/justrust-slots");
        std::fs::write(cwd.join("Cargo.toml"), "[workspace]\n").unwrap();
        let check = os(&["check", "--locked", "--offline"]);
        let get = |k: &str| (k == "HOME").then(|| cwd.clone().into_os_string());
        let idle = || idle_default_workspace(&cwd, &check, false, get, |_| true);
        assert!(idle());
        assert!(!cwd.join("target").exists());
        std::fs::create_dir_all(shared.join(".fingerprint")).unwrap();
        assert!(!idle());
        for name in [".cargo-lock", ".cargo-build-lock"] {
            assert!(!shared.join(name).exists());
            std::fs::write(shared.join(name), b"").unwrap();
        }
        assert!(idle());
        assert!(!root.exists());
        assert!(!idle_default_workspace(&cwd, &check, false, get, |_| false));
        for name in [".cargo-lock", ".cargo-build-lock"] {
            let writer = try_lock(&shared.join(name)).unwrap();
            assert!(!idle(), "{name}");
            writer.unlock().unwrap();
        }
        assert!(idle());
        std::fs::create_dir(&root).unwrap();
        for name in ["0.json", "0.req", "0.lock"] {
            std::fs::write(root.join(name), b"").unwrap();
            assert!(!idle(), "{name}");
            std::fs::remove_file(root.join(name)).unwrap();
        }
        // A warmed session's sticky tree is never bypassed, even if shared is idle.
        std::fs::create_dir_all(root.join("0/debug/.fingerprint")).unwrap();
        std::fs::write(
            root.join("0.json"),
            serde_json::to_vec(&meta("sid-1", 1.0)).unwrap(),
        )
        .unwrap();
        assert!(!idle());
    }

    #[test]
    fn default_workspace_defers_to_cargo_on_overrides_and_non_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let cwd = home.join("project");
        std::fs::create_dir(&cwd).unwrap();
        let manifest = cwd.join("Cargo.toml");
        let probe = |argv: &[&str], child, key: &str, value: &str| {
            idle_default_workspace(
                &cwd,
                &os(argv),
                child,
                |k| {
                    if k == key {
                        Some(value.into())
                    } else {
                        (k == "HOME").then(|| home.clone().into_os_string())
                    }
                },
                |_| true,
            )
        };
        let check = ["check"];
        let plain = || probe(&check, false, "", "");
        std::fs::write(&manifest, "[package]\nname='member'\n# [workspace]\n").unwrap();
        std::fs::write(home.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert!(!plain());
        std::fs::remove_file(home.join("Cargo.toml")).unwrap();
        std::fs::write(&manifest, "[package]\nworkspace='../elsewhere'\n").unwrap();
        assert!(!plain());
        std::fs::write(&manifest, "[workspace]\n").unwrap();
        assert!(plain());
        assert!(probe(
            &["test", "--lib", "filter"],
            true,
            "JUSTRUST_SLOT_SESSION",
            "sid-1"
        ));
        assert!(!probe(&check, false, "JUSTRUST_SLOT_SESSION", "sid-1"));
        for key in [
            "JUSTRUST_SLOT_SESSION",
            "JUSTRUST_SLOTS",
            "JCODE_SESSION_ID",
            crate::route::ON_AGENT,
            "JUSTRUST_REAL_CARGO",
            "CARGO_BUILD_TARGET",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "RUSTC_WRAPPER",
        ] {
            assert!(!probe(&check, true, key, "explicit"), "{key}");
        }
        for flag in [
            "--config=test.toml",
            "--manifest-path=elsewhere",
            "-Cdir",
            "--target=other",
            "--profile=other",
        ] {
            assert!(!probe(&["check", flag], false, "", ""), "{flag}");
        }
        for f in [
            cwd.join("justrust.toml"),
            cwd.join(".cargo/config.toml"),
            home.join(".cargo/config"),
        ] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, "").unwrap();
            assert!(!plain(), "{}", f.display());
            std::fs::remove_file(f).unwrap();
        }
        assert!(plain());
    }

    #[test]
    fn profile_dir_from_args() {
        assert_eq!(profile_dir(&os(&["test"])), PathBuf::from("debug"));
        assert_eq!(
            profile_dir(&os(&["build", "--release"])),
            PathBuf::from("release")
        );
        assert_eq!(
            profile_dir(&os(&["check", "--profile", "test"])),
            PathBuf::from("debug")
        );
        assert_eq!(
            profile_dir(&os(&["check", "--profile=fast"])),
            PathBuf::from("fast")
        );
        assert_eq!(
            profile_dir(&os(&["check", "--target", "wasm32-unknown-unknown"])),
            PathBuf::from("wasm32-unknown-unknown/debug")
        );
        assert_eq!(
            profile_dir(&os(&["test", "--", "--release"])),
            PathBuf::from("debug")
        );
    }

    #[test]
    fn pick_prefers_own_slot_then_new_then_lru() {
        let metas = vec![meta("a", 10.0), meta("b", 5.0), None, None];
        assert_eq!(pick(&metas, "b", |_| true), (Some(Pick::Sticky(1)), 0));
        assert_eq!(pick(&metas, "c", |_| true), (Some(Pick::New(2)), 0));
        // Own slot busy: take a new one.
        assert_eq!(pick(&metas, "b", |i| i != 1), (Some(Pick::New(2)), 1));
        // Pool full of other sessions' slots: least recently used free one.
        let full = vec![meta("a", 10.0), meta("b", 5.0), meta("c", 7.0)];
        assert_eq!(pick(&full, "z", |_| true), (Some(Pick::Reused(1)), 0));
        assert_eq!(pick(&full, "z", |i| i == 0), (Some(Pick::Reused(0)), 2));
        // Everything busy: fall back.
        assert_eq!(pick(&full, "a", |_| false), (None, 3));
    }

    #[test]
    fn prediction_warms_foreground_slot_without_changing_join_identity() {
        let run = request_key(&os(&["test", "-p", "voice", "--lib", "hotkey"]));
        let prediction = request_key(&os(&[
            "test",
            "-p",
            "voice",
            "--lib",
            "hotkey",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ]));
        assert_ne!(run, prediction);
        assert!(same_compile_request(&run, &prediction));
        let other = request_key(&os(&["test", "-p", "voice", "--features", "test-support"]));
        assert!(!same_compile_request(&run, &other));
    }

    #[test]
    fn warm_matching_slot_avoids_new_target_copy() {
        let metas = vec![meta("old", 10.0), None, None, None];
        assert_eq!(
            pick_compatible(&metas, "new-session", |i| i == 0, |_| true, |_| true),
            (Some(Pick::Warm(0)), 0)
        );
        // No matching warm state: retain the existing bounded allocation rule.
        assert_eq!(
            pick_compatible(&metas, "new-session", |_| false, |_| true, |_| true),
            (Some(Pick::New(1)), 0)
        );
    }

    #[test]
    fn warm_reuse_keeps_sticky_and_never_probes_a_busy_slot_twice() {
        let metas = vec![meta("a", 10.0), meta("b", 20.0), None];
        assert_eq!(
            pick_compatible(&metas, "a", |_| true, |_| true, |_| true),
            (Some(Pick::Sticky(0)), 0)
        );
        assert_eq!(
            pick_compatible(&metas, "a", |i| i == 1, |_| true, |_| true),
            (Some(Pick::Warm(1)), 0)
        );
        let mut probes = vec![0; metas.len()];
        assert_eq!(
            pick_compatible(
                &metas,
                "c",
                |_| true,
                |_| true,
                |i| {
                    probes[i] += 1;
                    i == 2
                }
            ),
            (Some(Pick::New(2)), 2)
        );
        assert_eq!(probes, [1, 1, 1]);
        assert_eq!(
            pick_compatible(&metas, "c", |_| true, |_| true, |_| false),
            (None, 3)
        );
    }

    #[test]
    fn sticky_slot_is_not_reused_across_toolchains() {
        let metas = vec![meta("a", 10.0), meta("b", 20.0), None];
        // Own slot from another compiler, no exact match: a fresh slot.
        assert_eq!(
            pick_compatible(&metas, "a", |_| false, |i| i != 0, |_| true),
            (Some(Pick::New(2)), 0)
        );
        // Same compiler: the sticky fallback still applies.
        assert_eq!(
            pick_compatible(&metas, "a", |_| false, |_| true, |_| true),
            (Some(Pick::Sticky(0)), 0)
        );
    }

    #[test]
    fn request_key_includes_toolchain() {
        let args = os(&["check", "-p", "x"]);
        let a = request_key_for(&args, "aaaa");
        let b = request_key_for(&args, "bbbb");
        assert_eq!(a, request_key_for(&args, "aaaa"));
        assert!(!same_compile_request(&a, &b));
    }

    #[test]
    fn warm_reuse_prefers_recent_seeded_state() {
        let mut metas = vec![meta("a", 10.0), meta("b", 20.0), None];
        assert_eq!(
            pick_compatible(&metas, "c", |_| true, |_| true, |_| true),
            (Some(Pick::Warm(1)), 0)
        );
        metas[1].as_mut().unwrap().seeded = false;
        assert_eq!(
            pick_compatible(&metas, "c", |_| true, |_| true, |_| true),
            (Some(Pick::Warm(0)), 0)
        );
    }

    #[test]
    fn target_dir_inserted_after_subcommand() {
        let args = os(&["+nightly", "test", "-p", "x", "--", "f"]);
        assert_eq!(subcommand_index(&args), Some(1));
    }

    #[test]
    fn mac_slot_seed_requires_an_exact_shim_redirect() {
        let dir = tempfile::tempdir().unwrap();
        let profile = "aarch64-apple-darwin/debug";
        let shared = dir.path().join(profile);
        let slot = dir.path().join("justrust-slots/2").join(profile);
        let check = os(&["check"]);
        assert!(redirects_incremental(&shared, &slot, &check, |_| None));
        assert!(!redirects_incremental(dir.path(), &slot, &check, |_| None));
        for args in [
            os(&["clippy"]),
            os(&["test", "--config", "overrides.toml"]),
            os(&["--config=cfg", "build"]),
        ] {
            assert!(!redirects_incremental(&shared, &slot, &args, |_| None));
        }
        for key in [
            "JUSTRUST_SHARED_INCREMENTAL",
            "JUSTRUST_CARGO_RESIDENT_DIR",
            "JUSTRUST_SHARED_INCREMENTAL_DIR",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        ] {
            assert!(!redirects_incremental(&shared, &slot, &check, |name| (key
                == name)
                .then(|| "0".into())));
        }
        std::fs::create_dir_all(shared.join("incremental/large")).unwrap();
        assert!(seed(&shared, &slot, false));
        assert!(slot.join("incremental").is_dir());
        assert!(!slot.join("incremental/large").exists());
        assert!(shared.join("incremental/large").is_dir());
    }

    #[test]
    fn seed_copies_fingerprints_deps_and_recent_incremental() {
        let base = std::env::temp_dir().join(format!("justrust-slot-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = base.join("shared/debug");
        for d in [".fingerprint/a-1", "deps", "build/x", "incremental/a-1/s-1"] {
            std::fs::create_dir_all(shared.join(d)).unwrap();
        }
        std::fs::write(shared.join("deps/liba-1.rlib"), b"rlib").unwrap();
        std::fs::write(shared.join(".fingerprint/a-1/lib-a"), b"fp").unwrap();
        std::fs::write(shared.join("incremental/a-1/s-1/q.bin"), b"q").unwrap();
        if !reflink_supported(&base) {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let slot = base.join("slots/0/debug");
        assert!(seed(&shared, &slot, true));
        assert_eq!(
            std::fs::read(slot.join("deps/liba-1.rlib")).unwrap(),
            b"rlib"
        );
        assert!(slot.join(".fingerprint/a-1/lib-a").is_file());
        assert!(slot.join("incremental/a-1/s-1/q.bin").is_file());
        // mtimes are preserved, which cargo's freshness check depends on.
        let mt = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(
            mt(&shared.join("deps/liba-1.rlib")),
            mt(&slot.join("deps/liba-1.rlib"))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cargo 1.100 moved fingerprints and artifacts under
    /// `build/<package>/<hash>/` and dropped `.fingerprint/` and `deps/`.
    fn per_package_profile(base: &Path) -> PathBuf {
        let shared = base.join("shared/debug");
        for d in [
            "build/a/0123456789abcdef/fingerprint",
            "build/a/0123456789abcdef/out",
            "build/a/fedcba9876543210/fingerprint",
            "build/a/fedcba9876543210/run",
            "incremental/a-1/s-1",
        ] {
            std::fs::create_dir_all(shared.join(d)).unwrap();
        }
        let unit = shared.join("build/a/0123456789abcdef");
        std::fs::write(unit.join("fingerprint/lib-a"), b"fp").unwrap();
        std::fs::write(unit.join("out/liba-0123456789abcdef.rlib"), b"rlib").unwrap();
        std::fs::write(shared.join("build/a/fedcba9876543210/run/stdout"), b"out").unwrap();
        shared
    }

    #[test]
    fn per_package_layout_counts_as_built_units() {
        let base =
            std::env::temp_dir().join(format!("justrust-slot-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = per_package_profile(&base);
        assert!(has_units(&shared));
        assert_eq!(package_units(&shared.join("build/a")).len(), 2);
        // Old layout: `.fingerprint/` decides, its build dirs are not units.
        let old = base.join("old/debug");
        std::fs::create_dir_all(old.join("build/a-0123456789abcdef/out")).unwrap();
        assert!(!has_units(&old));
        assert!(package_units(&old.join("build/a-0123456789abcdef")).is_empty());
        std::fs::create_dir_all(old.join(".fingerprint")).unwrap();
        assert!(has_units(&old));
        assert!(!has_units(&base.join("missing/debug")));

        // Fingerprints are separate jobs so they are copied first, each into
        // its own unit dir. Old-layout build dirs are copied whole.
        let slot = base.join("slots/0/debug");
        let (fingerprints, rest) = build_jobs(&shared, &slot).unwrap();
        let mut fp: Vec<_> = fingerprints
            .iter()
            .map(|(src, dst)| {
                (
                    src.strip_prefix(&shared).unwrap(),
                    dst.strip_prefix(&slot).unwrap(),
                )
            })
            .collect();
        fp.sort();
        assert_eq!(
            fp,
            [
                (
                    Path::new("build/a/0123456789abcdef/fingerprint"),
                    Path::new("build/a/0123456789abcdef")
                ),
                (
                    Path::new("build/a/fedcba9876543210/fingerprint"),
                    Path::new("build/a/fedcba9876543210")
                ),
            ]
        );
        assert!(rest.iter().all(|(src, _)| !src.ends_with("fingerprint")));
        assert_eq!(rest.len(), 2);
        assert!(slot.join("build/a/fedcba9876543210").is_dir());
        let (fingerprints, rest) = build_jobs(&old, &base.join("slots/1/debug")).unwrap();
        assert!(fingerprints.is_empty());
        assert_eq!(
            rest,
            [(
                old.join("build/a-0123456789abcdef"),
                base.join("slots/1/debug/build")
            )]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn seed_copies_per_package_units_with_mtimes() {
        let base =
            std::env::temp_dir().join(format!("justrust-slot-seed-pkg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = per_package_profile(&base);
        if !reflink_supported(&base) {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let slot = base.join("slots/0/debug");
        assert!(seed(&shared, &slot, true));
        assert!(has_units(&slot));
        let rlib = "build/a/0123456789abcdef/out/liba-0123456789abcdef.rlib";
        assert_eq!(std::fs::read(slot.join(rlib)).unwrap(), b"rlib");
        assert!(
            slot.join("build/a/0123456789abcdef/fingerprint/lib-a")
                .is_file()
        );
        assert!(slot.join("build/a/fedcba9876543210/run/stdout").is_file());
        assert!(slot.join("incremental/a-1/s-1").is_dir());
        let mt = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(mt(&shared.join(rlib)), mt(&slot.join(rlib)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gc_plan_reaps_old_then_lru_over_budget() {
        let h = 3600.0;
        let s = |n, idle_h: f64, gb: u64, in_use| GcSlot {
            n,
            idle_secs: idle_h * h,
            exclusive: gb * 1_000_000_000,
            in_use,
        };
        let week = 7.0 * 24.0 * h;
        let budget = 10_000_000_000;
        // Old and free: removed. Old but in use: kept.
        let slots = [
            s(0, 200.0, 1, false),
            s(1, 200.0, 1, true),
            s(2, 1.5, 1, false),
        ];
        assert_eq!(gc_plan(&slots, week, budget), [0]);
        // Over budget: least recently used free slots first, until it fits.
        let slots = [
            s(0, 5.0, 6, false),
            s(1, 30.0, 4, false),
            s(2, 2.0, 5, false),
            s(3, 50.0, 3, true),
        ];
        // 18 GB > 10: drop slot 1 (30h idle) -> 14, then slot 0 (5h) -> 8.
        assert_eq!(gc_plan(&slots, week, budget), [0, 1]);
        // Slots used in the last hour are never reaped for budget.
        let slots = [s(0, 0.2, 50, false), s(1, 0.5, 50, false)];
        assert!(gc_plan(&slots, week, budget).is_empty());
    }

    #[test]
    fn gc_removes_free_slots_and_keeps_locked_ones() {
        let root = std::env::temp_dir().join(format!("justrust-gc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old = paths::now() - 30.0 * 86400.0;
        for n in 0..3 {
            std::fs::create_dir_all(root.join(format!("{n}/debug/deps"))).unwrap();
            std::fs::write(root.join(format!("{n}/debug/deps/x")), b"x").unwrap();
            let meta = SlotMeta {
                owner: format!("s{n}"),
                last_used: if n == 2 { paths::now() } else { old },
                seeded: true,
                ..Default::default()
            };
            std::fs::write(
                root.join(format!("{n}.json")),
                serde_json::to_vec(&meta).unwrap(),
            )
            .unwrap();
        }
        let held = try_lock(&root.join("1.lock")).unwrap();
        let (removed, _) = gc(&root);
        assert_eq!(removed, [0]);
        assert!(!root.join("0").exists() && !root.join("0.json").exists());
        assert!(root.join("1/debug/deps/x").exists());
        assert!(root.join("2/debug/deps/x").exists());
        drop(held);
        assert_eq!(slot_numbers(&root), [1, 2]);
        // Hourly gate.
        assert!(gc_due(&root, SystemTime::now()));
        std::fs::write(root.join(".gc-stamp"), b"").unwrap();
        assert!(!gc_due(&root, SystemTime::now()));
        assert!(gc_due(&root, SystemTime::now() + GC_INTERVAL));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn join_waits_for_identical_running_build_only() {
        let root = std::env::temp_dir().join(format!("justrust-join-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let key = request_key(&os(&["test", "-p", "x", "--", "filter"]));
        // Test filters do not change what is compiled.
        assert_eq!(key, request_key(&os(&["test", "-p", "x", "--", "other"])));
        assert_ne!(key, request_key(&os(&["test", "-p", "y"])));
        std::fs::write(root.join("1.req"), &key).unwrap();
        // Slot 1 not running: nothing to join.
        assert!(join_identical(&root, 4, &key).0.is_none());
        let held = try_lock(&root.join("1.lock")).unwrap();
        // Different request: no join even though slot 1 is running.
        assert!(join_identical(&root, 4, "other").0.is_none());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let _ = held.unlock();
            drop(held);
        });
        let (joined, waited) = join_identical(&root, 4, &key);
        let (idx, joined_lock) = joined.expect("should join slot 1");
        assert_eq!(idx, 1);
        assert!(waited >= 0.2, "waited {waited}");
        let _ = joined_lock.unlock();
        drop(joined_lock);
        t.join().unwrap();
        // The same command on other sources (it started before an edit):
        // waiting for it would end in compiling anyway.
        let held = try_lock(&root.join("1.lock")).unwrap();
        std::fs::write(root.join("1.run"), "20261126-175201000-1-pre\nold\n").unwrap();
        assert_eq!(read_owner(&root, 1).0, "20261126-175201000-1-pre");
        let (joined, waited) = join_identical_at(&root, 4, &key, "new");
        assert!(joined.is_none());
        assert_eq!(waited, 0.0);
        // Same sources, or sources nobody stamped: join as before.
        for stamp in ["old", ""] {
            let root2 = root.clone();
            let key2 = key.clone();
            let j = std::thread::spawn(move || join_identical_at(&root2, 4, &key2, stamp).0);
            std::thread::sleep(Duration::from_millis(150));
            assert!(!j.is_finished(), "did not wait with stamp {stamp:?}");
            // Let it through, then take the lock back for the next round.
            let _ = held.unlock();
            let got = j.join().unwrap();
            let (idx, got_lock) = got.expect("should join slot 1");
            assert_eq!(idx, 1);
            let _ = got_lock.unlock();
            drop(got_lock);
            held.lock().unwrap();
        }
        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn join_abandons_changed_request_without_waiting_for_unrelated_build() {
        let root =
            std::env::temp_dir().join(format!("justrust-join-changed-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let held = try_lock(&root.join("0.lock")).unwrap();
        std::fs::write(root.join("0.req"), "different").unwrap();
        // Even with the slot still locked, the unrelated owner is not queued on.
        let (joined, _) = wait_for_identical(&root, 0, "original", Duration::from_secs(300));
        assert!(joined.is_none());
        drop(held);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn join_timeout_does_not_claim_or_allocate_a_slot() {
        let root =
            std::env::temp_dir().join(format!("justrust-join-timeout-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("0.req"), "same").unwrap();
        let held = try_lock(&root.join("0.lock")).unwrap();
        let (joined, _) = wait_for_identical(&root, 0, "same", Duration::ZERO);
        assert!(joined.is_none());
        assert!(try_lock(&root.join("0.lock")).is_none());
        assert!(!root.join("1.lock").exists());
        drop(held);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unit_hashes_from_names() {
        assert_eq!(
            artifact_hash("libgpui-01e6fc7e6520e628.rlib"),
            Some("01e6fc7e6520e628")
        );
        assert_eq!(
            artifact_hash("jcode_desktop_ui-034d5c77386f7d52"),
            Some("034d5c77386f7d52")
        );
        assert_eq!(
            artifact_hash("libfoo_bar-0123456789abcdef.so"),
            Some("0123456789abcdef")
        );
        assert_eq!(artifact_hash("jcode_desktop_ui.d"), None);
        assert_eq!(artifact_hash("rmetaIfln9S"), None);
        // Regression: a 16-byte window ending mid-char must not abort the
        // search before the real hash.
        assert_eq!(
            artifact_hash(
                "x-a\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}-0123456789abcdef.rlib"
            ),
            Some("0123456789abcdef")
        );
        assert_eq!(dir_hash("gpui-01e6fc7e6520e628"), Some("01e6fc7e6520e628"));
        assert_eq!(
            dir_hash("jcode-desktop-ui-01be5818b91178de"),
            Some("01be5818b91178de")
        );
        assert_eq!(dir_hash("serde"), None);
        // Verus (verify/verus/src/unit_hash.rs): both parsers accept exactly
        // lowercase hex, so they cannot disagree on one unit.
        assert_eq!(dir_hash("gpui-01E6FC7E6520E628"), None);
        assert_eq!(artifact_hash("libgpui-01E6FC7E6520E628.rlib"), None);
    }

    #[test]
    fn stale_units_never_replace_newer_slot_units() {
        use std::collections::HashMap;
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let shared: HashMap<String, SystemTime> = [
            ("a-0000000000000001", t(10)),
            ("b-0000000000000002", t(20)),
            ("c-0000000000000003", t(30)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let slot: HashMap<String, SystemTime> = [
            ("b-0000000000000002", t(25)), // slot rebuilt it later: keep
            ("c-0000000000000003", t(5)),  // shared rebuilt it later: take
            ("d-0000000000000004", t(1)),  // slot only: keep
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let (missing, newer) = stale_units(&shared, &slot);
        assert_eq!(missing, ["a-0000000000000001"]);
        assert_eq!(newer, ["c-0000000000000003"]);
    }

    #[test]
    fn refresh_copies_whole_units_and_keeps_slot_work() {
        let base =
            std::env::temp_dir().join(format!("justrust-refresh-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        if !reflink_supported(&base) {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let shared = base.join("shared/debug");
        let slot = base.join("slot/debug");
        let unit = |root: &Path, name: &str, hash: &str, body: &str| {
            let fp = root.join(format!(".fingerprint/{name}-{hash}"));
            std::fs::create_dir_all(&fp).unwrap();
            std::fs::write(fp.join(format!("lib-{name}")), body).unwrap();
            std::fs::create_dir_all(root.join("deps")).unwrap();
            std::fs::write(root.join(format!("deps/lib{name}-{hash}.rlib")), body).unwrap();
            std::fs::write(root.join(format!("deps/{name}-{hash}.d")), body).unwrap();
        };
        unit(&shared, "old", "1111111111111111", "shared");
        unit(&slot, "old", "1111111111111111", "slot");
        unit(&slot, "mine", "3333333333333333", "slot");
        std::thread::sleep(Duration::from_millis(20));
        unit(&shared, "new", "2222222222222222", "shared");
        std::fs::create_dir_all(shared.join("build/new-2222222222222222")).unwrap();
        std::fs::write(shared.join("build/new-2222222222222222/output"), "o").unwrap();
        // Slot's copy of `old` is the newest: must survive.
        std::thread::sleep(Duration::from_millis(20));
        unit(&slot, "old", "1111111111111111", "slot2");

        let r = refresh(&shared, &slot).unwrap();
        assert_eq!((r.missing, r.newer, r.files), (1, 0, 3));
        let read = |p: &str| std::fs::read_to_string(slot.join(p)).unwrap();
        assert_eq!(read("deps/libnew-2222222222222222.rlib"), "shared");
        assert_eq!(read("deps/new-2222222222222222.d"), "shared");
        assert_eq!(read(".fingerprint/new-2222222222222222/lib-new"), "shared");
        assert_eq!(read("build/new-2222222222222222/output"), "o");
        assert_eq!(read("deps/libold-1111111111111111.rlib"), "slot2");
        assert_eq!(read("deps/libmine-3333333333333333.rlib"), "slot");

        // Shared rebuilds `old` later: the whole unit is replaced.
        std::thread::sleep(Duration::from_millis(20));
        unit(&shared, "old", "1111111111111111", "shared2");
        let r = refresh(&shared, &slot).unwrap();
        assert_eq!((r.missing, r.newer), (0, 1));
        assert_eq!(read("deps/libold-1111111111111111.rlib"), "shared2");
        assert_eq!(read(".fingerprint/old-1111111111111111/lib-old"), "shared2");
        // Nothing left to do.
        assert_eq!(refresh(&shared, &slot).unwrap(), Refresh::default());
        // Shared rebuilt `mine` to the identical state: not copied (copying
        // would only bump mtimes and dirty the slot's dependents).
        std::thread::sleep(Duration::from_millis(20));
        unit(&shared, "mine", "3333333333333333", "slot");
        assert_eq!(refresh(&shared, &slot).unwrap(), Refresh::default());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unloadable_crates_from_rustc_errors() {
        let out = [
            "error[E0463]: can't find crate for `jcode_app_core`",
            "error[E0463]: can't find crate for `jcode_tui_permissions`",
            "error[E0460]: found possibly newer version of crate `x` which `y` depends on",
            "error[E0432]: unresolved import `crate::bus`",
            "error[E0463]: can't find crate for `jcode_app_core`",
        ];
        assert_eq!(
            unloadable_crates(out.into_iter()),
            ["jcode_app_core", "jcode_tui_permissions", "x", "y"]
        );
    }

    #[test]
    fn dep_info_locality() {
        assert_eq!(
            dep_info_is_local(
                "/w/target/debug/deps/a-1.d: crates/a/src/lib.rs crates/a/src/m.rs\n"
            ),
            Some(true)
        );
        assert_eq!(
            dep_info_is_local(
                "/w/target/debug/deps/serde-1.d: /home/u/.cargo/registry/src/x/serde/src/lib.rs\n"
            ),
            Some(false)
        );
        assert_eq!(dep_info_is_local("garbage"), None);
    }

    #[test]
    fn refresh_never_takes_workspace_local_units() {
        let base = std::env::temp_dir().join(format!(
            "justrust-refresh-local-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        if !reflink_supported(&base) {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let shared = base.join("shared/debug");
        let slot = base.join("slot/debug");
        std::fs::create_dir_all(slot.join(".fingerprint")).unwrap();
        let unit = |name: &str, hash: &str, src: &str| {
            let fp = shared.join(format!(".fingerprint/{name}-{hash}"));
            std::fs::create_dir_all(&fp).unwrap();
            std::fs::write(fp.join(format!("lib-{name}")), "h").unwrap();
            std::fs::create_dir_all(shared.join("deps")).unwrap();
            let krate = name.replace('-', "_");
            std::fs::write(shared.join(format!("deps/lib{krate}-{hash}.rlib")), "r").unwrap();
            std::fs::write(
                shared.join(format!("deps/{krate}-{hash}.d")),
                format!("/t/debug/deps/{krate}-{hash}.d: {src}\n"),
            )
            .unwrap();
        };
        // A worktree built its own copy of a member into the shared dir.
        unit("my-app", "1111111111111111", "crates/my-app/src/lib.rs");
        unit("serde", "2222222222222222", "/r/serde/src/lib.rs");
        // The member's build-script run unit follows its package.
        std::fs::create_dir_all(shared.join(".fingerprint/my-app-3333333333333333")).unwrap();
        std::fs::write(
            shared.join(".fingerprint/my-app-3333333333333333/run-build-script-build-script-build"),
            "h",
        )
        .unwrap();
        let r = refresh(&shared, &slot).unwrap();
        assert_eq!((r.missing, r.newer), (1, 0));
        assert!(slot.join("deps/libserde-2222222222222222.rlib").exists());
        assert!(!slot.join("deps/libmy_app-1111111111111111.rlib").exists());
        assert!(!slot.join(".fingerprint/my-app-1111111111111111").exists());
        assert!(!slot.join(".fingerprint/my-app-3333333333333333").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn report_line_mentions_slot_and_seed() {
        let i = SlotInfo {
            slot: Some(2),
            target_dir: "/w/target/justrust-slots/2".into(),
            how: "new".into(),
            seed_secs: 12.5,
            busy: 1,
            capacity: 4,
            ..Default::default()
        };
        assert_eq!(
            i.report_line(),
            "slot 2 (new) /w/target/justrust-slots/2, seeded in 12.5s"
        );
        let i = SlotInfo {
            slot: Some(1),
            target_dir: "/w/s/1".into(),
            how: "sticky".into(),
            refresh_secs: 0.4,
            refreshed_units: 12,
            ..Default::default()
        };
        assert_eq!(
            i.report_line(),
            "slot 1 (sticky) /w/s/1, 12 newer units from shared in 0.4s"
        );
    }

    #[test]
    fn known_non_reflink_fs_skips_probe_without_warning() {
        let dir = std::env::temp_dir().join(format!("jr-slot-nonreflink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("target");
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        std::fs::write(target.join("debug/deps/liba-1111111111111111.rlib"), b"x").unwrap();

        let _prev = std::env::var_os("CARGO_TARGET_DIR");
        let args = [
            OsString::from("check"),
            OsString::from("--manifest-path"),
            dir.join("Cargo.toml").into_os_string(),
        ];
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();

        let mut probed = false;
        let slot = acquire_with_probe_and_fs(
            &args,
            |_| {
                probed = true;
                false
            },
            |_| true,
        );
        // Uncontended shared profile on a known non-reflink fs keeps shared dir
        // without calling the probe or printing a probe failure diagnostic.
        assert!(
            !probed,
            "known non-reflink fs must not invoke reflink probe"
        );
        assert!(slot.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn directory_metadata_cache_hits_and_invalidates_on_config_or_manifest_change() {
        let dir = std::env::temp_dir().join(format!("jr-slot-dircache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"dircache\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();

        let canonical = std::fs::canonicalize(&dir).unwrap();
        let expected = CargoDirectories {
            target_directory: Some(canonical.join("target")),
            build_directory: None,
        };
        save_cached_directories(&canonical, &expected);
        assert_eq!(load_cached_directories(&canonical), Some(expected.clone()));

        // Creating a new .cargo/config.toml invalidates the cached entry immediately.
        std::fs::create_dir_all(dir.join(".cargo")).unwrap();
        std::fs::write(
            dir.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"custom-target\"\n",
        )
        .unwrap();
        assert_eq!(load_cached_directories(&canonical), None);

        // Re-saving with the config present hits again, then editing Cargo.toml invalidates.
        let updated = CargoDirectories {
            target_directory: Some(canonical.join("custom-target")),
            build_directory: None,
        };
        save_cached_directories(&canonical, &updated);
        assert_eq!(load_cached_directories(&canonical), Some(updated));
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"dircache\"\nversion = \"0.1.1\"\nedition = \"2021\"\n",
        )
        .unwrap();
        assert_eq!(load_cached_directories(&canonical), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slot_release_unblocks_joiner_while_slot_struct_lives() {
        let dir =
            std::env::temp_dir().join(format!("justrust-slot-release-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join("0.lock");
        let lock = try_lock(&lock_path).unwrap();
        std::fs::write(dir.join("0.req"), "same").unwrap();
        std::fs::write(dir.join("0.run"), "owner-run\nstamp-a\n").unwrap();
        let mut slot = Slot {
            info: SlotInfo {
                slot: Some(0),
                target_dir: dir.join("0").to_string_lossy().into_owned(),
                how: "sticky".into(),
                ..Default::default()
            },
            args: Vec::new(),
            _lock: Some(lock),
        };
        assert!(
            try_lock_probe(&lock_path),
            "slot should be locked before release"
        );
        slot.release();
        assert!(
            !try_lock_probe(&lock_path),
            "slot should be unlocked after release while Slot is still alive"
        );
        // Info remains intact for post-build reporting/cleanup.
        assert_eq!(slot.info.slot, Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
