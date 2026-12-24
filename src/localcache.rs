//! Content-addressed cache for the project's own (workspace and path) crates.
//!
//! The dependency cache (`depcache.rs`) only takes registry and git units.
//! Local crates are rebuilt whenever cargo sees a changed mtime or a new
//! target dir, even when the exact same sources were compiled minutes ago:
//! reverting an edit, switching a branch back, a second build slot, or a
//! fresh target dir of the same checkout. This cache keys local units the
//! same way depcache does (every argument with the profile dir normalized,
//! `--extern`s by crate metadata, then every dep-info source and tracked env
//! var by content) and restores their outputs by reflink.
//!
//! ```text
//! ~/.justrust/cache/localcache/
//!   m/<base-key>.jsonl     manifest lines, as in depcache
//!   o/<result-key>/        outputs + meta.json
//!   s/<result-key>.<pid>/  staged by the shim, committed by the finisher
//! ```
//!
//! Differences from depcache, and why:
//! - **No extra rustc arguments.** Dependencies are compiled with the target
//!   dir and cargo home remapped. A local unit is compiled exactly as cargo
//!   asked, so recording never changes its output, its incremental state, or
//!   cargo's fingerprints. Consequence: outputs carry the checkout's absolute
//!   path (debuginfo `comp_dir`, `CARGO_MANIFEST_DIR`), so the key includes
//!   the working dir and a checkout at another path (a new `git worktree`)
//!   does not hit. Outputs naming the target dir as data are stored in a
//!   separate opt-in tier (`JUSTRUST_LOCALCACHE_TARGET_BOUND=1`) keyed by
//!   the exact target and profile paths. They can
//!   hit on a revert in that same directory, never in another build slot.
//! - **`-C incremental` accepted.** A hit leaves the incremental dir as it
//!   was. rustc validates incremental state by content hashes, so the next
//!   real compile is correct, it only reuses less if the state is older.
//! - **Stored off the critical path.** A local miss is the agent's edit
//!   loop, and its test binary is hundreds of MB (Desktop UI: 285 MB): hashing
//!   and scanning it costs ~0.5 s. The shim only hashes the inputs and
//!   reflinks the outputs into `s/` (milliseconds), then a detached, niced
//!   `justrust __localcache-finish` hashes, checks, commits, and collects.
//!   Only one finisher per cache publishes at a time. Contending finishers
//!   discard their optional stages rather than building an I/O backlog.
//!
//! On by default, `JUSTRUST_LOCALCACHE=0` turns it off, cache dir
//! `JUSTRUST_LOCALCACHE_DIR`, size cap `JUSTRUST_LOCALCACHE_MAX` (default
//! 10G, LRU like depcache). Every error means "compile normally".
//!
//! Accepted risk, same as depcache: inputs a proc macro or build script read
//! without telling rustc (no dep-info line, no `env!`) are not keyed.

use crate::depcache::{self, Entry, H128, LocalKey, OutFile, Outputs, Plan};
use crate::paths;
use crate::sys::Detach;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FINISH_ARG: &str = "__localcache-finish";
const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const GC_INTERVAL_SECS: f64 = 600.0;

pub fn enabled() -> bool {
    if !depcache::enabled() {
        return false;
    }
    match std::env::var("JUSTRUST_LOCALCACHE").as_deref() {
        Ok("1") | Ok("on") | Ok("true") | Ok("yes") => true,
        Ok(_) => false,
        Err(_) => DEFAULT_ON,
    }
}

/// On: revert 10.6 -> 0.7 s and a fresh target dir 66 -> 6.3 s on the
/// Desktop snapshot, loop overhead within noise (FINDINGS 50).
const DEFAULT_ON: bool = true;

pub fn cache_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("JUSTRUST_LOCALCACHE_DIR") {
        return Some(PathBuf::from(d));
    }
    paths::cache_root().map(|c| c.join("localcache"))
}

pub fn portable_enabled() -> bool {
    matches!(
        std::env::var("JUSTRUST_LOCALCACHE_PORTABLE").as_deref(),
        Ok("1" | "on" | "true" | "yes")
    )
}

/// Key a local unit. `salt`: arguments the shim adds to the compile
/// (linker selection), which change the output but are not in `args`.
pub fn plan(
    real: &Path,
    args: &[OsString],
    env: &[(String, String)],
    salt: Vec<String>,
) -> Option<Plan> {
    let portable = portable_enabled();
    if cfg!(target_os = "macos")
        && !portable
        && !target_bound_enabled()
        && salt.is_empty()
        && !crate::buildd::is_guess()
        && unpacked_macos_executable(args)
    {
        return None;
    }
    let root = cache_dir()?;
    depcache::plan_with(
        real,
        args,
        env,
        Some(LocalKey {
            root,
            salt,
            cwd: None,
            portable,
        }),
    )
}

/// Cargo's native unpacked debug links normally put absolute paths to the
/// target's object files in Apple's debug map. Those executables fail the
/// target-reference guard. Decline before hashing every linked rlib, not
/// after staging the whole binary. Keep the normal path for build scripts
/// (which need wrapping), custom profiles, cross builds and remapped links.
fn unpacked_macos_executable(args: &[OsString]) -> bool {
    let mut link = false;
    let mut named = false;
    let mut executable = false;
    let mut debug = false;
    let mut unpacked = false;
    let mut output = None;
    let mut classic_deps = None;
    let mut it = args.iter();
    while let Some(value) = it.next() {
        let Some(arg) = value.to_str() else {
            return false;
        };
        let mut next = || it.next().and_then(|s| s.to_str());
        match arg {
            "--crate-name" if next().is_some_and(|name| !name.starts_with("build_script_")) => {
                named = true;
            }
            "--out-dir" if output.is_none() => output = next().map(Path::new),
            "-L" => {
                let Some(dir) = next().and_then(|v| v.strip_prefix("dependency=")) else {
                    return false;
                };
                if Path::new(dir).ends_with("debug/deps") {
                    classic_deps = Some(Path::new(dir));
                }
            }
            "--crate-type" if next() == Some("bin") => executable = true,
            "--test" | "--crate-type=bin" => executable = true,
            "--emit=dep-info,link" => link = true,
            "-C" => match next() {
                Some("debuginfo=2") => debug = true,
                Some("split-debuginfo=unpacked") => unpacked = true,
                Some(v)
                    if !["debuginfo", "split", "strip", "link"]
                        .iter()
                        .any(|k| v.starts_with(k)) => {}
                _ => return false,
            },
            _ if arg.starts_with("--target")
                || arg.starts_with("--out-dir")
                || arg.starts_with("-L")
                || arg.starts_with('@')
                || arg.starts_with("--remap-path-prefix")
                || arg.starts_with("-Z")
                || arg.starts_with("--codegen")
                || arg.starts_with("-C")
                || arg.starts_with("--crate-")
                || arg.starts_with("--emit") =>
            {
                return false;
            }
            _ => {}
        }
    }
    let Some(out) = output else { return false };
    // Classic Cargo passes its own deps directory as -L. Newer Cargo
    // uses a per-unit out directory and only passes -L for indirect deps.
    let standard = classic_deps == Some(out)
        || (depcache::is_unit_out_dir(out)
            && depcache::profile_dir(out).is_some_and(|p| p.ends_with("debug")));
    named && link && executable && debug && unpacked && out.is_absolute() && standard
}

/// Prefer portable artifacts, then artifacts valid only at this exact target
/// and profile path. Keep both manifest and result namespaces distinct from
/// the portable cache so older clients cannot restore a target-bound entry.
pub fn restore(plan: &Plan, err: &mut dyn Write) -> Option<depcache::Hit> {
    restore_with(plan, err, target_bound_enabled())
}

fn target_bound_enabled() -> bool {
    matches!(
        std::env::var("JUSTRUST_LOCALCACHE_TARGET_BOUND").as_deref(),
        Ok("1" | "on" | "true" | "yes")
    )
}

fn restore_with(plan: &Plan, err: &mut dyn Write, target_bound: bool) -> Option<depcache::Hit> {
    plan.restore_local(err).or_else(|| {
        target_bound
            .then(|| target_bound_plan(plan).restore_local(err))
            .flatten()
    })
}

fn target_bound_key(key: &str, norm: &depcache::Norm) -> String {
    let mut h = H128::new();
    h.field(b"local-target-bound-v1");
    h.field(key.as_bytes());
    h.field(norm.target.as_bytes());
    h.field(norm.profile.as_bytes());
    h.hex()
}

fn target_bound_plan(plan: &Plan) -> Plan {
    let mut scoped = plan.clone();
    scoped.base = target_bound_key(&plan.base, &plan.norm);
    scoped
}

/// What the shim hands the finisher.
#[derive(Serialize, Deserialize)]
struct Staged {
    entry: Entry,
    /// Staged file names; `.d` files are already normalized.
    files: Vec<String>,
    stderr: Vec<String>,
    wall: f64,
    /// This build's target dir, and input files under it (allowed to be
    /// named in outputs, see `depcache::target_refs_are_inputs`).
    target: String,
    target_inputs: Vec<String>,
    manifest: PathBuf,
    /// Exact-target fallback. Absent in stages made by older binaries, which
    /// must still refuse nonportable output instead of publishing it globally.
    #[serde(default)]
    target_bound: Option<(PathBuf, String)>,
    /// Workspace root for portable local entries; outputs embedding it literally
    /// are rejected from cross-worktree publication.
    #[serde(default)]
    workspace: Option<String>,
    /// (file name, content hash) taken when the unit was staged, for outputs
    /// whose mtime Cargo moves afterwards (see `staged_content`).
    #[serde(default)]
    content: Vec<(String, String)>,
}

/// After a successful compile: key the inputs, reflink the outputs into a
/// staging dir, and leave the rest to a background finisher. Returns the
/// result key.
pub fn stage(plan: &Plan, start: f64, wall: f64, stderr: &[Vec<u8>]) -> Option<String> {
    // A Mac guess owns a disposable target. Keep any hashing in its
    // cancellable process group rather than leaving a detached finisher.
    if cfg!(target_os = "macos") && crate::buildd::is_guess() {
        return stage_commit(plan, start, wall, stderr, false, &finish_admitted);
    }
    stage_with(plan, start, wall, stderr, false, target_bound_enabled())
}

/// `sync` commits in this process instead of a detached finisher.
fn stage_with(
    plan: &Plan,
    start: f64,
    wall: f64,
    stderr: &[Vec<u8>],
    sync: bool,
    target_bound: bool,
) -> Option<String> {
    stage_commit(plan, start, wall, stderr, target_bound, &|dir| {
        if sync {
            finish_why(dir).is_ok()
        } else {
            spawn_finisher(dir)
        }
    })
}

/// `stage`, handing the staged dir to `commit`.
fn stage_commit(
    plan: &Plan,
    start: f64,
    wall: f64,
    stderr: &[Vec<u8>],
    target_bound: bool,
    commit: &dyn Fn(&Path) -> bool,
) -> Option<String> {
    let dep_info = plan
        .out_dir
        .join(format!("{}{}.d", plan.crate_name, plan.extra));
    let d = std::fs::read_to_string(&dep_info).ok()?;
    let (inputs, env_names) = depcache::parse_dep_info(&d);
    let mut entry = Entry {
        inputs: Vec::new(),
        env: Vec::new(),
        out: String::new(),
    };
    let mut h = H128::new();
    h.field(plan.base.as_bytes());
    for p in inputs {
        let abs = plan.cwd.join(&p);
        // An input modified after the compile started (an editor save, or a
        // hosted sync push landing mid-build) may differ from what rustc
        // read: hashing it now would pair new content with old outputs, and
        // every later build of the new content would restore stale code.
        // Generated OUT_DIR inputs are no exception: Cargo completes their
        // build script before this rustc invocation starts. A later mutation
        // can otherwise publish new input hashes with already-compiled output.
        let before = std::fs::symlink_metadata(&abs).ok()?;
        if !before.is_file() || !crate::sys::predates_build(&before, start) {
            return None;
        }
        let hash = depcache::file_hash(&abs, false)?;
        let after = std::fs::symlink_metadata(&abs).ok()?;
        if !crate::sys::predates_build(&after, start)
            || crate::sys::file_id(&before) != crate::sys::file_id(&after)
            || stamp(&before) != stamp(&after)
        {
            return None;
        }
        let np = plan.norm.norm(abs.to_str()?);
        h.field(np.as_bytes());
        h.field(hash.as_bytes());
        entry.inputs.push((np, hash));
    }
    for k in env_names {
        // Keep tracked env vars (e.g. CARGO_MANIFEST_DIR) literal with respect
        // to the workspace root so crates reading it at compile time never
        // reuse artifacts across different worktrees.
        let v = std::env::var(&k)
            .ok()
            .map(|v| plan.norm.norm_without_workspace(&v));
        h.field(k.as_bytes());
        h.field(v.as_deref().unwrap_or("\0unset").as_bytes());
        entry.env.push((k, v));
    }
    entry.out = h.hex();
    let root = &plan.root;
    let final_dir = root.join("o").join(&entry.out);
    let manifest = plan.manifest();
    if final_dir.join("meta.json").is_file() {
        // Same result already stored (two slots, or a rebuild after a
        // revert with the cache off): make sure the line is there.
        depcache::touch(&final_dir.join("meta.json"));
        let line = serde_json::to_string(&entry).ok()?;
        append_once(&manifest, &line)?;
        return Some(entry.out);
    }
    let scoped = target_bound.then(|| {
        (
            target_bound_plan(plan).manifest(),
            target_bound_key(&entry.out, &plan.norm),
        )
    });
    if let Some((manifest, out)) = &scoped
        && root.join("o").join(out).join("meta.json").is_file()
    {
        let mut scoped_entry = entry.clone();
        scoped_entry.out = out.clone();
        depcache::touch(&root.join("o").join(out).join("meta.json"));
        append_once(manifest, &serde_json::to_string(&scoped_entry).ok()?)?;
        return Some(scoped_entry.out);
    }
    if volatile(&entry) {
        return None;
    }

    let mut stderr_lines = Vec::new();
    let mut artifacts = Vec::new();
    for l in stderr {
        let s = String::from_utf8_lossy(l);
        let s = s.trim_end_matches(['\n', '\r']);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(s)
            && v.get("$message_type").and_then(|m| m.as_str()) == Some("artifact")
            && let Some(a) = v.get("artifact").and_then(|a| a.as_str())
        {
            artifacts.push(plan.cwd.join(a));
        }
        stderr_lines.push(plan.norm.norm(s));
    }
    let mut files = Vec::new();
    for e in std::fs::read_dir(&plan.out_dir).ok()?.flatten() {
        let name = e.file_name().to_str()?.to_owned();
        if name.starts_with('.') || !name.contains(&plan.extra) {
            continue;
        }
        let m = e.metadata().ok()?;
        let mtime = crate::sys::mtime_f64(&m);
        if m.is_file() && mtime + 1.0 >= start {
            files.push(name);
        }
    }
    files.sort();
    for a in &artifacts {
        let name = a.file_name()?.to_str()?;
        if a.parent() != Some(plan.out_dir.as_path()) || !files.iter().any(|f| f == name) {
            return None;
        }
    }

    let dir = root
        .join("s")
        .join(format!("{}.{}", entry.out, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    create_cache_dir(root, &dir).ok()?;
    let ok = files.iter().all(|name| {
        let src = plan.out_dir.join(name);
        if name.ends_with(".d") {
            std::fs::read_to_string(&src)
                .ok()
                .and_then(|t| std::fs::write(dir.join(name), plan.norm.norm(&t)).ok())
                .is_some()
        } else {
            // A hard link, not a reflink: btrfs flushes a file's dirty
            // pages before cloning it, ~170 ms for the fresh 285 MB Desktop
            // test binary. The finisher copies it out and checks it did not
            // change meanwhile.
            std::fs::hard_link(&src, dir.join(name)).is_ok()
                && std::fs::metadata(&src)
                    .ok()
                    .and_then(|m| std::fs::write(dir.join(format!("{name}.stamp")), stamp(&m)).ok())
                    .is_some()
        }
    });
    let content = if ok {
        staged_content(&plan.out_dir, &files)
    } else {
        Vec::new()
    };
    let target_inputs = entry
        .inputs
        .iter()
        .map(|(p, _)| plan.norm.denorm(p))
        .filter(|p| p.starts_with(&plan.norm.target))
        .collect();
    let staged = Staged {
        entry,
        files,
        stderr: stderr_lines,
        wall,
        target: plan.norm.target.clone(),
        target_inputs,
        manifest,
        target_bound: scoped,
        workspace: plan.norm.workspace.clone(),
        content,
    };
    let out = staged.entry.out.clone();
    if !ok
        || serde_json::to_vec(&staged)
            .ok()
            .and_then(|b| std::fs::write(dir.join("stage.json"), b).ok())
            .is_none()
        || !commit(&dir)
    {
        let _ = std::fs::remove_dir_all(&dir);
        return None;
    }
    Some(out)
}

/// Content hashes for a metadata-only unit's `.rmeta` outputs.
///
/// Cargo sets a check unit's `.rmeta` mtime back to the invocation time as
/// soon as rustc (this shim) exits. The stage hard-links that inode, so the
/// finisher saw a different stamp and refused the stage: almost every
/// `check` unit was compiled, staged, and then never published (44 of 44 on a
/// hosted `check -p uv-resolver`, 2026-11-25). The stamp cannot tell that
/// mtime move from a rewrite. A hash of the bytes staged here can: the
/// finisher publishes its private copy only if it still hashes to this.
///
/// Only metadata-only units: Cargo moves no other output's mtime, their
/// `.rmeta` is small, and every dependent hashes the same file to key
/// itself. A linked unit keeps the stamp alone, so staging a large binary
/// still costs no read. A file that changes while it is hashed gets no
/// hash, and stays guarded by its stamp.
///
/// jr-rustc writes interface sidecars (`.rmeta.jriface`, `.rmeta.jritems`,
/// `.rmeta.jrdeps`) next to the `.rmeta`. They belong to a metadata-only
/// unit, and Cargo leaves their mtimes alone, so their stamps still hold.
fn staged_content(out_dir: &Path, files: &[String]) -> Vec<(String, String)> {
    if !files
        .iter()
        .all(|n| n.ends_with(".d") || n.ends_with(".rmeta") || n.contains(".rmeta."))
    {
        return Vec::new();
    }
    files
        .iter()
        .filter(|n| n.ends_with(".rmeta"))
        .filter_map(|name| {
            let src = out_dir.join(name);
            let before = stamp(&std::fs::metadata(&src).ok()?);
            let hash = depcache::file_hash(&src, false)?;
            (stamp(&std::fs::metadata(&src).ok()?) == before).then(|| (name.clone(), hash))
        })
        .collect()
}

/// A tracked env var contains a fresh build-time stamp, so this result is
/// unlikely to be reused. Other env changes must remain cacheable: even
/// several distinct values can be a finite set of stable build inputs.
fn volatile(entry: &Entry) -> bool {
    entry.env.iter().any(|(_, v)| {
        v.as_deref()
            .is_some_and(|v| is_fresh_stamp(v, paths::now()))
    })
}

/// A Unix time in seconds or milliseconds from the last ten minutes: a
/// build script stamped the build time into the crate (`env!`), so this
/// result is never seen again. A stable value (`SOURCE_DATE_EPOCH`, a build
/// script that ran long ago) is older and still stored.
fn is_fresh_stamp(v: &str, now: f64) -> bool {
    let Ok(n) = v.trim().parse::<u64>() else {
        return false;
    };
    let secs = if n > 100_000_000_000 {
        n as f64 / 1000.0
    } else {
        n as f64
    };
    (now - secs).abs() < 600.0
}

fn spawn_finisher(dir: &Path) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    // Null stdio: cargo reads the shim's stderr until EOF, so the finisher
    // must not hold it.
    std::process::Command::new(exe)
        .arg(FINISH_ARG)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .detached()
        .spawn()
        .is_ok()
}

fn create_cache_dir(root: &Path, dir: &Path) -> std::io::Result<()> {
    match std::fs::create_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            repair_dir_mode(root);
            if let Some(parent) = dir.parent()
                && parent.starts_with(root)
            {
                repair_dir_mode(parent);
            }
            std::fs::create_dir_all(dir)
        }
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn repair_dir_mode(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
    }
}

#[cfg(not(unix))]
fn repair_dir_mode(_dir: &Path) {}

fn append_once(manifest: &Path, line: &str) -> Option<()> {
    let parent = manifest.parent()?;
    let root = parent.parent().unwrap_or(parent);
    create_cache_dir(root, parent).ok()?;
    let known = std::fs::read_to_string(manifest).unwrap_or_default();
    if !known.lines().any(|l| l == line) && paths::append_line(manifest, line).is_err() {
        repair_dir_mode(parent);
        paths::append_line(manifest, line).ok()?;
    }
    Some(())
}

/// `justrust __localcache-finish <staged dir>`: background commit.
pub fn finish_main(dir: PathBuf) -> ! {
    #[cfg(target_os = "macos")]
    if !portable_enabled()
        && !target_bound_enabled()
        && std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some()
        && let Some(run) = std::env::var_os("JUSTRUST_RUN_DIR")
        && let Some(package) = std::env::var_os("CARGO_MANIFEST_DIR")
    {
        yield_to_linker(
            &dir,
            Path::new(&run),
            Path::new(&package),
            std::thread::sleep,
        );
    }
    finish_admitted(&dir);
    std::process::exit(0);
}

/// Only defer when a local build looks likely to link a debug binary next.
/// In particular --lib and an unrecognized request must publish immediately.
#[cfg(any(target_os = "macos", test))]
fn expects_link(run: &Path, package: &Path) -> bool {
    let Some(meta) = std::fs::read(run.join("meta.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<crate::record::Meta>(&b).ok())
    else {
        return false;
    };
    if !matches!(meta.subcommand.as_str(), "build" | "b" | "run" | "r")
        || meta.toolchain.is_some()
        || meta.rustc_wrapper.is_some()
    {
        return false;
    }
    let mut bin = false;
    for arg in meta.args.iter().take_while(|a| *a != "--") {
        match arg.split('=').next().unwrap_or_default() {
            "--lib" | "--release" | "-r" | "--profile" | "--target" | "--example"
            | "--examples" | "--test" | "--tests" | "--bench" | "--benches" => return false,
            "--bin" | "--bins" => bin = true,
            _ => {}
        }
    }
    bin || package.join("src/main.rs").is_file()
}

/// Reading and checking a large new rlib can stall ld64 reading the same
/// pages (67 to 147 ms for an 81 MiB library). Only in the detached Mac
/// finisher, give the link a head start until the recording is complete.
/// Bound both the grace period and the number of waiting processes. Do not
/// tie up the writer slot, and still check the staged inode after yielding.
#[cfg(any(target_os = "macos", test))]
fn yield_to_linker(
    dir: &Path,
    run: &Path,
    package: &Path,
    mut pause: impl FnMut(std::time::Duration),
) {
    let Some(root) = dir.parent().and_then(Path::parent) else {
        return;
    };
    let summary = run.join("summary.json");
    if summary.is_file() {
        return;
    }
    let large_archive = std::fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|e| {
                e.path().extension().is_some_and(|ext| ext == "rlib")
                    && e.metadata()
                        .is_ok_and(|m| m.is_file() && m.len() >= 8 * 1024 * 1024)
            })
        })
    });
    if large_archive
        && expects_link(run, package)
        && let Some(_waiter) = try_finish_lock(&root.join("finish.yield.lock"))
    {
        for _ in 0..20 {
            if summary.is_file() {
                break;
            }
            pause(std::time::Duration::from_millis(8));
        }
    }
}

/// Same non-blocking writer limit and cache eviction for a detached
/// finisher and a cancellable Mac cache warm.
fn finish_admitted(dir: &Path) -> bool {
    // Idle I/O priority alone does not bound dirty page pressure: dozens of
    // copies on ext4 can stall foreground compilers in balance_dirty_pages.
    // Cache publication is optional. Drop a contending stage instead of
    // queueing another writer or retaining its potentially huge outputs.
    let Some(root) = dir.parent().and_then(Path::parent) else {
        return false;
    };
    let Some(_admission) = finisher_admission(root) else {
        let _ = std::fs::remove_dir_all(dir);
        // A dropped stage is a later miss. Count it where refusals are
        // counted, and never create a cache root that is not there.
        if root.is_dir() {
            let line = serde_json::json!({
                "t": paths::now(), "secs": 0.0, "cpu": 0.0, "ok": false,
                "target_bound": null, "why": "finisher_busy",
            });
            let _ = paths::append_line(&root.join("finish.jsonl"), &line.to_string());
        }
        return false;
    };
    crate::sys::lower_priority();
    // IOPRIO_WHO_PROCESS, class idle.
    // SAFETY: plain syscall on the current process.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
    let t0 = paths::now();
    let result = finish_why(dir);
    let outcome = result.ok();
    let ok = outcome.is_some();
    if !ok {
        let _ = std::fs::remove_dir_all(dir);
    }
    if let Some(root) = dir.parent().and_then(Path::parent) {
        let cpu = crate::sys::self_cpu();
        // The refusal reason names the guard that fired, never a path or a
        // crate name: this log is read when a cache that should hit misses.
        let line = serde_json::json!({
            "t": t0, "secs": paths::now() - t0, "cpu": cpu, "ok": ok,
            "target_bound": outcome, "why": result.err(),
        });
        let _ = paths::append_line(&root.join("finish.jsonl"), &line.to_string());
        maybe_gc(root);
    }
    ok
}

fn finisher_admission(root: &Path) -> Option<std::fs::File> {
    // One writer per cache unless the cache is the hosted, portable one:
    // unbounded finishers put a hosted guest at 81-84% IO wait (2026-11-13).
    // Dropped stages are logged as `finisher_busy`. Measure those before
    // raising either number.
    let slots: usize = if portable_enabled() { 8 } else { 1 };
    let wait = if slots > 1 {
        Some(std::time::Duration::from_secs(5))
    } else {
        None
    };
    finisher_admission_with(root, slots, wait)
}

fn try_finish_lock(path: &Path) -> Option<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

fn finisher_admission_with(
    root: &Path,
    slots: usize,
    wait: Option<std::time::Duration>,
) -> Option<std::fs::File> {
    if !root.is_dir() {
        return None;
    }
    let deadline = wait.map(|d| std::time::Instant::now() + d);
    loop {
        for slot in 0..slots {
            let name = if slot == 0 {
                "finish.lock".to_owned()
            } else {
                format!("finish.{slot}.lock")
            };
            if let Some(file) = try_finish_lock(&root.join(name)) {
                return Some(file);
            }
        }
        let until = deadline?;
        if std::time::Instant::now() >= until {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Hash and check the staged outputs, then publish them.
#[cfg(test)]
fn finish(dir: &Path) -> Option<bool> {
    finish_why(dir).ok()
}

/// `finish`, naming the guard that refused the stage.
fn finish_why(dir: &Path) -> Result<bool, &'static str> {
    let mut staged: Staged = std::fs::read(dir.join("stage.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("stage_unreadable")?;
    let mut outs = Outputs {
        files: Vec::new(),
        stderr: staged.stderr,
        wall: staged.wall,
        glibc: None,
    };
    let mut target_bound = false;
    for name in &staged.files {
        let p = dir.join(name);
        let text = name.ends_with(".d");
        let hash = if text {
            depcache::file_hash(&p, false).ok_or("output_hash_failed")?
        } else {
            let content = staged
                .content
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, h)| h.as_str());
            unlink_copy(&p, content)?;
            hash_private_output(&p, |bytes| {
                let target_ref =
                    !depcache::target_refs_are_inputs(bytes, &staged.target, &staged.target_inputs);
                let workspace_ref = staged
                    .workspace
                    .as_deref()
                    .is_some_and(|ws| memchr::memmem::find(bytes, ws.as_bytes()).is_some());
                if target_ref || workspace_ref {
                    // Do not weaken the portable guard. Runtime paths such as
                    // CARGO_BIN_EXE or unremapped workspace paths remain valid only
                    // in their original checkout/target.
                    if staged.target_bound.is_none() {
                        return Err(if target_ref {
                            "output_names_target_dir"
                        } else {
                            "output_names_workspace"
                        });
                    }
                    target_bound = true;
                }
                if !name.ends_with(".rlib") && !name.ends_with(".rmeta") {
                    let need = depcache::needed_glibc(&p).ok_or("glibc_unreadable")?;
                    if need > (0, 0) {
                        outs.glibc = Some(outs.glibc.map_or(need, |g| g.max(need)));
                    }
                }
                Ok(())
            })?
        };
        outs.files.push(OutFile {
            name: name.clone(),
            hash,
            text,
        });
    }
    if target_bound {
        let (manifest, out) = staged.target_bound.take().ok_or("target_bound_missing")?;
        staged.manifest = manifest;
        staged.entry.out = out;
    }
    let _ = std::fs::remove_file(dir.join("stage.json"));
    serde_json::to_vec(&outs)
        .ok()
        .and_then(|b| std::fs::write(dir.join("meta.json"), b).ok())
        .ok_or("meta_write_failed")?;
    let root = dir
        .parent()
        .and_then(Path::parent)
        .ok_or("stage_outside_cache")?;
    create_cache_dir(root, &root.join("o")).map_err(|_| "cache_dir_failed")?;
    let final_dir = root.join("o").join(&staged.entry.out);
    if std::fs::rename(dir, &final_dir).is_err() {
        // Another process committed the same result first.
        let _ = std::fs::remove_dir_all(dir);
        if !final_dir.join("meta.json").is_file() {
            return Err("publish_rename_failed");
        }
    }
    let line = serde_json::to_string(&staged.entry).map_err(|_| "entry_encode_failed")?;
    append_once(&staged.manifest, &line).ok_or("manifest_append_failed")?;
    Ok(target_bound)
}

/// `unlink_copy` has already detached this output from Cargo's inode. Hash
/// the bytes we inspected instead of reading the private copy a second time.
/// Pin its inode through the final path check and refuse a rewrite or swap.
fn hash_private_output(
    path: &Path,
    inspect: impl FnOnce(&[u8]) -> Result<(), &'static str>,
) -> Result<String, &'static str> {
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        const IO: &str = "output_unreadable";
        let mut file = std::fs::File::open(path).map_err(|_| IO)?;
        let before = file.metadata().map_err(|_| IO)?;
        if !before.is_file() || before.nlink() != 1 {
            return Err("output_content_changed");
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|_| IO)?;
        inspect(&bytes)?;
        let hash = depcache::hash_file_bytes(&bytes);
        let after = std::fs::symlink_metadata(path).map_err(|_| "output_hash_failed")?;
        if after.nlink() != 1
            || crate::sys::file_id(&before) != crate::sys::file_id(&after)
            || before.len() != bytes.len() as u64
            || after.len() != before.len()
            || crate::sys::mtime(&before) != crate::sys::mtime(&after)
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Err("output_content_changed");
        }
        Ok(hash)
    }
    #[cfg(not(unix))]
    {
        // No stable device/inode identity in std here. Keep the strict reread.
        inspect(&std::fs::read(path).map_err(|_| "output_unreadable")?)?;
        depcache::file_hash(path, false).ok_or("output_hash_failed")
    }
}

fn stamp(m: &std::fs::Metadata) -> String {
    let (s, ns) = crate::sys::mtime(m);
    format!("{}:{}:{s}:{ns}", crate::sys::file_id(m).1, m.len())
}

/// Replace a staged hard link with a private copy. Refused when the build
/// dir's file changed after staging (rewritten in place by a later build):
/// its content no longer matches the key.
///
/// `content` is the hash of the bytes that were staged, when the shim took
/// one. A stamp that moved is then not a refusal by itself: the copy is
/// published if, and only if, it hashes to the staged bytes.
fn unlink_copy(p: &Path, content: Option<&str>) -> Result<(), &'static str> {
    const IO: &str = "output_copy_failed";
    let stamp_file = PathBuf::from(format!("{}.stamp", p.display()));
    let want = std::fs::read_to_string(&stamp_file).map_err(|_| IO)?;
    let _ = std::fs::remove_file(&stamp_file);
    let now = |p: &Path| std::fs::metadata(p).map(|m| stamp(&m)).map_err(|_| IO);
    let moved = now(p)? != want;
    if moved && content.is_none() {
        return Err("output_stamp_moved");
    }
    let tmp = PathBuf::from(format!("{}.copy", p.display()));
    if !depcache::reflink_or_copy(p, &tmp) {
        return Err(IO);
    }
    // Checked again after the copy: any write in between moves the mtime.
    if moved || now(p)? != want {
        let Some(content) = content else {
            let _ = std::fs::remove_file(&tmp);
            return Err("output_stamp_moved");
        };
        if depcache::file_hash(&tmp, false).as_deref() != Some(content) {
            let _ = std::fs::remove_file(&tmp);
            return Err("output_content_changed");
        }
    }
    std::fs::rename(&tmp, p).map_err(|_| IO)
}

fn max_bytes() -> u64 {
    std::env::var("JUSTRUST_LOCALCACHE_MAX")
        .ok()
        .and_then(|v| crate::depcache_gc::parse_size(&v))
        .unwrap_or(DEFAULT_MAX_BYTES)
}

/// LRU down to the cap, at most every ten minutes, from the finisher.
fn maybe_gc(root: &Path) {
    let stamp = root.join("gc.stamp");
    if let Ok(m) = std::fs::metadata(&stamp) {
        let age = paths::now() - crate::sys::mtime_f64(&m);
        if age < GC_INTERVAL_SECS {
            return;
        }
    }
    if std::fs::write(&stamp, b"").is_err() {
        return;
    }
    // Stale stages from crashed shims or finishers.
    for e in std::fs::read_dir(root.join("s"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(m) = e.metadata()
            && paths::now() - crate::sys::mtime_f64(&m) > 3600.0
        {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    let max = max_bytes();
    if max > 0 {
        crate::depcache_gc::prune(root, max, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unpacked_mac_debug_executables_decline_before_hashing() {
        let skip = |args: &str| {
            unpacked_macos_executable(
                &args
                    .split_whitespace()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        let flags = "--emit=dep-info,link -C embed-bitcode=no -C debuginfo=2 -C split-debuginfo=unpacked --out-dir /p/debug/deps -L dependency=/p/debug/deps";
        let bin = format!("--crate-name app --crate-type bin {flags} -C metadata=1234");
        let unit = bin.replace(
            "/p/debug/deps -L dependency=/p/debug/deps",
            "/p/debug/build/app/0123456789abcdef/out",
        );
        assert_eq!(skip(&bin), cfg!(unix));
        assert_eq!(
            skip(&format!("--crate-name app {flags} --test")),
            cfg!(unix)
        );
        assert_eq!(skip(&unit), cfg!(unix));
        assert_eq!(
            skip(&format!(
                "{unit} -L dependency=/p/debug/build/lib/1234567812345678/out"
            )),
            cfg!(unix)
        );
        for change in [
            unit.replace("0123456789abcdef", "not-a-unit"),
            unit.replace("/debug/", "/release/"),
            bin.replace("/debug/", "/custom/"),
            bin.replace("/p/", "p/"),
            bin.replace("dependency=/p/", "dependency=/other/"),
            bin.replace("-L dependency=/p/debug/deps", ""),
            bin.replace("--crate-name app ", ""),
            bin.replace("name app", "name build_script_build"),
            bin.replace("type bin", "type lib"),
            bin.replace("type bin", "type proc-macro"),
            bin.replace("dep-info,link", "dep-info,metadata"),
            bin.replace("unpacked", "packed"),
            bin.replace("debuginfo=2", "debuginfo=0"),
            format!("{bin} -C split-debuginfo=off"),
            format!("{bin} -Cdebuginfo=0"),
            format!("{bin} -C strip=debuginfo"),
            format!("{bin} -C linker=other"),
            format!("{bin} -Z unstable-options"),
            format!("{bin} --remap-path-prefix=target=/build"),
            format!("{bin} --target x86_64-unknown-linux-gnu"),
            format!("{bin} --target aarch64-apple-darwin"),
            format!("{bin} @response-file"),
        ] {
            assert!(!skip(&change), "{change}");
        }
    }

    #[test]
    fn only_likely_local_debug_links_get_an_archive_head_start() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let request = |cmd: &str| {
            let meta = crate::record::Meta {
                subcommand: cmd.split_whitespace().next().unwrap().into(),
                args: cmd.split_whitespace().map(str::to_owned).collect(),
                ..Default::default()
            };
            std::fs::write(dir.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
            expects_link(dir, dir)
        };
        assert!(!request("build"));
        assert!(request("b --bin=tool"));
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        assert!(request("build --locked --offline"));
        assert!(request("run -- --lib"));
        for cmd in [
            "build --lib",
            "build --release",
            "build --profile=release",
            "build --target aarch64-apple-darwin",
            "check",
            "test --lib",
        ] {
            assert!(!request(cmd), "{cmd}");
        }
        std::fs::write(dir.join("meta.json"), "{").unwrap();
        assert!(!expects_link(dir, dir));
    }

    #[test]
    fn archive_yield_is_bounded_and_leaves_the_writer_free() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let stage = root.join("s/first");
        let run = root.join("run");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::create_dir(&run).unwrap();
        let small = stage.join("libtest.rlib");
        std::fs::write(&small, b"small").unwrap();
        let meta = crate::record::Meta {
            subcommand: "build".into(),
            args: vec!["build".into(), "--bins".into()],
            ..Default::default()
        };
        std::fs::write(run.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        yield_to_linker(&stage, &run, root, |_| panic!("small archive"));
        std::fs::File::create(&small)
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();
        yield_to_linker(&stage, &root.join("other"), root, |_| {
            panic!("not recording")
        });
        let mut time = std::time::Duration::ZERO;
        yield_to_linker(&stage, &run, root, |dt| time += dt);
        assert_eq!(time.as_millis(), 160);
        // A concurrent fork can briefly retain the first root's lock.
        let second = tempfile::tempdir().unwrap();
        let root = second.path();
        let stage = root.join("s/next");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::hard_link(&small, stage.join("next.rlib")).unwrap();
        let mut steps = 0;
        yield_to_linker(&stage, &run, root, |_| {
            assert!(finisher_admission_with(root, 1, None).is_some());
            yield_to_linker(&stage, &run, root, |_| panic!("two waiting finishers"));
            steps += 1;
            std::fs::write(run.join("summary.json"), "{}").unwrap();
        });
        assert_eq!(steps, 1);
        yield_to_linker(&stage, &run, root, |_| panic!("completed run"));
    }

    #[cfg(unix)]
    #[test]
    fn private_output_hash_is_bound_to_inspected_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("artifact");
        std::fs::write(&p, b"initial").unwrap();
        let hash = hash_private_output(&p, |bytes| {
            assert_eq!(bytes, b"initial");
            Ok(())
        })
        .unwrap();
        assert_eq!(Some(hash), depcache::file_hash(&p, false));
        assert_eq!(
            hash_private_output(&p, |_| Err("output_names_workspace")),
            Err("output_names_workspace")
        );

        // Rewrite the same inode and length. Force a distinct mtime even on
        // coarse filesystems rather than depending on a sleep.
        assert_eq!(
            hash_private_output(&p, |_| {
                std::fs::write(&p, b"changed").unwrap();
                std::fs::File::open(&p)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH)
                    .unwrap();
                Ok(())
            }),
            Err("output_content_changed")
        );
        // Atomically replace the file with another of the same length and mtime.
        let other = dir.path().join("replacement");
        std::fs::write(&other, b"swapped").unwrap();
        std::fs::File::open(&other)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(
            hash_private_output(&p, |_| {
                std::fs::rename(&other, &p).unwrap();
                Ok(())
            }),
            Err("output_content_changed")
        );
        std::fs::hard_link(&p, &other).unwrap();
        assert_eq!(
            hash_private_output(&p, |_| Ok(())),
            Err("output_content_changed")
        );
    }

    #[test]
    fn finisher_admission_drops_contention_and_releases_on_exit() {
        let root = std::env::temp_dir().join(format!(
            "justrust-finisher-admission-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let first = finisher_admission_with(&root, 1, None).unwrap();
        assert!(finisher_admission_with(&root, 1, None).is_none());
        let other = root.join("independent-cache");
        std::fs::create_dir_all(&other).unwrap();
        assert!(finisher_admission_with(&other, 1, None).is_some());
        drop(first);
        // A child another test is forking can hold the lock until it execs.
        #[cfg(unix)]
        assert!(crate::test_fork::eventually(|| {
            finisher_admission_with(&root, 1, None).is_some()
        }));
        #[cfg(not(unix))]
        assert!(finisher_admission_with(&root, 1, None).is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finisher_admission_allows_parallel_slots() {
        let root =
            std::env::temp_dir().join(format!("justrust-finisher-parallel-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let held: Vec<_> = (0..4)
            .map(|_| finisher_admission_with(&root, 4, None).expect("slot available"))
            .collect();
        assert!(finisher_admission_with(&root, 4, None).is_none());
        drop(held);
        // A child another test is forking can hold the locks until it execs.
        #[cfg(unix)]
        assert!(crate::test_fork::eventually(|| {
            finisher_admission_with(&root, 4, None).is_some()
        }));
        #[cfg(not(unix))]
        assert!(finisher_admission_with(&root, 4, None).is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finisher_admission_fails_open_when_cache_root_is_missing() {
        let root = std::env::temp_dir().join(format!(
            "justrust-finisher-missing-root-{}",
            std::process::id()
        ));
        assert!(!root.exists());
        assert!(finisher_admission(&root).is_none());
        assert!(!root.exists());
    }

    #[test]
    fn generated_inputs_must_predate_the_rustc_invocation() {
        let base = std::env::temp_dir().join(format!(
            "justrust-localcache-generated-race-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let future = paths::now() as u64 + 3600;
        for (name, modified, cacheable) in [("stable", 1000, true), ("changed", future, false)] {
            let ws = base.join(name);
            let profile = ws.join("target/debug");
            let out_dir = profile.join("deps");
            let input = profile.join("build/generator/out/generated.rs");
            std::fs::create_dir_all(input.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::write(&input, "pub const VALUE: u8 = 2;").unwrap();
            // Bracket the simulated invocation with controlled mtimes. Use
            // a real-time start since writing the fixture also sets ctime.
            // Windows needs write access to set file times.
            std::fs::OpenOptions::new()
                .write(true)
                .open(&input)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new().set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified),
                    ),
                )
                .unwrap();
            std::fs::write(
                out_dir.join("fixture-123.d"),
                format!("fixture: {}\n", input.display()),
            )
            .unwrap();
            std::fs::write(out_dir.join("libfixture-123.rmeta"), b"compiled metadata").unwrap();
            let plan = Plan {
                base: "base-key".into(),
                out_dir,
                extra: "-123".into(),
                crate_name: "fixture".into(),
                cwd: ws.clone(),
                norm: depcache::Norm::with_cargo_home(&profile, &ws.join("cargo-home")).unwrap(),
                root: ws.join("cache"),
                extra_args: vec![],
                unkeyed_env: vec![],
            };
            assert_eq!(
                stage_with(&plan, paths::now() + 0.1, 1.0, &[], true, true).is_some(),
                cacheable,
                "{name}: generated inputs written after rustc started must not pair new content with old output"
            );
            if !cacheable {
                assert!(!plan.manifest().exists());
                assert!(!target_bound_plan(&plan).manifest().exists());
            }
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn cargo_mtime_shift_does_not_refuse_a_check_unit() {
        // Cargo resets a check unit's `.rmeta` mtime to the invocation time
        // right after rustc exits, before the finisher runs.
        let base = std::env::temp_dir().join(format!(
            "justrust-localcache-mtime-shift-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let set_mtime = |path: &Path, secs: u64| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new()
                        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)),
                )
                .unwrap();
        };
        for (name, linked, rewritten, refusal) in [
            ("shifted", false, false, None),
            ("rewritten", false, true, Some("output_content_changed")),
            ("linked", true, false, Some("output_stamp_moved")),
        ] {
            let published = refusal.is_none();
            let ws = base.join(name);
            let profile = ws.join("target/debug");
            let out_dir = profile.join("deps");
            let input = ws.join("src/lib.rs");
            std::fs::create_dir_all(input.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::write(&input, "pub const VALUE: u8 = 2;").unwrap();
            set_mtime(&input, 1000);
            std::fs::write(
                out_dir.join("fixture-123.d"),
                format!("fixture: {}\n", input.display()),
            )
            .unwrap();
            let rmeta = out_dir.join("libfixture-123.rmeta");
            std::fs::write(&rmeta, b"compiled metadata").unwrap();
            // jr-rustc's interface sidecars sit next to every `.rmeta`.
            for side in ["jriface", "jritems", "jrdeps"] {
                std::fs::write(
                    out_dir.join(format!("libfixture-123.rmeta.{side}")),
                    b"sidecar",
                )
                .unwrap();
            }
            if linked {
                std::fs::write(out_dir.join("libfixture-123.rlib"), b"compiled code").unwrap();
            }
            let plan = Plan {
                base: "base-key".into(),
                out_dir,
                extra: "-123".into(),
                crate_name: "fixture".into(),
                cwd: ws.clone(),
                norm: depcache::Norm::with_cargo_home(&profile, &ws.join("cargo-home")).unwrap(),
                root: ws.join("cache"),
                extra_args: vec![],
                unkeyed_env: vec![],
            };
            let held = std::cell::RefCell::new(None);
            assert!(
                stage_commit(&plan, paths::now() + 0.1, 1.0, &[], false, &|dir| {
                    *held.borrow_mut() = Some(dir.to_path_buf());
                    true
                })
                .is_some(),
                "{name}: staged"
            );
            let dir = held.into_inner().expect("stage handed to the finisher");
            if rewritten {
                // Same inode and length, different bytes: a later build.
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&rmeta)
                    .unwrap()
                    .write_all(b"REWRITTEN metadat")
                    .unwrap();
            }
            set_mtime(&rmeta, 1500);
            assert_eq!(finish_why(&dir), refusal.map_or(Ok(false), Err), "{name}");
            assert_eq!(plan.manifest().exists(), published, "{name}: manifest");
            if published {
                let entry: Entry = serde_json::from_str(
                    std::fs::read_to_string(plan.manifest())
                        .unwrap()
                        .lines()
                        .next()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(
                    std::fs::read(
                        plan.root
                            .join("o")
                            .join(entry.out)
                            .join("libfixture-123.rmeta")
                    )
                    .unwrap(),
                    b"compiled metadata"
                );
            }
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn build_time_stamps_are_volatile() {
        let now = 1_791_789_578.0;
        assert!(is_fresh_stamp("1791789570", now));
        assert!(is_fresh_stamp("1791789570123", now));
        assert!(
            !is_fresh_stamp("1791700000", now),
            "SOURCE_DATE_EPOCH a day ago"
        );
        assert!(!is_fresh_stamp("0.5.1", now));
        assert!(!is_fresh_stamp("42", now));
    }

    #[test]
    fn stable_env_variants_remain_cacheable() {
        // Three or more values do not establish that an input is volatile.
        // Admission must not depend on which variants were stored first.
        let entries: Vec<Entry> = [Some("red"), Some("blue"), Some("green"), None]
            .into_iter()
            .map(|value| Entry {
                inputs: vec![("src/lib.rs".into(), "same-source-hash".into())],
                env: vec![("FLAVOR".into(), value.map(str::to_owned))],
                out: String::new(),
            })
            .collect();
        for entry in entries.iter().chain(entries.iter().rev()) {
            assert!(!volatile(entry), "stable env variant: {:?}", entry.env);
        }
    }

    #[test]
    fn fresh_seconds_and_milliseconds_env_stamps_skip_admission() {
        let now = paths::now();
        for value in [
            format!("{}", now as u64),
            format!("{}", (now * 1000.0) as u64),
        ] {
            let entry = Entry {
                inputs: vec![("src/lib.rs".into(), "same-source-hash".into())],
                env: vec![("BUILD_ID".into(), Some(value))],
                out: String::new(),
            };
            assert!(volatile(&entry), "fresh build stamp: {:?}", entry.env);
        }
        let fixed_epoch = Entry {
            inputs: vec![("src/lib.rs".into(), "same-source-hash".into())],
            env: vec![("SOURCE_DATE_EPOCH".into(), Some("1791700000".into()))],
            out: String::new(),
        };
        assert!(
            !volatile(&fixed_epoch),
            "stable old epoch remains cacheable"
        );
    }

    #[test]
    fn legacy_stages_preserve_the_portable_guard() {
        let base =
            std::env::temp_dir().join(format!("justrust-localcache-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for (name, portable, scoped) in [
            ("portable", true, false),
            ("refused", false, false),
            ("scoped", false, true),
        ] {
            let root = base.join(name);
            let dir = root.join("s/stage");
            std::fs::create_dir_all(&dir).unwrap();
            let target = root.join("target").display().to_string();
            let bytes = if portable {
                "portable metadata".to_owned()
            } else {
                format!("runtime data: {target}/debug/current")
            };
            let file = dir.join("unit.rmeta");
            std::fs::write(&file, bytes).unwrap();
            std::fs::write(
                dir.join("unit.rmeta.stamp"),
                stamp(&std::fs::metadata(&file).unwrap()),
            )
            .unwrap();
            let manifest = root.join("m/portable.jsonl");
            let scoped_manifest = root.join("m/scoped.jsonl");
            let staged = Staged {
                entry: Entry {
                    inputs: vec![],
                    env: vec![],
                    out: "portable".into(),
                },
                files: vec!["unit.rmeta".into()],
                stderr: vec![],
                wall: 1.0,
                target,
                target_inputs: vec![],
                manifest: manifest.clone(),
                target_bound: scoped.then(|| (scoped_manifest.clone(), "scoped".into())),
                workspace: None,
                content: vec![],
            };
            let mut value = serde_json::to_value(&staged).unwrap();
            if !scoped {
                value.as_object_mut().unwrap().remove("target_bound");
            }
            std::fs::write(dir.join("stage.json"), value.to_string()).unwrap();
            assert_eq!(finish(&dir), (portable || scoped).then_some(scoped));
            assert_eq!(manifest.exists(), portable);
            assert_eq!(root.join("o/portable/meta.json").exists(), portable);
            assert_eq!(scoped_manifest.exists(), scoped);
            assert_eq!(root.join("o/scoped/meta.json").exists(), scoped);
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn target_bound_outputs_reuse_only_the_exact_target_and_profile() {
        if std::env::var_os("JR_TARGET_BOUND_TEST_CHILD").is_none() {
            // Other tests fork while cache restoration has an executable open
            // for writing. Their pre-exec children can temporarily inherit the
            // fd and cause ETXTBSY. Isolate this fixture, without retrying or
            // hiding any restore or executable errors.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "localcache::tests::target_bound_outputs_reuse_only_the_exact_target_and_profile",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("JR_TARGET_BOUND_TEST_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "justrust-localcache-target-bound-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        let runtime_data = ws.join("t1/debug/current.txt");
        let source = format!(
            "fn main() {{ print!(\"{{}}\", std::fs::read_to_string({:?}).unwrap()); }}",
            runtime_data.to_str().unwrap()
        );
        std::fs::write(ws.join("src/main.rs"), &source).unwrap();
        let rustc = paths::find_on_path("rustc", Path::new("/nonexistent")).unwrap();
        let build = |target: &str, profile: &str| {
            let out = ws.join(target).join(profile).join("deps");
            std::fs::create_dir_all(&out).unwrap();
            let args: Vec<OsString> = [
                "--crate-name",
                "bound",
                "--edition=2021",
                "src/main.rs",
                "--crate-type",
                "bin",
                "--emit=dep-info,link",
                "-C",
                "extra-filename=-0123456789abcdef",
                "--out-dir",
                out.to_str().unwrap(),
            ]
            .into_iter()
            .map(OsString::from)
            .collect();
            let plan = depcache::plan_with(
                &rustc,
                &args,
                &[],
                Some(LocalKey {
                    root: base.join("cache"),
                    salt: vec![],
                    cwd: Some(ws.clone()),
                    portable: false,
                }),
            )
            .unwrap();
            (plan, args)
        };
        let (plan, args) = build("t1", "debug");
        std::fs::write(&runtime_data, "first").unwrap();
        // Taken before the compile, after the sources were written, as the
        // shim does: output mtimes are compared against it.
        let start = paths::now();
        assert!(
            std::process::Command::new(&rustc)
                .args(&args)
                .current_dir(&ws)
                .status()
                .unwrap()
                .success()
        );
        assert!(stage_with(&plan, start, 1.5, &[], true, true).is_some());
        assert!(
            !plan.manifest().exists(),
            "target-bound output must never be advertised as portable"
        );
        assert!(plan.restore(&mut Vec::new()).is_none());
        let binary = plan.out_dir.join(format!(
            "bound-0123456789abcdef{}",
            std::env::consts::EXE_SUFFIX
        ));
        std::fs::remove_file(&binary).unwrap();
        assert!(restore_with(&plan, &mut Vec::new(), false).is_none());
        let hit = restore_with(&plan, &mut Vec::new(), true).expect("same-target restore");
        assert_eq!(hit.saved_secs, 1.5);
        assert_eq!(
            std::process::Command::new(&binary).output().unwrap().stdout,
            b"first"
        );
        // A runtime path must continue resolving the current file, not freeze
        // its old contents into the key or replay a different target's path.
        std::fs::write(&runtime_data, "second").unwrap();
        assert_eq!(
            std::process::Command::new(&binary).output().unwrap().stdout,
            b"second"
        );
        let (other_target, _) = build("t2", "debug");
        let (other_profile, _) = build("t1", "release");
        for other in [&other_target, &other_profile] {
            assert_eq!(
                plan.base, other.base,
                "portable base is deliberately shared"
            );
            assert!(restore_with(other, &mut Vec::new(), true).is_none());
        }
        std::fs::write(ws.join("src/main.rs"), "fn main() {}").unwrap();
        assert!(restore_with(&plan, &mut Vec::new(), true).is_none());
        std::fs::write(ws.join("src/main.rs"), &source).unwrap();
        assert!(restore_with(&plan, &mut Vec::new(), true).is_some());
        std::fs::remove_dir_all(plan.root.join("o").join(&hit.out)).unwrap();
        assert!(
            restore_with(&plan, &mut Vec::new(), true).is_none(),
            "eviction fails open"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    /// A local unit stored by one target dir is restored into another one,
    /// with its dep-info rewritten and stderr replayed, and misses once a
    /// source changes.
    #[test]
    fn local_unit_round_trip_across_target_dirs() {
        let base = std::env::temp_dir().join(format!("justrust-localcache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn f() {}").unwrap();
        let cache = base.join("cache");
        let rustc = paths::find_on_path("rustc", Path::new("/nonexistent")).unwrap();
        let build = |target: &str| -> (Plan, Vec<OsString>) {
            let out = ws.join(target).join("debug/deps");
            std::fs::create_dir_all(&out).unwrap();
            let args: Vec<OsString> = [
                "--crate-name",
                "w",
                "--edition=2021",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "-C",
                "extra-filename=-0123456789abcdef",
                "-C",
                &format!(
                    "incremental={}",
                    ws.join(target).join("debug/incremental").display()
                ),
                "--out-dir",
                out.to_str().unwrap(),
            ]
            .iter()
            .map(OsString::from)
            .collect();
            let key = LocalKey {
                root: cache.clone(),
                salt: vec![],
                cwd: Some(ws.clone()),
                portable: false,
            };
            let p = depcache::plan_with(&rustc, &args, &[], Some(key)).unwrap();
            (p, args)
        };
        let (p1, args) = build("t1");
        let mut err = Vec::new();
        assert!(p1.restore(&mut err).is_none());
        let start = paths::now();
        let st = std::process::Command::new(&rustc)
            .args(&args)
            .current_dir(&ws)
            .status()
            .unwrap();
        assert!(st.success());
        assert!(stage_with(&p1, start, 1.5, &[b"warning: x\n".to_vec()], true, false).is_some());

        let (p2, _) = build("t2");
        assert_eq!(
            p1.base, p2.base,
            "base key must not depend on the target dir"
        );
        let hit = restore(&p2, &mut err).expect("hit in a second target dir");
        assert_eq!(hit.saved_secs, 1.5);
        assert_eq!(String::from_utf8_lossy(&err), "warning: x\n");
        let d = std::fs::read_to_string(ws.join("t2/debug/deps/w-0123456789abcdef.d")).unwrap();
        // Paths as cargo wrote them: `/` inside the target dir on every
        // platform, the native separator in the workspace prefix.
        let norm = d.replace('\\', "/");
        let ws_norm = ws.display().to_string().replace('\\', "/");
        assert!(norm.contains(&format!("{ws_norm}/t2/debug/deps")), "{d}");
        assert!(!norm.contains("/t1/"), "{d}");
        assert!(
            ws.join("t2/debug/deps/libw-0123456789abcdef.rlib")
                .is_file()
        );

        std::fs::write(ws.join("src/lib.rs"), "pub fn g() {}").unwrap();
        let (p3, _) = build("t3");
        assert!(
            p3.restore(&mut Vec::new()).is_none(),
            "changed source must miss"
        );
        // Revert: the first result is valid again.
        std::fs::write(ws.join("src/lib.rs"), "pub fn f() {}").unwrap();
        assert!(p3.restore(&mut Vec::new()).is_some());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn portable_local_unit_round_trip_across_worktrees() {
        // Cargo runs rustc in the canonical workspace path. macOS reaches its
        // temp dir through a symlink (/var -> /private/var), where the
        // workspace remap would not cover the path rustc itself reports.
        let tmp = std::env::temp_dir();
        let base = std::fs::canonicalize(&tmp).unwrap_or(tmp).join(format!(
            "justrust-localcache-portable-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let ws1 = base.join("wt1");
        let ws2 = base.join("wt2");
        let cache = base.join("cache");
        for ws in [&ws1, &ws2] {
            std::fs::create_dir_all(ws.join("src")).unwrap();
            std::fs::write(ws.join("src/lib.rs"), "pub fn f() -> u32 { 42 }").unwrap();
        }
        let rustc = paths::find_on_path("rustc", Path::new("/nonexistent")).unwrap();
        let make_plan = |ws: &Path| {
            let out = ws.join("target/debug/deps");
            std::fs::create_dir_all(&out).unwrap();
            let args: Vec<OsString> = [
                "--crate-name",
                "w",
                "--edition=2021",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "-C",
                "extra-filename=-0123456789abcdef",
                "--out-dir",
                out.to_str().unwrap(),
            ]
            .iter()
            .map(OsString::from)
            .collect();
            let key = LocalKey {
                root: cache.clone(),
                salt: vec![],
                cwd: Some(ws.to_path_buf()),
                portable: true,
            };
            let p = depcache::plan_with(&rustc, &args, &[], Some(key)).unwrap();
            (p, args)
        };
        let (p1, args1) = make_plan(&ws1);
        let (p2, _) = make_plan(&ws2);
        assert_eq!(
            p1.base, p2.base,
            "portable base key must match across different worktree paths"
        );
        let start = paths::now();
        let st = std::process::Command::new(&rustc)
            .args(&args1)
            .args(&p1.extra_args)
            .current_dir(&ws1)
            .status()
            .unwrap();
        assert!(st.success());
        let refused = std::cell::RefCell::new(None);
        let staged = stage_commit(&p1, start, 2.5, &[], false, &|dir| {
            let done = finish_why(dir);
            *refused.borrow_mut() = done.err();
            done.is_ok()
        });
        assert!(staged.is_some(), "stage refused: {:?}", refused.borrow());

        let mut err = Vec::new();
        let hit = restore(&p2, &mut err).expect("portable localcache hit in second worktree");
        assert_eq!(hit.saved_secs, 2.5);
        assert!(
            ws2.join("target/debug/deps/libw-0123456789abcdef.rlib")
                .is_file()
        );
        let d =
            std::fs::read_to_string(ws2.join("target/debug/deps/w-0123456789abcdef.d")).unwrap();
        assert!(!d.contains("wt1"), "denormed .d must not leak wt1: {d}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A source edited while rustc runs (an editor save, or a hosted sync
    /// push landing mid-build) must not be stored: its post-compile hash
    /// would pair the new content with outputs built from the old content,
    /// and every later build of the new content would restore stale code.
    #[test]
    fn source_changed_during_compile_is_not_stored() {
        let base =
            std::env::temp_dir().join(format!("justrust-localcache-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn old() {}").unwrap();
        let rustc = paths::find_on_path("rustc", Path::new("/nonexistent")).unwrap();
        let out = ws.join("t/debug/deps");
        std::fs::create_dir_all(&out).unwrap();
        let args: Vec<OsString> = [
            "--crate-name",
            "w",
            "--edition=2021",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-0123456789abcdef",
            "--out-dir",
            out.to_str().unwrap(),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let key = LocalKey {
            root: base.join("cache"),
            salt: vec![],
            cwd: Some(ws.clone()),
            portable: false,
        };
        let plan = depcache::plan_with(&rustc, &args, &[], Some(key)).unwrap();
        let start = paths::now();
        let st = std::process::Command::new(&rustc)
            .args(&args)
            .current_dir(&ws)
            .status()
            .unwrap();
        assert!(st.success());
        // The edit lands after rustc read the file but before staging.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(ws.join("src/lib.rs"), "pub fn new() {}").unwrap();
        assert!(
            stage_with(&plan, start, 1.0, &[], true, false).is_none(),
            "must refuse to store outputs whose inputs changed mid-compile"
        );
        #[cfg(unix)]
        {
            // Same inode and size. A checkout or sync can also move mtime
            // backwards without undoing the edit rustc did not see.
            std::fs::File::options()
                .write(true)
                .open(ws.join("src/lib.rs"))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000))
                .unwrap();
            assert!(
                stage_with(&plan, start, 1.0, &[], true, false).is_none(),
                "backdating mtime cannot certify pre-edit output"
            );
        }
        assert!(
            plan.restore(&mut Vec::new()).is_none(),
            "new content must not restore the old build"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn stage_recovers_from_read_only_staging_dir() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "justrust-localcache-ro-stage-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let profile = ws.join("target/debug");
        let out_dir = profile.join("deps");
        let src = ws.join("src/lib.rs");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(&src, "pub fn answer() -> u32 { 42 }").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&src)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000)),
            )
            .unwrap();
        std::fs::write(
            out_dir.join("fixture-123.d"),
            format!("fixture: {}\n", src.display()),
        )
        .unwrap();
        std::fs::write(out_dir.join("libfixture-123.rmeta"), b"compiled metadata").unwrap();

        let cache = base.join("cache");
        let stage_dir = cache.join("s");
        std::fs::create_dir_all(&stage_dir).unwrap();
        std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let plan = Plan {
            base: "base-key".into(),
            out_dir,
            extra: "-123".into(),
            crate_name: "fixture".into(),
            cwd: ws.clone(),
            norm: depcache::Norm::with_cargo_home(&profile, &ws.join("cargo-home")).unwrap(),
            root: cache.clone(),
            extra_args: vec![],
            unkeyed_env: vec![],
        };
        let staged = stage_with(&plan, paths::now() + 0.1, 0.25, &[], true, false);
        assert!(
            staged.is_some(),
            "stage_with should repair a read-only localcache/s directory and commit"
        );
        let mode = std::fs::metadata(&stage_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o700, 0o700);
        assert!(
            plan.restore(&mut Vec::new()).is_some(),
            "repaired cache should restore the committed output"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
