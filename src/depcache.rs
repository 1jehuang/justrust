//! Shared, content-addressed cache for non-local (registry and git) rustc units.
//!
//! Fresh checkouts, scratch copies, build slots, and new target directories all
//! recompile the same dependencies from zero. sccache does not help here: its
//! key includes absolute target-dir paths (`-L dependency=`, `OUT_DIR`,
//! `CARGO_TARGET_DIR`), so two target dirs never share an entry (measured: 0 of
//! 86 hits, see FINDINGS.md). This cache normalizes the profile dir instead.
//!
//! ```text
//! ~/.justrust/cache/depcache/
//!   m/<base-key>.jsonl     one entry per known input set: source hashes, env, result
//!   o/<result-key>/        the unit's outputs (.rlib .rmeta .d .so, build-script exe)
//!   o/<result-key>/meta.json   file list with hashes, replayed stderr, compile time
//! ```
//!
//! Key, in two levels (like ccache's direct mode):
//! - base key: rustc `-vV`, cwd, every argument with the profile dir
//!   (`<target>/debug`) and target dir replaced by placeholders, the content
//!   hash of every `--extern` artifact, of the linker, and of native library
//!   dirs inside the target dir, plus the `CARGO_*`/`RUSTC_*`/`OUT_DIR` env.
//! - result key: base key plus the content of every source file in the unit's
//!   dep-info (including generated files in `OUT_DIR`) and every env var it
//!   tracked (`env!`, `option_env!`).
//!
//! Externs are keyed by content, not by name, so a dependency rebuilt with
//! different bytes can never be paired with a dependent compiled against the
//! old one. Content hashes of large artifacts are memoized in a
//! `user.justrust.h` xattr validated by inode, size, and mtime.
//!
//! On a hit the outputs are reflinked into the out dir (fresh mtimes, like a
//! real compile), `.d` files are rewritten for the new profile dir, and the
//! recorded stderr (artifact notifications, diagnostics) is replayed so cargo
//! pipelining works as usual.
//!
//! Rules: only non-local, non-incremental units emitting dep-info/metadata/link
//! into `--out-dir`. Only successful compiles are stored. Every error means
//! "compile normally". Disable with `JUSTRUST_DEPCACHE=0`.
//!
//! Size cap and LRU eviction live in `depcache_gc.rs` (`justrust cache`).
//!
//! Embedded target paths: a unit is only stored if every occurrence of the
//! target dir in its outputs is the path of one of its own (content-hashed)
//! input files, i.e. `OUT_DIR` sources pulled in with `include!`. Outputs that
//! carry a target path as data (`env!("OUT_DIR")` read at runtime) are never
//! cached. The remaining, accepted difference from a real compile: panic
//! locations, debug line tables, and diagnostics in such `OUT_DIR` code name
//! the target dir of the build that first produced them (same file content).
//! Measured in FINDINGS.md section 8b.

use crate::paths;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
#[cfg(unix)]
use std::ffi::CString;
use std::ffi::OsString;
use std::hash::Hasher;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Bump to invalidate every entry when the key scheme changes.
/// 3: `--extern` keyed by crate metadata only, `CARGO_HOME` not keyed, and
/// the C library checked for compatibility at restore instead of keyed.
/// 4: `CARGO_TARGET_DIR` not keyed.
/// 5: dependency units compile with the target dir remapped.
/// 6: dependency units compile with the cargo home remapped too, so keys
/// match across users whose cargo homes live at different paths.
/// 7: a symlinked registry/git dir's resolved path is normalized like the
/// cargo home (rustc's cwd is the resolved source dir).
/// 8: the same remapping set on every machine (rustc folds matching
/// remappings into the SVH), and registry build scripts compile C with
/// `-ffile-prefix-map` for the cargo home and target dir.
/// 2: the cargo home is a placeholder (portable across machines), and
/// proc macros and bins key the C library they link against.
const SCHEME: &str = "justrust-depcache-8";
const PROFILE_TOKEN: &str = "@@JUSTRUST_PROFILE_DIR@@";
const TARGET_TOKEN: &str = "@@JUSTRUST_TARGET_DIR@@";
/// The cargo home (registry sources, git checkouts), so keys and manifest
/// lines are the same on every machine and can be shared remotely.
const CARGO_HOME_TOKEN: &str = "@@JUSTRUST_CARGO_HOME@@";
const WORKSPACE_TOKEN: &str = "@@JUSTRUST_WORKSPACE_DIR@@";
const REMAPPED_WORKSPACE: &str = "/jr-ws";
const XATTR: &str = "user.justrust.h";
/// Memoized `extern_hash`, same `<stamp>|<hash>` format. Version 3 also
/// invalidates metadata-only archive keys: bundled native objects participate
/// in dependent codegen and linking even when `lib.rmeta` is unchanged.
const XATTR_META: &str = "user.justrust.m3";

pub fn enabled() -> bool {
    !matches!(
        std::env::var("JUSTRUST_DEPCACHE").as_deref(),
        Ok("0") | Ok("off") | Ok("false") | Ok("no")
    )
}

pub fn cache_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("JUSTRUST_DEPCACHE_DIR") {
        return Some(PathBuf::from(d));
    }
    paths::cache_root().map(|c| c.join("depcache"))
}

/// 128-bit content hash from two independently keyed SipHash-2-4 streams.
/// The algorithm is fixed (unlike `DefaultHasher`), so keys are stable
/// across justrust builds.
pub(crate) struct H128(
    #[allow(deprecated)] std::hash::SipHasher,
    #[allow(deprecated)] std::hash::SipHasher,
);

/// Byte sink for cache-key fields. `H128` hashes; proofs collect bytes.
pub(crate) trait FieldSink {
    fn len_prefix(&mut self, n: u64);
    fn raw(&mut self, b: &[u8]);
    /// Length-prefixed, so ("ab","c") and ("a","bc") differ.
    fn field(&mut self, b: &[u8]) {
        self.len_prefix(b.len() as u64);
        self.raw(b);
    }
}

impl FieldSink for H128 {
    fn len_prefix(&mut self, n: u64) {
        self.0.write_u64(n);
        self.1.write_u64(n);
    }
    fn raw(&mut self, b: &[u8]) {
        H128::raw(self, b)
    }
}

impl H128 {
    #[allow(deprecated)]
    pub(crate) fn new() -> H128 {
        H128(
            std::hash::SipHasher::new_with_keys(0x6a75_7374, 0x7275_7374),
            std::hash::SipHasher::new_with_keys(0x6465_7063, 0x6163_6865),
        )
    }
    /// Length-prefixed, so ("ab","c") and ("a","bc") differ.
    pub(crate) fn field(&mut self, b: &[u8]) {
        FieldSink::field(self, b)
    }
    pub(crate) fn raw(&mut self, b: &[u8]) {
        self.0.write(b);
        self.1.write(b);
    }
    pub(crate) fn hex(&self) -> String {
        format!("{:016x}{:016x}", self.0.finish(), self.1.finish())
    }
}

/// `CARGO_HOME`, else `~/.cargo`.
pub(crate) fn cargo_home() -> PathBuf {
    std::env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")))
        .unwrap_or_default()
}

/// Maps the build's profile and target dirs, and the cargo home, to
/// placeholders and back.
#[derive(Debug, Clone)]
pub struct Norm {
    pub(crate) profile: String,
    pub(crate) target: String,
    /// The profile is under `<target>/<triple>` rather than `<target>`.
    pub(crate) split_target: bool,
    pub(crate) cargo: Option<String>,
    pub(crate) workspace: Option<String>,
    /// Resolved paths of a symlinked `registry` or `git` dir in the cargo
    /// home, with their placeholder. rustc runs in the resolved source
    /// dir, so paths reach the key through both spellings.
    aliases: Vec<(String, String)>,
}

impl Norm {
    pub fn new(profile_dir: &Path) -> Option<Norm> {
        Norm::with_cargo_home(profile_dir, &cargo_home())
    }
    pub fn with_cargo_home(profile_dir: &Path, cargo_home: &Path) -> Option<Norm> {
        Self::with_root(profile_dir, profile_dir.parent()?, cargo_home)
    }

    /// With an explicit target (even the host triple), Cargo puts target units
    /// in `<root>/<triple>/<profile>` but host tools in `<root>/<profile>`.
    /// Using `<root>/<triple>` as the cache's target left the host -L path in
    /// every rustc key and the loader path in build-script keys. Require both
    /// the exact triple and evidence of the sibling host profile: a custom
    /// target directory may itself be named after a triple. Keep the full
    /// profile for dep-info and use the common root for remaps and leak checks.
    pub(crate) fn cargo_layout(
        profile: &Path,
        triple: Option<&str>,
        has_host_profile: impl FnOnce(&Path) -> bool,
    ) -> Option<Self> {
        let parent = profile.parent()?;
        if let Some(triple) = triple
            && parent.file_name()?.to_str()? == triple
            && !triple.ends_with(".json")
            && let Some(root) = parent.parent()
            && root.file_name().is_some()
            && has_host_profile(&root.join(profile.file_name()?))
        {
            return Self::with_root(profile, root, &cargo_home());
        }
        Self::new(profile)
    }

    fn for_rustc(out_dir: &Path, triple: Option<&str>, args: &[String]) -> Option<Self> {
        let profile = profile_dir(out_dir)?;
        // Cargo's host_deps(unit) uses the same suffix in both the classic
        // (`deps`) and per-unit (`build/<pkg>/<hash>/out`) layouts.
        let suffix = out_dir.strip_prefix(&profile).ok()?;
        Self::cargo_layout(&profile, triple, |host| {
            let search = format!("dependency={}", host.join(suffix).display());
            args.windows(2).any(|a| a[0] == "-L" && a[1] == search)
                || args.iter().any(|a| a.strip_prefix("-L") == Some(&search))
        })
    }

    fn with_root(profile_dir: &Path, target_dir: &Path, cargo_home: &Path) -> Option<Norm> {
        let profile = profile_dir.to_str()?.trim_end_matches('/').to_owned();
        let target = target_dir.to_str()?.to_owned();
        if profile.len() < 2 || target.len() < 2 {
            return None;
        }
        let cargo = cargo_home
            .to_str()
            .map(|c| c.trim_end_matches('/').to_owned())
            // A target dir inside the cargo home would be rewritten twice.
            .filter(|c| c.len() >= 2 && !target.starts_with(c.as_str()));
        let aliases = cargo
            .iter()
            .flat_map(|c| ["registry", "git"].map(|sub| (c, sub)))
            .filter_map(|(c, sub)| {
                let p = Path::new(c).join(sub);
                let real = p.canonicalize().ok()?;
                let r = real.to_str()?.to_owned();
                (real != p && r.len() >= 2 && !target.starts_with(&r))
                    .then(|| (r, format!("{CARGO_HOME_TOKEN}/{sub}")))
            })
            .collect();
        Some(Norm {
            profile,
            target,
            split_target: profile_dir.parent()? != target_dir,
            cargo,
            workspace: None,
            aliases,
        })
    }
    pub fn norm_without_workspace(&self, s: &str) -> String {
        let mut s = if s.contains(&self.target) {
            let s = s.replace(&self.profile, PROFILE_TOKEN);
            if self.split_target {
                // Do not turn e.g. /work/target-sdk into a portable path just
                // because we now recognize /work/target as the shared root.
                replace_target_root(&s, &self.target)
            } else {
                s.replace(&self.target, TARGET_TOKEN)
            }
        } else {
            s.to_owned()
        };
        // Resolved aliases first: they may live under the cargo home path.
        for (real, token) in &self.aliases {
            if s.contains(real.as_str()) {
                s = s.replace(real.as_str(), token);
            }
        }
        if let Some(c) = &self.cargo
            && s.contains(c.as_str())
        {
            s = s.replace(c.as_str(), CARGO_HOME_TOKEN);
        }
        s
    }
    pub fn norm(&self, s: &str) -> String {
        let mut s = self.norm_without_workspace(s);
        if let Some(ws) = &self.workspace
            && s.contains(ws.as_str())
        {
            s = s.replace(ws.as_str(), WORKSPACE_TOKEN);
        }
        s
    }
    pub fn denorm(&self, s: &str) -> String {
        let mut s = s
            .replace(PROFILE_TOKEN, &self.profile)
            .replace(TARGET_TOKEN, &self.target);
        if let Some(c) = &self.cargo {
            s = s.replace(CARGO_HOME_TOKEN, c);
        }
        if let Some(ws) = &self.workspace {
            s = s.replace(WORKSPACE_TOKEN, ws);
        }
        s
    }
}

/// The common root occurs in search paths, loader path lists, and compiler
/// prefix maps (`-ffile-prefix-map=<root>=...`). Keep lookalike names literal.
fn replace_target_root(s: &str, root: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut start = 0;
    for (i, _) in s.match_indices(root) {
        let end = i + root.len();
        if let Some(&next) = s.as_bytes().get(end)
            && !matches!(next, b'/' | b'=' | b':')
            && !(cfg!(windows) && matches!(next, b'\\' | b';'))
        {
            continue;
        }
        result.push_str(&s[start..i]);
        result.push_str(TARGET_TOKEN);
        start = end;
    }
    result.push_str(&s[start..]);
    result
}

/// Profile dir for a rustc `--out-dir`:
/// - classic layout: `<P>/deps`, or `<P>/build/<pkg>-<hash>` (build scripts);
/// - new build-dir layout (cargo nightly, `-Zbuild-dir-new-layout`, default in
///   the pinned toolchains): `<P>/build/<pkg>/<hash>/out` for every unit,
///   libraries and build scripts alike.
pub fn profile_dir(out_dir: &Path) -> Option<PathBuf> {
    if out_dir.file_name()? == "deps" {
        return Some(out_dir.parent()?.to_path_buf());
    }
    let parent = out_dir.parent()?;
    if parent.file_name()? == "build" {
        return Some(parent.parent()?.to_path_buf());
    }
    if out_dir.file_name()? == "out" {
        let build = parent.parent()?.parent()?;
        if build.file_name()? == "build" && is_unit_hash(parent.file_name()?.to_str()?) {
            return Some(build.parent()?.to_path_buf());
        }
    }
    None
}

/// Cargo's 16-hex-digit unit hash (`-C extra-filename=-<hash>`).
fn is_unit_hash(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Profile dir for a build script's `OUT_DIR`: `<P>/build/<pkg>-<hash>/out`
/// (classic) or `<P>/build/<pkg>/<hash>/out` (new build-dir layout).
pub fn build_script_profile_dir(out_dir: &Path) -> Option<PathBuf> {
    if out_dir.file_name()? != "out" {
        return None;
    }
    let unit = out_dir.parent()?;
    let up = unit.parent()?;
    if up.file_name()? == "build" {
        return Some(up.parent()?.to_path_buf());
    }
    let build = up.parent()?;
    if build.file_name()? == "build" && is_unit_hash(unit.file_name()?.to_str()?) {
        return Some(build.parent()?.to_path_buf());
    }
    None
}

/// What the cache needs to know about one rustc invocation.
#[derive(Debug, Clone)]
pub struct Plan {
    pub base: String,
    pub out_dir: PathBuf,
    pub extra: String,
    pub crate_name: String,
    pub cwd: PathBuf,
    pub norm: Norm,
    pub(crate) root: PathBuf,
    /// Extra rustc arguments the unit must be compiled with when it misses
    /// (keyed): the target dir remapped to a fixed path, so outputs of
    /// crates that `include!` generated `OUT_DIR` files are the same in
    /// every target dir and on every machine.
    pub extra_args: Vec<String>,
    /// Workspace-valued `[env]` variables left out of a dependency's key
    /// (`workspace_config_env`), with this build's values.
    pub(crate) unkeyed_env: Vec<(String, String)>,
}

/// Fixed path the target dir is remapped to in dependency outputs.
pub const REMAPPED_TARGET: &str = "/justrust-target";
/// Fixed path the cargo home (registry sources, git checkouts) is remapped
/// to in dependency outputs. Registry sources are written into crate
/// metadata by absolute path, so without it every crate with a dependency
/// gets a different key for each user (`/home/alice/.cargo` vs
/// `/home/bob/.cargo`): measured 32 of 56 justrust keys equal, FINDINGS 30.
/// Same trade as cargo's `trim-paths`: panic locations and debug line
/// tables of dependencies name this path instead of the local one.
pub const REMAPPED_CARGO_HOME: &str = "/justrust-cargo-home";

/// Parsed eligibility: `None` means "not cacheable, compile normally".
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Shape {
    pub(crate) out_dir: String,
    target: Option<String>,
    pub(crate) extra: String,
    pub(crate) crate_name: String,
}

#[cfg(test)]
fn shape(args: &[String]) -> Option<Shape> {
    shape_with(args, false)
}

/// `shape`, optionally accepting `-C incremental=...` (local crates: the
/// incremental dir is only read and written by rustc, never an output the
/// cache restores).
pub(crate) fn shape_with(args: &[String], allow_incremental: bool) -> Option<Shape> {
    // rustc expands every top-level @file (including @shell:...) before
    // option parsing. Its unkeyed contents can hide host-dependent codegen.
    // Do not expand or rewrite it here: let the real compiler handle it.
    if args.iter().any(|a| a.starts_with('@')) {
        return None;
    }
    let mut s = Shape::default();
    let mut emit: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next = args.get(i + 1).map(String::as_str);
        let mut codegen = |v: &str| -> Option<()> {
            // rustc resolves `native` to the host's CPU AND detected features,
            // but our portable key only hashes the literal argument. Neither
            // dependency nor local plans may reuse it, even if overridden
            // later. rustc accepts underscores as well as hyphens in -C names.
            if matches!(v, "target-cpu=native" | "target_cpu=native") {
                return None;
            }
            if let Some(e) = v.strip_prefix("extra-filename=") {
                s.extra = e.to_owned();
            }
            if (v.starts_with("incremental") && !allow_incremental) || v.starts_with("save-temps") {
                return None;
            }
            Some(())
        };
        match a {
            "-o" | "--print" | "-" => return None,
            "--out-dir" => {
                s.out_dir = next?.to_owned();
                i += 1;
            }
            "--target" => {
                s.target = Some(next?.to_owned());
                i += 1;
            }
            "--crate-name" => {
                s.crate_name = next?.to_owned();
                i += 1;
            }
            "--crate-type" => {
                if !matches!(next?, "lib" | "rlib" | "proc-macro" | "bin") {
                    return None;
                }
                i += 1;
            }
            "--emit" => {
                emit = Some(next?.to_owned());
                i += 1;
            }
            "-C" | "--codegen" => {
                codegen(next?)?;
                i += 1;
            }
            _ => {
                if let Some(v) = a.strip_prefix("--emit=") {
                    emit = Some(v.to_owned());
                } else if let Some(v) = a.strip_prefix("--crate-type=") {
                    if !matches!(v, "lib" | "rlib" | "proc-macro" | "bin") {
                        return None;
                    }
                } else if let Some(v) = a.strip_prefix("--out-dir=") {
                    s.out_dir = v.to_owned();
                } else if let Some(v) = a.strip_prefix("--target=") {
                    s.target = Some(v.to_owned());
                } else if a.starts_with("--print") || a.starts_with("-o") && a.len() > 2 {
                    return None;
                } else if let Some(v) = a.strip_prefix("-C") {
                    codegen(v)?;
                } else if let Some(v) = a.strip_prefix("--codegen=") {
                    codegen(v)?;
                }
            }
        }
        i += 1;
    }
    let emit = emit?;
    if !emit.split(',').all(|e| {
        matches!(e, "dep-info" | "metadata" | "link") // `kind=path` is not cacheable
    }) || !emit.split(',').any(|e| e == "dep-info")
    {
        return None;
    }
    if s.out_dir.is_empty() || s.crate_name.is_empty() {
        return None;
    }
    // Outputs are found by their `-C extra-filename` suffix. The new layout
    // compiles build scripts without one, but gives every unit its own out
    // dir, so there the whole dir is the unit's.
    if s.extra.len() < 2 && !(s.extra.is_empty() && is_unit_out_dir(Path::new(&s.out_dir))) {
        return None;
    }
    Some(s)
}

/// `<P>/build/<pkg>/<hash>/out`: a per-unit out dir of the new layout.
pub(crate) fn is_unit_out_dir(out_dir: &Path) -> bool {
    out_dir.file_name().is_some_and(|n| n == "out")
        && out_dir
            .parent()
            .and_then(|u| u.file_name())
            .and_then(|u| u.to_str())
            .is_some_and(is_unit_hash)
        && profile_dir(out_dir).is_some()
}

/// Report inherited key names that can distinguish a unit from producers with
/// a different environment. Presence alone does not establish why it missed.
/// Only dependency units report it, so the names follow their key.
pub(crate) fn user_keyed_env(env: &[(String, String)]) -> Vec<String> {
    let mut v: Vec<String> = env
        .iter()
        .map(|(k, _)| k.as_str())
        .filter(|k| dep_keyed_env(k) && !cargo_sets(k))
        .map(str::to_owned)
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Variables cargo sets for every rustc it runs (or justrust itself sets
/// identically everywhere), so they never distinguish machines.
fn cargo_sets(k: &str) -> bool {
    k.starts_with("CARGO_PKG_")
        || k.starts_with("CARGO_CFG_")
        || matches!(
            k,
            "CARGO"
                | "CARGO_CRATE_NAME"
                | "CARGO_RUSTC_CURRENT_DIR"
                | "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_MANIFEST_LINKS"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_BIN_NAME"
                | "CARGO_ENCODED_RUSTFLAGS"
                | "CARGO_RESOLVER_FEATURE_UNIFICATION"
                | "CARGO_UNSTABLE_FEATURE_UNIFICATION"
                | "CARGO_SBOM_PATH"
                | "OUT_DIR"
                | "RUSTC"
                | "RUSTC_BOOTSTRAP"
                | "RUSTC_WRAPPER"
                | "RUSTC_WORKSPACE_WRAPPER"
                | "RUSTC_LINKER"
        )
}

/// Env vars that are part of the base key. `CARGO_MAKEFLAGS` carries
/// jobserver fds, which differ every run.
pub(crate) fn keyed_env(name: &str) -> bool {
    // CARGO_HOME and the target dir: their values are always placeholders,
    // but they reach rustc only when the user (or a build slot) set them, so
    // keying them would split builds that set them from builds that do not.
    if matches!(
        name,
        "CARGO_MAKEFLAGS"
            // Parallelism only. The hosted agent sets it to the machine's
            // core count, which put every hosted key out of reach of the
            // prebuilt store and of every other machine (FINDINGS 65).
            | "CARGO_BUILD_JOBS"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "CARGO_TERM_VERBOSE"
            | "CARGO_HOME"
            | "CARGO_TARGET_DIR"
            | "CARGO_BUILD_TARGET_DIR"
    ) || name.starts_with("CARGO_TERM_")
        || cargo_config_env(name)
    {
        return false;
    }
    name.starts_with("CARGO_")
        || name.starts_with("RUSTC_")
        || matches!(
            name,
            "OUT_DIR"
                | "SOURCE_DATE_EPOCH"
                | "LIBRARY_PATH"
                | "SDKROOT"
                | "RUST_TARGET_PATH"
                | "MACOSX_DEPLOYMENT_TARGET"
        )
}

/// Variables a project's `[env]` configuration points at its own checkout
/// (`NAME = { value = "", relative = true }`): the `CARGO_WORKSPACE_DIR`
/// idiom, and `CARGO_RUSTC_CURRENT_DIR` as Cargo's own repository and rustc's
/// bootstrap set it. Cargo passes `[env]` to every rustc it runs, so keying
/// them gave every registry dependency a new key in each checkout: 755 units
/// and 334s of dependency compiles in 24h of hosted runs (2026-11-25), 29% of
/// all dependency miss time, had `depcache_why` name `CARGO_RUSTC_CURRENT_DIR`.
/// A dependency that reads one through `env!`/`option_env!` has it in
/// dep-info, and restore checks that value (`Entry::env`). One that carries
/// the path without declaring it is not stored (`Plan::store`).
pub(crate) fn workspace_config_env(name: &str) -> bool {
    matches!(name, "CARGO_RUSTC_CURRENT_DIR" | "CARGO_WORKSPACE_DIR")
}

/// Env vars in a dependency unit's base key. Local units key the
/// workspace-valued ones too (as a placeholder when portable): their macros
/// do read them.
pub(crate) fn dep_keyed_env(name: &str) -> bool {
    keyed_env(name) && !workspace_config_env(name)
}

/// Cargo configuration in the environment (`CARGO_PROFILE_*`,
/// `CARGO_TARGET_*`, `CARGO_BUILD_*`, `CARGO_INCREMENTAL`, cargo-zigbuild's
/// own variables, ...). Cargo consumes these and passes their effect to
/// rustc as arguments, which are keyed. rustc only inherits them because
/// it inherits the whole environment. Keying them split every dependency's
/// key on whichever agent or tool happened to export one: 2151 repeat
/// hosted misses on `CARGO_BUILD_RUSTC_WRAPPER`, ~1500 on
/// `CARGO_INCREMENTAL`/`CARGO_PROFILE_*`, ~1100 on `CARGO_ZIGBUILD_*`
/// (hosted runs, 2026-10-20 to 2026-11-08). A crate that reads one through `env!`/`option_env!` still
/// gets it in dep-info, and restore checks those values (`Entry::env`).
pub(crate) fn cargo_config_env(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "CARGO_BUILD_",
        "CARGO_PROFILE_",
        "CARGO_TARGET_",
        "CARGO_ZIGBUILD_",
        "CARGO_UNSTABLE_",
        "CARGO_NET_",
        "CARGO_HTTP_",
        "CARGO_REGISTRY_",
        "CARGO_REGISTRIES_",
        "CARGO_SOURCE_",
        "CARGO_ALIAS_",
        "CARGO_INSTALL_",
        "CARGO_CACHE_",
        "CARGO_FUTURE_INCOMPAT_",
        // `resolver.feature-unification`: its effect reaches rustc only as
        // `--cfg feature=...` arguments, which are keyed. Keying the variable
        // split identical dependency keys between workspace-unified and
        // ordinary builds: 69.6 min of repeat misses in 2 days (2026-11-18).
        "CARGO_RESOLVER_",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
        || matches!(
            name,
            "CARGO_INCREMENTAL" | "CARGO_LOG" | "CARGO_TARGET_APPLIES_TO_HOST"
        )
}

/// The host's glibc version as (major, minor), `None` on other C libraries.
fn host_glibc() -> Option<(u32, u32)> {
    static V: std::sync::OnceLock<Option<(u32, u32)>> = std::sync::OnceLock::new();
    *V.get_or_init(detect_host_glibc)
}

fn detect_host_glibc() -> Option<(u32, u32)> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: returns a pointer to a static NUL-terminated string.
        let p = unsafe { libc::gnu_get_libc_version() };
        if !p.is_null() {
            // SAFETY: non-null static C string.
            let v = unsafe { std::ffi::CStr::from_ptr(p) };
            return parse_glibc(&v.to_string_lossy());
        }
    }
    // A static (musl) justrust on a glibc host: ask the host's glibc.
    if libc_family() != "glibc" {
        return None;
    }
    let out = std::process::Command::new("getconf")
        .arg("GNU_LIBC_VERSION")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    // "glibc 2.39"
    let s = String::from_utf8_lossy(&out.stdout);
    parse_glibc(s.split_whitespace().nth(1)?)
}

/// `2.39` (or `2.39.9000`) as (2, 39).
fn parse_glibc(v: &str) -> Option<(u32, u32)> {
    let mut it = v.split('.');
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// C library family of the host, which is what rustc and the proc macros it
/// loads link against: part of the key for dynamically linked outputs (a
/// musl host cannot load a glibc proc macro at any version). Detected at
/// runtime, not from justrust's own build target: the release binary is a
/// static musl build, so `cfg!(target_env)` said "musl" on every glibc host
/// and its proc-macro keys (and every crate depending on one) never matched
/// a glibc-built justrust's.
fn libc_family() -> &'static str {
    static FAMILY: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    FAMILY.get_or_init(detect_libc_family)
}

fn detect_libc_family() -> &'static str {
    if cfg!(target_os = "macos") {
        return "darwin";
    }
    // Proc macros are DLLs built against rustc's own C runtime.
    if cfg!(all(windows, target_env = "msvc")) {
        return "msvc";
    }
    if cfg!(windows) {
        return "mingw";
    }
    if cfg!(target_env = "gnu") {
        return "glibc";
    }
    // The dynamic loader the host's programs use names the C library.
    let dirs = ["/lib", "/lib64", "/usr/lib", "/usr/lib64"];
    let mut glibc = false;
    let mut musl = false;
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        for e in rd.flatten() {
            let n = e.file_name();
            let n = n.to_string_lossy();
            glibc |= n.starts_with("ld-linux");
            musl |= n.starts_with("ld-musl");
        }
    }
    match (glibc, musl) {
        (true, _) => "glibc",
        (false, true) => "musl",
        _ if cfg!(target_env = "musl") => "musl",
        _ => "other",
    }
}

/// Newest `GLIBC_x.y` symbol version a dynamically linked ELF file
/// requires. `Some((0, 0))` when it needs none (not ELF, static), `None`
/// if an ELF file cannot be parsed. Only the dynamic string table is
/// scanned: version names live there, and only when referenced, while the
/// same bytes in ordinary data (`.rodata`) mean nothing.
pub(crate) fn needed_glibc(path: &Path) -> Option<(u32, u32)> {
    let mut head = [0u8; 4];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(path).ok()?;
        if f.read_exact(&mut head).is_err() || &head != b"\x7fELF" {
            return Some((0, 0));
        }
    }
    let Some(b) = elf_section(path, ".dynstr") else {
        return Some((0, 0));
    };
    let mut best = (0, 0);
    let pat = b"GLIBC_";
    let mut i = 0;
    while let Some(off) = b[i..].windows(pat.len()).position(|w| w == pat) {
        let start = i + off + pat.len();
        let end = b[start..]
            .iter()
            .position(|c| !(c.is_ascii_digit() || *c == b'.'))
            .map_or(b.len(), |n| start + n);
        if let Some(v) = std::str::from_utf8(&b[start..end])
            .ok()
            .and_then(parse_glibc)
        {
            best = best.max(v);
        }
        i = end.max(start);
    }
    Some(best)
}

/// `rustc -vV`, asked once per process: the shim needs it for the key, the
/// miss reason and the peer journal of the same unit.
pub(crate) fn rustc_version(real: &Path) -> Option<String> {
    // The driver uses this runtime override for both `rustc` and `release:`.
    // Neither read nor populate an identity-only memo under an override.
    if std::env::var_os("RUSTC_OVERRIDE_VERSION_STRING").is_some() {
        return rustc_version_uncached(real);
    }
    static MEMO: std::sync::Mutex<Option<(PathBuf, Option<String>)>> = std::sync::Mutex::new(None);
    let mut memo = MEMO.lock().ok()?;
    if let Some((p, v)) = memo.as_ref()
        && p == real
    {
        return v.clone();
    }
    let v = rustc_version_on_disk(real, paths::cache_root().as_deref());
    *memo = Some((real.to_path_buf(), v.clone()));
    v
}

/// `rustc -vV`, remembered on disk per compiler identity. Every unit runs in
/// its own shim process, so without this each unit started a compiler just
/// to compute its key (18 ms each on the build hosts, 4 s of job time over
/// the 362 units of a Cargo check that hit the cache for all of them).
fn rustc_version_on_disk(real: &Path, cache_root: Option<&Path>) -> Option<String> {
    let file = cache_root.and_then(|root| rustc_identity(real).map(|id| version_file(root, &id)));
    if let Some(f) = &file
        && let Ok(v) = std::fs::read_to_string(f)
        && v.starts_with("rustc ")
        && v.ends_with('\n')
    {
        return Some(v);
    }
    let v = rustc_version_uncached(real)?;
    if let Some(f) = &file
        && v.starts_with("rustc ")
        && v.ends_with('\n')
    {
        let _ = remember_version(f, v.as_bytes());
    }
    Some(v)
}

fn version_file(root: &Path, identity: &str) -> PathBuf {
    let mut h = H128::new();
    h.field(b"rustc-vV-v1");
    h.field(identity.as_bytes());
    root.join("rustc-version").join(h.hex())
}

fn remember_version(path: &Path, bytes: &[u8]) -> Option<()> {
    // Atomic: a concurrent shim reads the whole text or nothing.
    let dir = path.parent()?;
    std::fs::create_dir_all(dir).ok()?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).ok()?;
    tmp.write_all(bytes).ok()?;
    tmp.persist(path).ok()?;
    Some(())
}

/// Cargo can query the same rustup toolchain four times before the first
/// compile in a clean target. Only reuse a quiet, successful reply from this
/// Cargo process, in this run, with the same cwd, environment and compiler.
/// That reply can prime the normal cache-key memo, never the other way round.
#[cfg(unix)]
pub(crate) fn cargo_version_probe(
    real: &Path,
    run_dir: &Path,
    cache_root: Option<&Path>,
    mut context: H128,
    query: impl FnOnce() -> std::io::Result<std::process::Output>,
) -> Option<std::process::Output> {
    use std::os::unix::process::ExitStatusExt;
    let id = rustc_identity(real)?;
    context.field(id.as_bytes());
    let file = run_dir.join(format!(".rustc-vV-{}", context.hex()));
    let valid = |s: &str| {
        s.starts_with("rustc ")
            && s.ends_with('\n')
            && s.contains("\nhost: ")
            && s.contains("\nrelease: ")
    };
    if let Ok(v) = std::fs::read_to_string(&file)
        && valid(&v)
    {
        return Some(std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: v.into_bytes(),
            stderr: Vec::new(),
        });
    }
    let out = query().ok()?;
    if out.status.success()
        && out.stderr.is_empty()
        && std::str::from_utf8(&out.stdout).is_ok_and(valid)
        && rustc_identity(real).as_deref() == Some(id.as_str())
    {
        let _ = remember_version(&file, &out.stdout);
        if let Some(root) = cache_root {
            let _ = remember_version(&version_file(root, &id), &out.stdout);
        }
    }
    Some(out)
}

/// What decides a compiler's `-vV` output without running it: the resolved
/// binary and the compiler library beside it (a toolchain's `rustc` is a
/// small launcher for `librustc_driver`), each by size and times. `None`
/// (ask the compiler every time) for a rustup proxy, whose answer depends
/// on the directory and environment, and for anything unreadable.
pub(crate) fn rustc_identity(real: &Path) -> Option<String> {
    fn stamp(p: &Path) -> Option<String> {
        let m = std::fs::metadata(p).ok()?;
        let t = |t: std::io::Result<std::time::SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
        };
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            (m.ctime(), m.ctime_nsec(), m.ino())
        };
        #[cfg(not(unix))]
        let changed = t(m.created());
        Some(format!(
            "{}|{}|{:?}|{changed:?}",
            p.display(),
            m.len(),
            t(m.modified())?
        ))
    }
    let bin = real.canonicalize().ok()?;
    // Both launchers can select different toolchains without their own
    // binaries changing (including a script wrapped by an older client).
    let name = bin.file_stem()?.to_str()?;
    if name == "rustup" || name.starts_with("justrust") {
        return None;
    }
    #[cfg(unix)]
    if crate::paths::is_rustup_proxy(&bin) {
        return None;
    }
    // A script can start any compiler: only a native binary is its own answer.
    let mut magic = [0u8; 4];
    std::io::Read::read_exact(&mut std::fs::File::open(&bin).ok()?, &mut magic).ok()?;
    if !matches!(
        &magic,
        b"\x7fELF" | b"\xcf\xfa\xed\xfe" | b"\xca\xfe\xba\xbe" | b"MZ\x90\x00"
    ) {
        return None;
    }
    let mut id = vec![stamp(&bin)?];
    for dir in ["lib", "bin"] {
        let Ok(rd) = std::fs::read_dir(bin.parent()?.parent()?.join(dir)) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("librustc_driver") || name.starts_with("rustc_driver") {
                id.push(stamp(&e.path())?);
            }
        }
    }
    id.sort();
    Some(id.join("\n"))
}

fn rustc_version_uncached(real: &Path) -> Option<String> {
    let out = std::process::Command::new(real)
        .arg("-vV")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Build the base key. `None` if the unit is not cacheable or anything fails.
pub fn plan(real: &Path, args: &[OsString], env: &[(String, String)]) -> Option<Plan> {
    plan_with(real, args, env, None)
}

/// A workspace or path crate (`localcache.rs`): its own cache root, no
/// extra rustc arguments (its compile must stay byte-for-byte what cargo
/// asked for, or incremental state and fingerprints would move), and extra
/// key fields (the package tree's content, link arguments the shim adds).
pub(crate) struct LocalKey {
    pub(crate) root: PathBuf,
    pub(crate) salt: Vec<String>,
    /// rustc's working dir, when not this process's (tests).
    pub(crate) cwd: Option<PathBuf>,
    /// Normalize workspace root out of keys and remap paths so unchanged
    /// workspace crates reuse across git worktrees and fresh checkouts.
    pub(crate) portable: bool,
}

/// `openssl-src` embeds `env!("CARGO_MANIFEST_DIR")` as the directory
/// containing the OpenSSL sources it copies at runtime. rustc path remapping
/// does not rewrite that string. Neither its rlib nor a build script linking
/// it is portable across Cargo homes. Refuse these units before lookup, not
/// just on store, since published and local caches already contain them.
/// Keep the openssl-sys library cacheable: it links the built native archive
/// (whose content participates in the key), not openssl-src's source loader.
fn nonportable_openssl_unit(crate_name: &str, env: &[(String, String)]) -> bool {
    env.iter().any(|(k, v)| {
        k == "CARGO_PKG_NAME"
            && (v == "openssl-src"
                || (v == "openssl-sys" && crate_name.starts_with("build_script_")))
    })
}

pub(crate) fn plan_with(
    real: &Path,
    args: &[OsString],
    env: &[(String, String)],
    local: Option<LocalKey>,
) -> Option<Plan> {
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let s = shape_with(&args, local.is_some())?;
    if nonportable_openssl_unit(&s.crate_name, env) {
        return None;
    }
    let cwd = match local.as_ref().and_then(|l| l.cwd.clone()) {
        Some(c) => c,
        None => std::env::current_dir().ok()?,
    };
    let out_dir = cwd.join(&s.out_dir);
    let mut norm = Norm::for_rustc(&out_dir, s.target.as_deref(), &args)?;
    if local.as_ref().is_some_and(|l| l.portable) {
        norm.workspace = cwd
            .to_str()
            .map(|c| c.trim_end_matches('/').to_owned())
            .filter(|c| c.len() >= 2);
    }
    let root = match &local {
        Some(l) => l.root.clone(),
        None => cache_dir()?,
    };

    let mut h = H128::new();
    h.field(SCHEME.as_bytes());
    if norm.split_target {
        // The remap source and TARGET_TOKEN now cover both trees. Never
        // reinterpret an old manifest, or invalidate ordinary host builds.
        h.field(b"cargo-split-target-v1");
    }
    h.field(rustc_version(real)?.as_bytes());
    h.field(norm.norm(cwd.to_str()?).as_bytes());
    #[cfg(target_os = "linux")]
    let private = local.as_ref().is_some_and(|l| !l.portable);
    #[cfg(target_os = "linux")]
    if private {
        key_args_with(&args, &norm, &cwd, &mut h, &|path| {
            local_extern_hash(path, &root)
        })?;
    } else {
        key_args(&args, &norm, &cwd, &mut h)?;
    }
    #[cfg(not(target_os = "linux"))]
    key_args(&args, &norm, &cwd, &mut h)?;
    if let Some(l) = &local {
        // Do not restore units signed after a mid-compile edit. Unix v2
        // missed writes with restored mtimes. Registry keys are unchanged.
        if cfg!(unix) {
            h.field(b"local-input-admission-v3");
        } else {
            h.field(b"local-generated-input-admission-v2");
        }
        if l.portable {
            h.field(b"local-portable-v1");
        }
        for v in &l.salt {
            h.field(norm.norm(v).as_bytes());
        }
    }
    let mut extra_args = match &local {
        Some(l) if l.portable => remap_local_args(&args, &norm),
        Some(_) => Vec::new(),
        None => remap_args(&args, &norm),
    };
    // macOS: ld64 writes a dylib's output path, inside this target dir,
    // into its LC_ID_DYLIB install name, and the store then (rightly)
    // refuses it as carrying the target dir. rustc loads proc macros by
    // path, so the install name is never used: make it fixed.
    if cfg!(target_os = "macos")
        && !extra_args.is_empty()
        && args
            .iter()
            .any(|a| a == "proc-macro" || a == "--crate-type=proc-macro")
    {
        extra_args.push("-C".into());
        extra_args.push(format!(
            "link-arg=-Wl,-install_name,@rpath/lib{}{}.dylib",
            s.crate_name, s.extra
        ));
    }
    // Windows MSVC: link.exe writes the PDB's full path, inside this target
    // dir, into every DLL and EXE it links (the debug directory), so proc
    // macros and build scripts were refused as carrying the target dir.
    // `/PDBALTPATH:%_PDB%` writes the file name only; debuggers still find
    // the PDB next to the binary.
    if cfg!(all(windows, target_env = "msvc"))
        && !extra_args.is_empty()
        && args.iter().any(|a| {
            a == "proc-macro" || a == "bin" || a.ends_with("=proc-macro") || a.ends_with("=bin")
        })
    {
        extra_args.push("-C".into());
        extra_args.push("link-arg=/PDBALTPATH:%_PDB%".into());
    }
    key_remaps(&extra_args, &mut h);
    // Proc macros and bins are dynamically linked against the C library.
    // Only its family is keyed: the version an output needs is recorded
    // when it is stored and checked against this host on restore, so a
    // build machine with an older glibc can still use them when they load.
    if args.iter().any(|a| {
        a == "proc-macro" || a == "bin" || a.ends_with("=proc-macro") || a.ends_with("=bin")
    }) {
        h.field(libc_family().as_bytes());
    }
    let dependency = local.is_none();
    // Checked against outputs when stored, unless the key names the checkout
    // anyway (a vendored source's working dir is inside it).
    let unkeyed_env: Vec<(String, String)> = env
        .iter()
        .filter(|(k, v)| {
            dependency
                && workspace_config_env(k)
                && Path::new(v).is_absolute()
                && !cwd.starts_with(v)
        })
        .cloned()
        .collect();
    let mut env: Vec<&(String, String)> = env
        .iter()
        .filter(|(k, _)| {
            if dependency {
                dep_keyed_env(k)
            } else {
                keyed_env(k)
            }
        })
        .collect();
    env.sort();
    for (k, v) in &env {
        h.field(k.as_bytes());
        h.field(norm.norm(v).as_bytes());
    }
    // Diagnosis: `JUSTRUST_DEPCACHE_EXPLAIN=<dir>` writes the normalized key
    // inputs of every unit, so two misses of the same crate can be diffed.
    if let Some(dir) = std::env::var_os("JUSTRUST_DEPCACHE_EXPLAIN") {
        let mut lines = vec![format!("cwd {}", norm.norm(cwd.to_str()?))];
        lines.extend(args.iter().map(|a| format!("arg {}", norm.norm(a))));
        lines.extend(env.iter().map(|(k, v)| format!("env {k}={}", norm.norm(v))));
        let name = format!("{}-{}.txt", s.crate_name, h.hex());
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(Path::new(&dir).join(name), lines.join("\n"));
    }
    Some(Plan {
        base: h.hex(),
        out_dir,
        extra: s.extra,
        crate_name: s.crate_name,
        cwd,
        norm,
        root,
        extra_args,
        unkeyed_env,
    })
}

/// Extra rustc arguments for a dependency unit that misses: remap the
/// target dir and the cargo home to fixed paths. Paths under the target
/// dir (generated `OUT_DIR` sources) and registry sources are written into
/// crate metadata and debuginfo; remapping them makes those bytes, and so
/// every dependent's key, independent of where the target dir and the
/// cargo home are. Empty when the caller remaps paths itself.
fn remap_args(args: &[String], norm: &Norm) -> Vec<String> {
    if args.iter().any(|a| a.starts_with("--remap-path-prefix")) {
        return Vec::new();
    }
    let mut v = Vec::new();
    if let Some(c) = &norm.cargo {
        v.push(format!("--remap-path-prefix={c}={REMAPPED_CARGO_HOME}"));
        // The registry and git dirs, by their resolved path (the remote
        // agent and the prebuild fleet link the cargo home's dirs to a
        // shared one, and rustc's working dir is the resolved path).
        // Emitted on every machine, symlinked or not: a remapping that
        // matches a path changes the crate's SVH even when a later one
        // wins, so all machines must pass the same set (FINDINGS 30:
        // rustix and 15 other crates differed otherwise).
        for sub in ["registry", "git"] {
            let p = Path::new(c).join(sub);
            let real = p.canonicalize().unwrap_or(p);
            v.push(format!(
                "--remap-path-prefix={}={REMAPPED_CARGO_HOME}/{sub}",
                real.display()
            ));
        }
    }
    // Last: rustc lets the last matching remapping win.
    v.push(format!(
        "--remap-path-prefix={}={REMAPPED_TARGET}",
        norm.target
    ));
    v
}

/// Extra rustc arguments for a workspace-portable local unit: remap the
/// workspace root and target dir to fixed paths so unchanged workspace crates
/// hit `localcache` across git worktrees and checkouts.
fn remap_local_args(args: &[String], norm: &Norm) -> Vec<String> {
    if args.iter().any(|a| a.starts_with("--remap-path-prefix")) {
        return Vec::new();
    }
    let mut v = Vec::new();
    if let Some(ws) = &norm.workspace {
        v.push(format!("--remap-path-prefix={ws}={REMAPPED_WORKSPACE}"));
    }
    v.push(format!(
        "--remap-path-prefix={}={REMAPPED_TARGET}",
        norm.target
    ));
    v
}

/// Keyed by destination only: the sources are this machine's target dir
/// and cargo home (placeholders anyway). The aliases for symlinked
/// registry/git dirs are not keyed at all: whether they exist depends on
/// how this machine's cargo home is laid out, and they map to the same
/// place as the cargo home itself.
fn key_remaps(extra_args: &[String], h: &mut H128) {
    for a in extra_args {
        let to = a.rsplit_once('=').map_or(a.as_str(), |(_, to)| to);
        if !to.starts_with(&format!("{REMAPPED_CARGO_HOME}/")) {
            h.field(to.as_bytes());
        }
    }
}

fn key_args(args: &[String], norm: &Norm, cwd: &Path, h: &mut H128) -> Option<()> {
    key_args_with(args, norm, cwd, h, &extern_hash)
}

/// `key_args` with a caller-chosen key for `--extern` artifacts.
pub(crate) fn key_args_with(
    args: &[String],
    norm: &Norm,
    cwd: &Path,
    h: &mut H128,
    ext: &dyn Fn(&Path) -> Option<String>,
) -> Option<()> {
    // The linker only runs for linked crate types when `--emit` includes `link`.
    // An rlib's or metadata-only check's bytes do not depend on linker or link-arg
    // flags, and per-checkout linker paths or `-C link-arg=-fuse-ld=mold` split
    // otherwise identical keys (~43 min of repeat dependency misses in 2 days
    // named only `-C linker`, 2026-11-18).
    // `-Zthreads=N` only controls frontend thread count (rustc marks it UNTRACKED)
    // and produces bit-for-bit identical `.rmeta`/`.rlib` outputs (~115s of misses
    // across 400 runs, 2026-11-22).
    // For metadata-only (`cargo check` / `clippy`, no `link` in `--emit`),
    // `-C codegen-units=` and `-C strip=` never run and produce bit-for-bit
    // identical `.rmeta` bytes (~70s of misses across 400 runs, 2026-11-22).
    let meta_only = metadata_only(args);
    let no_link = meta_only || rlib_only(args);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next = args.get(i + 1).map(String::as_str);
        if let Some(skip) = ignored_z_threads_step(a, next) {
            i += skip;
            continue;
        }
        let codegen = if a == "-C" {
            next
        } else {
            a.strip_prefix("-C")
        };
        if codegen.is_some_and(|v| {
            (no_link && is_ignored_link_codegen(v))
                || (meta_only && is_ignored_metadata_only_codegen(v))
        }) {
            i += if a == "-C" { 2 } else { 1 };
            continue;
        }
        if a.starts_with("--diagnostic-width") {
            // Terminal width: only changes how diagnostics wrap.
        } else if a == "--extern" {
            h.field(b"--extern");
            key_extern(next?, cwd, h, ext)?;
            i += 1;
        } else if a == "-C" {
            h.field(b"-C");
            key_codegen(next?, norm, cwd, h)?;
            i += 1;
        } else if let Some(v) = a.strip_prefix("-C") {
            h.field(b"-C");
            key_codegen(v, norm, cwd, h)?;
        } else if a == "-L" {
            h.field(b"-L");
            key_lib_dir(next?, norm, cwd, !meta_only, h)?;
            i += 1;
        } else if let Some(v) = a.strip_prefix("-L") {
            h.field(b"-L");
            key_lib_dir(v, norm, cwd, !meta_only, h)?;
        } else {
            h.field(norm.norm(a).as_bytes());
        }
        i += 1;
    }
    Some(())
}

fn key_extern(
    v: &str,
    cwd: &Path,
    h: &mut H128,
    ext: &dyn Fn(&Path) -> Option<String>,
) -> Option<()> {
    match v.split_once('=') {
        Some((name, path)) => {
            h.field(name.as_bytes());
            h.field(ext(&cwd.join(path))?.as_bytes());
        }
        None => h.field(v.as_bytes()),
    }
    Some(())
}

/// Private local keys can divide a large archive into independently hashed
/// blocks. Do not change the shared depcache format, or overwrite its memo.
/// The block size and order are fixed, independent of available CPUs. The
/// prefix separates these keys from full H128 ('f') and metadata (hex).
#[cfg(target_os = "linux")]
fn local_extern_hash(path: &Path, root: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    if path.extension().is_none_or(|e| e != "rlib") {
        return extern_hash(path);
    }
    let m = path.metadata().ok()?;
    if !m.is_file() || !(8 << 20..=1 << 32).contains(&m.len()) {
        return extern_hash(path);
    }
    // No xattr on the input: changing one would itself move ctime. In
    // particular an in-place overwrite followed by restoring the old mtime
    // must not reuse a digest. Collisions in this bounded memo only evict.
    let state = |v: &std::fs::Metadata| {
        (
            v.dev(),
            v.ino(),
            v.len(),
            crate::sys::mtime(v),
            v.ctime(),
            v.ctime_nsec(),
        )
    };
    let key = format!("{:?}|", state(&m));
    let dir = root.join("archive-v1");
    let memo = dir.join(format!("{:03x}", m.ino() % 4096));
    if let Ok(saved) = std::fs::read_to_string(&memo)
        && let Some(hash) = saved.strip_prefix(&key)
        && hash.len() == 65
        && hash.starts_with('p')
        && hash[1..].bytes().all(|b| b.is_ascii_hexdigit())
        && state(&path.metadata().ok()?) == state(&m)
    {
        return Some(hash.to_owned());
    }
    let file = std::fs::File::open(path).ok()?;
    if state(&file.metadata().ok()?) != state(&m) {
        return None;
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(6));
    let hash = local_archive_key(&file, usize::try_from(m.len()).ok()?, threads)?;
    if state(&file.metadata().ok()?) != state(&m) || state(&path.metadata().ok()?) != state(&m) {
        return None;
    }
    if std::fs::create_dir_all(&dir).is_ok()
        && let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&dir)
        && write!(tmp, "{key}{hash}").is_ok()
    {
        let _ = tmp.persist(memo);
    }
    Some(hash)
}

#[cfg(target_os = "linux")]
fn local_archive_key(file: &std::fs::File, len: usize, threads: usize) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::FileExt;
    const BLOCK: usize = 1024 * 1024;
    let mut parts = vec![[0u8; 32]; len.div_ceil(BLOCK)];
    let per_thread = parts.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for (lane, chunk) in parts.chunks_mut(per_thread).enumerate() {
            let mut read = move || {
                let mut buf = vec![0; BLOCK];
                for (i, out) in chunk.iter_mut().enumerate() {
                    let start = (lane * per_thread + i) * BLOCK;
                    let bytes = &mut buf[..BLOCK.min(len - start)];
                    file.read_exact_at(bytes, start as u64).ok()?;
                    *out = Sha256::digest(bytes).into();
                }
                Some(())
            };
            if (lane + 1) * per_thread >= len.div_ceil(BLOCK) {
                read()?;
            } else {
                workers.push(std::thread::Builder::new().spawn_scoped(scope, read).ok()?);
            }
        }
        for worker in workers {
            worker.join().ok()??;
        }
        Some(())
    })?;
    let mut hash = Sha256::new();
    hash.update((len as u64).to_le_bytes());
    hash.update(parts.as_flattened());
    Some(format!("p{:x}", hash.finalize()))
}

/// Key of an `--extern` artifact. Metadata-only `.rmeta` files use their
/// compiler metadata. Archives and dynamic libraries use the whole file:
/// bundled native objects can change linked behavior without changing
/// `lib.rmeta`, and proc macros EXECUTE code not fully described by `.rustc`.
/// Ignoring those bytes could replay a dependent compiled or linked against
/// a different implementation even when the Rust metadata was unchanged.
///
/// Anything unparsable falls back to the whole-file content hash. Memoized
/// in `user.justrust.m3`, validated like `file_hash`. This does not establish
/// purity of macro expansions or permit sharing tenant expansion outputs.
pub(crate) fn extern_hash(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let st = stamp(&meta);
    if let Some(v) = xattr_get(path, XATTR_META)
        && let Some((s, hash)) = v.rsplit_once('|')
        && s == st
    {
        return Some(hash.to_owned());
    }
    let contains_code = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "rlib" | "so" | "dylib" | "dll"));
    let metadata = if contains_code {
        None
    } else {
        metadata_bytes(path)
    };
    let hash = match metadata {
        Some(b) => {
            let mut h = H128::new();
            h.field(b"meta");
            h.field(&b);
            h.hex()
        }
        None if contains_code
            && meta.len() >= 8 * 1024 * 1024
            && (cfg!(target_os = "macos")
                || (cfg!(target_os = "linux")
                    && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1))) =>
        {
            let file = std::fs::File::open(path).ok()?;
            if stamp(&file.metadata().ok()?) != st {
                return None;
            }
            let hash = hash_archive(file)?;
            if stamp(&std::fs::metadata(path).ok()?) != st {
                return None;
            }
            format!("f{hash}")
        }
        None => format!("f{}", hash_file_content(path)?),
    };
    xattr_set(path, XATTR_META, &format!("{st}|{hash}"));
    Some(hash)
}

/// The crate metadata embedded in a compiled artifact, or `None` if the
/// container cannot be parsed.
pub(crate) fn metadata_bytes(path: &Path) -> Option<Vec<u8>> {
    let ext = path.extension()?.to_str()?;
    match ext {
        "rmeta" => {
            let b = std::fs::read(path).ok()?;
            b.starts_with(b"rust").then_some(b)
        }
        "rlib" => ar_member(path, "lib.rmeta"),
        "so" | "dylib" => {
            elf_section(path, ".rustc").or_else(|| macho_section(path, "__DATA", ".rustc"))
        }
        // Windows proc macros: the PE `.rustc` section. The rest of the DLL
        // names its target dir (PDB path), which differs per checkout.
        "dll" => pe_section(path, ".rustc"),
        _ => None,
    }
}

/// Content of a section of a PE/COFF image (a Windows DLL), by name.
fn pe_section(path: &Path, want: &str) -> Option<Vec<u8>> {
    let f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut dos = [0u8; 64];
    crate::sys::read_exact_at(&f, &mut dos, 0).ok()?;
    if &dos[..2] != b"MZ" {
        return None;
    }
    let pe = u64::from(u32::from_le_bytes(dos[60..64].try_into().unwrap()));
    let mut hdr = [0u8; 24];
    crate::sys::read_exact_at(&f, &mut hdr, pe).ok()?;
    if &hdr[..4] != b"PE\0\0" {
        return None;
    }
    let nsec = u16::from_le_bytes([hdr[6], hdr[7]]) as u64;
    let opt = u16::from_le_bytes([hdr[20], hdr[21]]) as u64;
    let table = pe + 24 + opt;
    if table + nsec * 40 > len {
        return None;
    }
    let mut secs = vec![0u8; usize::try_from(nsec * 40).ok()?];
    crate::sys::read_exact_at(&f, &mut secs, table).ok()?;
    for sh in secs.as_chunks::<40>().0 {
        let end = sh[..8].iter().position(|c| *c == 0).unwrap_or(8);
        if &sh[..end] != want.as_bytes() {
            continue;
        }
        let u32_at = |o: usize| u32::from_le_bytes(sh[o..o + 4].try_into().unwrap());
        // The section's bytes in the file; VirtualSize trims the alignment
        // padding of SizeOfRawData.
        let raw = u64::from(u32_at(16));
        let virt = u64::from(u32_at(8));
        let size = if virt > 0 { virt.min(raw) } else { raw };
        let off = u64::from(u32_at(20));
        if off + size > len {
            return None;
        }
        let mut buf = vec![0u8; usize::try_from(size).ok()?];
        crate::sys::read_exact_at(&f, &mut buf, off).ok()?;
        return Some(buf);
    }
    None
}

/// Content of a section of a 64-bit little-endian Mach-O file (thin, not
/// universal: rustc writes one architecture per proc macro).
fn macho_section(path: &Path, seg: &str, want: &str) -> Option<Vec<u8>> {
    const LC_SEGMENT_64: u32 = 0x19;
    let f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut mh = [0u8; 32];
    crate::sys::read_exact_at(&f, &mut mh, 0).ok()?;
    let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let u64_at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    if u32_at(&mh, 0) != 0xfeed_facf {
        return None;
    }
    let ncmds = u32_at(&mh, 16);
    let sizeofcmds = u64::from(u32_at(&mh, 20));
    if 32 + sizeofcmds > len {
        return None;
    }
    let mut cmds = vec![0u8; usize::try_from(sizeofcmds).ok()?];
    crate::sys::read_exact_at(&f, &mut cmds, 32).ok()?;
    let name16 = |b: &[u8]| {
        let end = b.iter().position(|c| *c == 0).unwrap_or(16);
        b[..end].to_vec()
    };
    let mut o = 0usize;
    for _ in 0..ncmds {
        let head = cmds.get(o..o + 8)?;
        let (cmd, size) = (u32_at(head, 0), u32_at(head, 4) as usize);
        if size < 8 || o + size > cmds.len() {
            return None;
        }
        if cmd == LC_SEGMENT_64 && size >= 72 {
            let c = &cmds[o..o + size];
            let nsects = u32_at(c, 64) as usize;
            for s in 0..nsects {
                let sh = c.get(72 + s * 80..72 + (s + 1) * 80)?;
                if name16(&sh[..16]) == want.as_bytes() && name16(&sh[16..32]) == seg.as_bytes() {
                    let (size, off) = (u64_at(sh, 40), u64::from(u32_at(sh, 48)));
                    if off.checked_add(size)? > len {
                        return None;
                    }
                    let mut buf = vec![0u8; usize::try_from(size).ok()?];
                    crate::sys::read_exact_at(&f, &mut buf, off).ok()?;
                    return Some(buf);
                }
            }
        }
        o += size;
    }
    None
}

/// Content of a named member of an `ar` archive (GNU or BSD short names).
fn ar_member(path: &Path, want: &str) -> Option<Vec<u8>> {
    let f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut magic = [0u8; 8];
    crate::sys::read_exact_at(&f, &mut magic, 0).ok()?;
    if &magic != b"!<arch>\n" {
        return None;
    }
    let mut off = 8u64;
    while off + 60 <= len {
        let mut hdr = [0u8; 60];
        crate::sys::read_exact_at(&f, &mut hdr, off).ok()?;
        if &hdr[58..60] != b"`\n" {
            return None;
        }
        let name = std::str::from_utf8(&hdr[..16]).ok()?.trim_end();
        let size: u64 = std::str::from_utf8(&hdr[48..58])
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let data = off + 60;
        if data + size > len {
            return None;
        }
        if name.trim_end_matches('/') == want {
            let mut buf = vec![0u8; usize::try_from(size).ok()?];
            crate::sys::read_exact_at(&f, &mut buf, data).ok()?;
            return Some(buf);
        }
        off = data + size + (size & 1);
    }
    None
}

/// Content of a named section of a 64-bit little-endian ELF file.
fn elf_section(path: &Path, want: &str) -> Option<Vec<u8>> {
    let f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut eh = [0u8; 64];
    crate::sys::read_exact_at(&f, &mut eh, 0).ok()?;
    // ELF magic, ELFCLASS64, little endian.
    if &eh[..4] != b"\x7fELF" || eh[4] != 2 || eh[5] != 1 {
        return None;
    }
    let u16_at = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let u64_at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let shoff = u64_at(&eh, 0x28);
    let shentsize = u64::from(u16_at(&eh, 0x3a));
    let shnum = u64::from(u16_at(&eh, 0x3c));
    let shstrndx = u64::from(u16_at(&eh, 0x3e));
    if shentsize < 64 || shnum == 0 || shstrndx >= shnum || shoff + shnum * shentsize > len {
        return None;
    }
    let mut shdrs = vec![0u8; usize::try_from(shnum * shentsize).ok()?];
    crate::sys::read_exact_at(&f, &mut shdrs, shoff).ok()?;
    let sh = |i: u64| {
        let o = usize::try_from(i * shentsize).unwrap();
        (
            u32_at(&shdrs, o),
            u64_at(&shdrs, o + 0x18),
            u64_at(&shdrs, o + 0x20),
        )
    };
    let read = |off: u64, size: u64| -> Option<Vec<u8>> {
        if off.checked_add(size)? > len {
            return None;
        }
        let mut buf = vec![0u8; usize::try_from(size).ok()?];
        crate::sys::read_exact_at(&f, &mut buf, off).ok()?;
        Some(buf)
    };
    let (_, str_off, str_size) = sh(shstrndx);
    let names = read(str_off, str_size)?;
    for i in 0..shnum {
        let (name, off, size) = sh(i);
        let name = names.get(name as usize..)?;
        let end = name.iter().position(|&c| c == 0)?;
        if &name[..end] == want.as_bytes() {
            return read(off, size);
        }
    }
    None
}

/// True when every `--crate-type` is `lib`/`rlib` (nothing is linked).
fn rlib_only(args: &[String]) -> bool {
    let mut types = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--crate-type" {
            types.extend(args.get(i + 1).into_iter().flat_map(|v| v.split(',')));
            i += 1;
        } else if let Some(v) = args[i].strip_prefix("--crate-type=") {
            types.extend(v.split(','));
        }
        i += 1;
    }
    !types.is_empty() && types.iter().all(|t| matches!(*t, "lib" | "rlib"))
}

/// True when `--emit` requests metadata without `link` (`cargo check` / `clippy`).
pub(crate) fn metadata_only(args: &[String]) -> bool {
    // rustc accumulates repeated `--emit` flags, so every one counts.
    let mut has_meta = false;
    let mut i = 0;
    while i < args.len() {
        let emit = if args[i] == "--emit" {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            args[i].strip_prefix("--emit=")
        };
        for part in emit.into_iter().flat_map(|e| e.split(',')) {
            let kind = part.split('=').next().unwrap_or(part);
            if kind == "link" {
                return false;
            }
            has_meta |= kind == "metadata";
        }
        i += 1;
    }
    has_meta
}

/// True when the invocation never invokes the linker (either `lib`/`rlib` only
/// or metadata-only `--emit`).
pub(crate) fn no_link_invoked(args: &[String]) -> bool {
    rlib_only(args) || metadata_only(args)
}

/// Codegen flags that only affect linking and never change `.rlib`/`.rmeta` bytes.
pub(crate) fn is_ignored_link_codegen(v: &str) -> bool {
    v.starts_with("linker=") || v.starts_with("link-arg=") || v.starts_with("link-args=")
}

/// Codegen flags that never affect metadata-only (`--emit=dep-info,metadata`) `.rmeta` bytes.
pub(crate) fn is_ignored_metadata_only_codegen(v: &str) -> bool {
    v.starts_with("codegen-units=") || v.starts_with("strip=")
}

/// Returns how many argv tokens to skip if the current token is `-Zthreads[=...]`
/// or `-Z threads[=...]`. Rustc marks `-Zthreads` as UNTRACKED and its outputs
/// are bit-for-bit independent of thread count.
pub(crate) fn ignored_z_threads_step(a: &str, next: Option<&str>) -> Option<usize> {
    if a == "-Zthreads" || a.starts_with("-Zthreads=") {
        Some(1)
    } else if a == "-Z" && next.is_some_and(|v| v == "threads" || v.starts_with("threads=")) {
        Some(2)
    } else {
        None
    }
}

fn key_codegen(v: &str, norm: &Norm, cwd: &Path, h: &mut H128) -> Option<()> {
    if let Some(linker) = v.strip_prefix("linker=") {
        // Config-relative linkers resolve to a different absolute path in each
        // checkout. Key on the linker's content when it is a file.
        let p = cwd.join(linker);
        h.field(b"linker=");
        match p.is_file() {
            true => h.field(file_hash(&p, false)?.as_bytes()),
            false => h.field(linker.as_bytes()),
        }
    } else {
        h.field(norm.norm(v).as_bytes());
    }
    Some(())
}

/// Native library dirs inside the target dir (build-script output such as a
/// `cc`-built `libfoo.a`) get bundled into rlibs, so their content is keyed.
/// Metadata-only builds (`--emit=dep-info,metadata`, i.e. `cargo check` /
/// `clippy`) never bundle native archives into `.rmeta`, so `hash_files` is
/// false for them: otherwise crates like `ring` and `wayland-backend` miss
/// across machines whenever `cc` produces different `.a` bytes.
pub(crate) fn key_lib_dir(
    v: &str,
    norm: &Norm,
    cwd: &Path,
    hash_files: bool,
    h: &mut H128,
) -> Option<()> {
    h.field(norm.norm(v).as_bytes());
    if !hash_files {
        return Some(());
    }
    let (kind, path) = v.split_once('=').unwrap_or(("all", v));
    if kind == "dependency" {
        return Some(());
    }
    let dir = cwd.join(path);
    if !dir.starts_with(&norm.target) {
        return Some(());
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    for f in files {
        h.field(f.file_name()?.as_encoded_bytes());
        // Memoized: build-script archives (`libfoo.a`) are hashed for every
        // dependent unit otherwise.
        h.field(file_hash(&f, true)?.as_bytes());
    }
    Some(())
}

#[cfg(unix)]
pub(crate) fn xattr_get(path: &Path, attr: &str) -> Option<String> {
    let p = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let name = CString::new(attr).ok()?;
    let mut buf = [0u8; 128];
    // SAFETY: valid NUL-terminated strings and a buffer of the stated length.
    #[cfg(target_os = "linux")]
    let n = unsafe {
        libc::getxattr(
            p.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    // SAFETY: as above; macOS adds a resource-fork offset and options.
    #[cfg(target_os = "macos")]
    let n = unsafe {
        libc::getxattr(
            p.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

/// Windows: no memo. NTFS alternate data streams would be the place, but
/// writing one bumps the file's modification time, which cargo watches.
#[cfg(windows)]
pub(crate) fn xattr_get(_path: &Path, _attr: &str) -> Option<String> {
    None
}

#[cfg(windows)]
pub(crate) fn xattr_set(_path: &Path, _attr: &str, _value: &str) {}

#[cfg(unix)]
pub(crate) fn xattr_set(path: &Path, attr: &str, value: &str) {
    let (Ok(p), Ok(name)) = (
        CString::new(path.as_os_str().as_encoded_bytes()),
        CString::new(attr),
    ) else {
        return;
    };
    // SAFETY: valid NUL-terminated strings and a value buffer of stated length.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setxattr(
            p.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        );
    }
    // SAFETY: as above; macOS adds a resource-fork offset before the flags.
    #[cfg(target_os = "macos")]
    unsafe {
        libc::setxattr(
            p.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        );
    }
}

fn stamp(m: &std::fs::Metadata) -> String {
    let (s, ns) = crate::sys::mtime(m);
    format!("{}:{}:{s}:{ns}", crate::sys::file_id(m).1, m.len())
}

/// Replacing an executable can change its attributes. Keep only plain files
/// or a known file-hash memo. Never reuse a conflicting memo: the subsequent
/// build-script invocation keys its run with file_hash(real, true).
#[cfg(target_os = "macos")]
pub(crate) fn plain_script_attrs(file: &std::fs::File, hash: Option<&str>) -> Option<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    let mut buf = [0u8; 128];
    // SAFETY: held descriptor and writable buffer of the specified size.
    let n = unsafe { libc::flistxattr(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n == 0 {
        return Some(());
    }
    let attr = CString::new(XATTR).ok()?;
    if buf.get(..usize::try_from(n).ok()?)? != attr.as_bytes_with_nul() {
        return None;
    }
    let hash = hash?;
    // SAFETY: same descriptor and buffer, with a NUL-terminated name.
    let n = unsafe { libc::fgetxattr(fd, attr.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0) };
    let memo = std::str::from_utf8(buf.get(..usize::try_from(n).ok()?)?).ok()?;
    let (stored, value) = memo.rsplit_once('|')?;
    (stored != stamp(&file.metadata().ok()?) || value == hash).then_some(())
}

/// Content hash of a file. With `memo`, reuse a hash stored in an xattr when
/// the file's inode, size, and mtime still match.
pub fn file_hash(path: &Path, memo: bool) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !memo {
        // Metadata failure remains a miss. Size selects scratch space only:
        // even a growing or zero-size virtual file is read through EOF.
        if meta.len() <= 16 * 1024 {
            let f = std::fs::File::open(path).ok()?;
            return hash_open_file(f, &mut [0; 16 * 1024]);
        }
        return hash_file_content(path);
    }
    let st = stamp(&meta);
    if let Some(v) = xattr_get(path, XATTR)
        && let Some((s, hash)) = v.rsplit_once('|')
        && s == st
    {
        return Some(hash.to_owned());
    }
    let hash = hash_file_content(path)?;
    xattr_set(path, XATTR, &format!("{st}|{hash}"));
    Some(hash)
}

const FILE_HASH_CHUNK: usize = 1 << 20;

pub(crate) fn hash_file_content(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    hash_open_file(f, &mut vec![0; FILE_HASH_CHUNK])
}

/// A large rebuilt rlib can cost nearly as much to key as to link.
/// Pipeline the two independent H128 streams, not chunks of a new
/// digest. Read once to EOF, with exactly the same bytes in both lanes and
/// the same length field as every existing private and shared cache key.
fn hash_archive(mut f: impl std::io::Read) -> Option<String> {
    use std::sync::mpsc::sync_channel;
    std::thread::scope(|scope| {
        let H128(mut first, mut second) = H128::new();
        let (full, ready) = sync_channel::<(Vec<u8>, usize)>(2);
        let (recycle, free) = sync_channel(2);
        // Just two buffers in flight, including any held by the reader.
        for _ in 0..2 {
            recycle.send(vec![0; FILE_HASH_CHUNK / 2]).ok()?;
        }
        let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, move || {
            for (buf, n) in ready {
                second.write(&buf[..n]);
                recycle.send(buf).ok()?;
            }
            Some(second)
        }) else {
            return hash_open_file(f, &mut free.recv().ok()?);
        };
        let mut total = 0u64;
        loop {
            let mut buf = free.recv().ok()?;
            let n = f.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            first.write(&buf[..n]);
            total += n as u64;
            full.send((buf, n)).ok()?;
        }
        drop(full);
        Some(finish_file_hash(H128(first, worker.join().ok()??), total))
    })
}

fn hash_open_file(mut f: impl std::io::Read, buf: &mut [u8]) -> Option<String> {
    let mut h = H128::new();
    let mut total = 0u64;
    loop {
        let n = f.read(buf).ok()?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.raw(&buf[..n]);
    }
    Some(finish_file_hash(h, total))
}

/// Same full-content hash as `hash_open_file` when the caller already holds
/// the file's bytes. Keep the two hash streams working on one chunk at a time.
#[cfg(any(unix, test))]
pub(crate) fn hash_file_bytes(bytes: &[u8]) -> String {
    let mut h = H128::new();
    for chunk in bytes.chunks(FILE_HASH_CHUNK) {
        h.raw(chunk);
    }
    finish_file_hash(h, bytes.len() as u64)
}

fn finish_file_hash(mut h: H128, total: u64) -> String {
    h.field(&total.to_le_bytes());
    h.hex()
}

/// One known input set for a base key.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub(crate) struct Entry {
    /// (normalized path, content hash)
    pub(crate) inputs: Vec<(String, String)>,
    /// (name, normalized value) for env vars the unit read.
    pub(crate) env: Vec<(String, Option<String>)>,
    pub(crate) out: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct OutFile {
    pub(crate) name: String,
    pub(crate) hash: String,
    /// Text with placeholders (dep-info), rewritten on restore.
    pub(crate) text: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Outputs {
    pub(crate) files: Vec<OutFile>,
    /// Normalized stderr lines, replayed on a hit.
    pub(crate) stderr: Vec<String>,
    /// Wall seconds the original compile took.
    pub(crate) wall: f64,
    /// Newest glibc any output needs (dynamically linked proc macros and
    /// bins), e.g. `[2, 39]`. Restored only where the host has at least it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) glibc: Option<(u32, u32)>,
}

pub struct Hit {
    pub saved_secs: f64,
    /// Result key (`o/<out>`) of the restored entry.
    #[allow(dead_code)] // read by tests; the line carries it too
    pub out: String,
    /// The matched manifest line, exactly as stored.
    pub line: String,
}

/// Successive edits often leave hundreds of entries with the same input
/// list. After hashing a changed file once, reject other versions of that
/// file without allocating and normalizing every path again. The prefix
/// identifies the exact input field, not a substring in a path or env var.
/// This can only reject: different layouts and possible hits still go
/// through full deserialization and validation.
struct InputMismatch {
    prefix: Vec<u8>,
    actual: Option<String>,
}

impl InputMismatch {
    fn new(entry: &Entry, index: usize, actual: Option<&str>) -> Option<Self> {
        let mut prefix = br#"{"inputs":"#.to_vec();
        serde_json::to_writer(&mut prefix, &entry.inputs[..index]).ok()?;
        prefix.pop(); // leave the inputs array open
        if index != 0 {
            prefix.push(b',');
        }
        prefix.push(b'[');
        serde_json::to_writer(&mut prefix, &entry.inputs[index].0).ok()?;
        prefix.push(b',');
        Some(Self {
            prefix,
            actual: actual.map(str::to_owned),
        })
    }

    fn rejects(&self, line: &str) -> bool {
        let Some(rest) = line.as_bytes().strip_prefix(self.prefix.as_slice()) else {
            return false;
        };
        <&str>::deserialize(&mut serde_json::Deserializer::from_slice(rest))
            .is_ok_and(|hash| Some(hash) != self.actual.as_deref())
    }
}

impl Plan {
    pub(crate) fn manifest(&self) -> PathBuf {
        self.root.join("m").join(format!("{}.jsonl", self.base))
    }

    /// Look up and restore. On success the outputs are in place and the
    /// recorded stderr has been written to `err`. Matching lines are tried
    /// newest first. One whose outputs are missing or broken (evicted, or a
    /// peer appended a line before its outputs arrived) is skipped in favor
    /// of the next older match.
    pub fn restore(&self, err: &mut dyn Write) -> Option<Hit> {
        self.restore_with(err, false)
    }

    /// Only local compiler entries may retain an identical installed build
    /// script. Never do this for imports, dependencies or peer restores.
    pub(crate) fn restore_local(&self, err: &mut dyn Write) -> Option<Hit> {
        self.restore_with(err, true)
    }

    fn restore_with(&self, err: &mut dyn Write, local: bool) -> Option<Hit> {
        let text = std::fs::read_to_string(self.manifest()).ok()?;
        let mut memo: HashMap<String, Option<String>> = HashMap::new();
        let mut tried = Vec::new();
        let mut mismatch: Option<InputMismatch> = None;
        for line in text.lines().rev() {
            if mismatch.as_ref().is_some_and(|m| m.rejects(line)) {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Entry>(line) else {
                continue;
            };
            if tried.contains(&entry.out)
                || !self.matches_with(&entry, &mut memo, |index, actual| {
                    // Do not build a filter for short histories or a hit.
                    if mismatch.is_none() && text.len() / 3 >= line.len() {
                        mismatch = InputMismatch::new(&entry, index, actual);
                    }
                })
            {
                continue;
            }
            if let Some(saved_secs) = self.restore_out(&entry.out, err, local) {
                return Some(Hit {
                    saved_secs,
                    out: entry.out,
                    line: line.to_owned(),
                });
            }
            tried.push(entry.out);
        }
        None
    }

    /// Restore the outputs stored under `o/<out>`.
    fn restore_out(&self, out: &str, err: &mut dyn Write, _local: bool) -> Option<f64> {
        let dir = self.root.join("o").join(out);
        // Mark the entry used before reading it, so a concurrent eviction
        // that already picked it sees the touch and puts it back.
        touch(&dir.join("meta.json"));
        let outs: Outputs =
            serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()?;
        // Built against a newer glibc than this host has: it would not load.
        if let Some(need) = outs.glibc
            && host_glibc().is_some_and(|have| have < need)
        {
            return None;
        }
        // Check every file first, so a broken entry leaves the out dir alone.
        if outs.files.iter().any(|f| {
            f.name.contains('/') || f.name.starts_with('.') || !dir.join(&f.name).is_file()
        }) {
            return None;
        }
        // Restore every file before replaying anything, so a partial restore
        // just falls back to a normal compile that overwrites it.
        for f in &outs.files {
            let src = dir.join(&f.name);
            let dst = self.out_dir.join(&f.name);
            #[cfg(target_os = "macos")]
            if _local
                && !f.text
                && self.crate_name.starts_with("build_script_")
                && f.name.strip_prefix(&self.crate_name) == Some(self.extra.as_str())
                && crate::buildscript::keep_installed(&src, &dst, &f.hash).is_some()
            {
                continue;
            }
            let tmp = self
                .out_dir
                .join(format!(".{}.jr{}", f.name, std::process::id()));
            let ok = if f.text {
                std::fs::read_to_string(&src)
                    .ok()
                    .and_then(|t| std::fs::write(&tmp, self.norm.denorm(&t)).ok())
                    .is_some()
            } else {
                reflink_or_copy(&src, &tmp)
            };
            if !ok || std::fs::rename(&tmp, &dst).is_err() {
                let _ = std::fs::remove_file(&tmp);
                return None;
            }
            if !f.text
                && let Ok(m) = std::fs::metadata(&dst)
            {
                xattr_set(&dst, XATTR, &format!("{}|{}", stamp(&m), f.hash));
            }
        }
        for l in &outs.stderr {
            let _ = err.write_all(self.norm.denorm(l).as_bytes());
            let _ = err.write_all(b"\n");
        }
        let _ = err.flush();
        Some(outs.wall)
    }

    pub(crate) fn matches(&self, e: &Entry, memo: &mut HashMap<String, Option<String>>) -> bool {
        self.matches_with(e, memo, |_, _| {})
    }

    fn matches_with(
        &self,
        e: &Entry,
        memo: &mut HashMap<String, Option<String>>,
        mut mismatch: impl FnMut(usize, Option<&str>),
    ) -> bool {
        let env_ok = e.env.iter().all(|(k, v)| {
            std::env::var(k)
                .ok()
                .map(|x| self.norm.norm_without_workspace(&x))
                .as_ref()
                == v.as_ref()
        });
        env_ok
            && e.inputs.iter().enumerate().all(|(i, (p, hash))| {
                let path = self.norm.denorm(p);
                let got = memo
                    .entry(path.clone())
                    .or_insert_with(|| file_hash(Path::new(&path), false));
                if got.as_deref() == Some(hash.as_str()) {
                    return true;
                }
                mismatch(i, got.as_deref());
                false
            })
    }

    /// Why a compile was not stored, under `JUSTRUST_DEPCACHE_EXPLAIN`.
    fn explain_refusal(&self, why: &str) {
        if let Some(dir) = std::env::var_os("JUSTRUST_DEPCACHE_EXPLAIN") {
            let _ = std::fs::create_dir_all(&dir);
            let _ = paths::append_line(
                &Path::new(&dir).join("refused.txt"),
                &format!("{}{}: {why}", self.crate_name, self.extra),
            );
        }
    }

    /// Store the outputs of a successful compile that started at `start`.
    /// Returns the manifest line (for the remote upload queue).
    pub fn store(&self, start: f64, wall: f64, stderr: &[Vec<u8>]) -> Option<String> {
        let dep_info = self
            .out_dir
            .join(format!("{}{}.d", self.crate_name, self.extra));
        let d = std::fs::read_to_string(&dep_info).ok()?;
        let (inputs, env_names) = parse_dep_info(&d);
        let mut entry = Entry {
            inputs: Vec::new(),
            env: Vec::new(),
            out: String::new(),
        };
        let mut h = H128::new();
        h.field(self.base.as_bytes());
        for p in inputs {
            let abs = self.cwd.join(&p);
            let hash = file_hash(&abs, false)?;
            let np = self.norm.norm(abs.to_str()?);
            h.field(np.as_bytes());
            h.field(hash.as_bytes());
            entry.inputs.push((np, hash));
        }
        for k in env_names {
            let v = std::env::var(&k).ok().map(|v| self.norm.norm(&v));
            h.field(k.as_bytes());
            h.field(v.as_deref().unwrap_or("\0unset").as_bytes());
            entry.env.push((k, v));
        }
        entry.out = h.hex();

        let mut stderr_lines = Vec::new();
        let mut artifacts = Vec::new();
        for l in stderr {
            let s = String::from_utf8_lossy(l);
            let s = s.trim_end_matches(['\n', '\r']);
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(s)
                && v.get("$message_type").and_then(|m| m.as_str()) == Some("artifact")
                && let Some(a) = v.get("artifact").and_then(|a| a.as_str())
            {
                artifacts.push(self.cwd.join(a));
            }
            stderr_lines.push(self.norm.norm(s));
        }

        // The unit's outputs: files in the out dir carrying its unique
        // `-C extra-filename` suffix, written by this compile.
        let mut files = Vec::new();
        for e in std::fs::read_dir(&self.out_dir).ok()?.flatten() {
            let name = e.file_name().to_str()?.to_owned();
            if name.starts_with('.') || !name.contains(&self.extra) || debug_side_file(&name) {
                continue;
            }
            let m = e.metadata().ok()?;
            let mtime = crate::sys::mtime_f64(&m);
            if m.is_file() && mtime + 1.0 >= start {
                files.push(name);
            }
        }
        files.sort();
        // Every artifact rustc announced must be among them.
        for a in &artifacts {
            let name = a.file_name()?.to_str()?;
            if a.parent() != Some(self.out_dir.as_path()) || !files.iter().any(|f| f == name) {
                self.explain_refusal(&format!("artifact {} not in {files:?}", a.display()));
                return None;
            }
        }

        // Never cache outputs that carry this target dir as data.
        let input_paths: Vec<String> = entry
            .inputs
            .iter()
            .map(|(p, _)| self.norm.denorm(p))
            .filter(|p| p.starts_with(&self.norm.target))
            .collect();
        // An unkeyed workspace path the unit did not declare reading
        // (dep-info) must not be in its outputs either.
        let undeclared: Vec<&(String, String)> = self
            .unkeyed_env
            .iter()
            .filter(|(k, _)| entry.env.iter().all(|(n, _)| n != k))
            .collect();
        for name in files.iter().filter(|n| !n.ends_with(".d")) {
            let bytes = std::fs::read(self.out_dir.join(name)).ok()?;
            if !target_refs_are_inputs(&bytes, &self.norm.target, &input_paths) {
                self.explain_refusal(&format!("{name} names the target dir"));
                return None;
            }
            if let Some((k, _)) = undeclared
                .iter()
                .find(|(_, v)| names_path_outside(&bytes, v, &self.norm.target))
            {
                self.explain_refusal(&format!("{name} names the unkeyed {k}"));
                return None;
            }
        }

        let final_dir = self.root.join("o").join(&entry.out);
        if final_dir.exists() {
            touch(&final_dir.join("meta.json"));
        } else {
            let tmp = self
                .root
                .join("o")
                .join(format!(".{}.tmp{}", entry.out, std::process::id()));
            let r = self.write_outputs(&tmp, &files, stderr_lines, wall);
            if r.is_none() || std::fs::rename(&tmp, &final_dir).is_err() {
                let _ = std::fs::remove_dir_all(&tmp);
                if !final_dir.exists() {
                    return None;
                }
            }
        }
        std::fs::create_dir_all(self.root.join("m")).ok()?;
        let line = serde_json::to_string(&entry).ok()?;
        let known = std::fs::read_to_string(self.manifest()).unwrap_or_default();
        if known.lines().any(|l| l == line) {
            return Some(line);
        }
        paths::append_line(&self.manifest(), &line).ok()?;
        Some(line)
    }

    fn write_outputs(
        &self,
        dir: &Path,
        files: &[String],
        stderr: Vec<String>,
        wall: f64,
    ) -> Option<()> {
        std::fs::create_dir_all(dir).ok()?;
        let mut out = Outputs {
            files: Vec::new(),
            stderr,
            wall,
            glibc: None,
        };
        for name in files {
            let src = self.out_dir.join(name);
            let text = name.ends_with(".d");
            if text {
                let t = std::fs::read_to_string(&src).ok()?;
                std::fs::write(dir.join(name), self.norm.norm(&t)).ok()?;
            } else if !reflink_or_copy(&src, &dir.join(name)) {
                return None;
            }
            let hash = file_hash(&src, !text)?;
            if !text && !name.ends_with(".rlib") && !name.ends_with(".rmeta") {
                let need = needed_glibc(&src)?;
                if need > (0, 0) {
                    out.glibc = Some(out.glibc.map_or(need, |g| g.max(need)));
                }
            }
            out.files.push(OutFile {
                name: name.clone(),
                hash,
                text,
            });
        }
        std::fs::write(dir.join("meta.json"), serde_json::to_vec(&out).ok()?).ok()
    }
}

/// MSVC linker side outputs that name the target dir by design and that no
/// build reads: the PDB debug database and the DLL export file. They are
/// not stored: a restored unit has no PDB (the binary names it by file name
/// only, see `/PDBALTPATH`), which costs debugging into that dependency.
fn debug_side_file(name: &str) -> bool {
    cfg!(windows) && (name.ends_with(".pdb") || name.ends_with(".exp"))
}

/// Suffixes starting at every occurrence of a nonempty path in an artifact.
/// Search for the whole path, not every slash in a potentially huge binary.
/// `find_iter` would skip overlaps: in `/x/x/x` the first `/x/x` might be
/// exempt while the second is not.
fn path_refs<'a>(mut bytes: &'a [u8], path: &[u8]) -> impl Iterator<Item = &'a [u8]> {
    let finder = memchr::memmem::Finder::new(path);
    std::iter::from_fn(move || {
        if path.is_empty() {
            return None;
        }
        let found = &bytes[finder.find(bytes)?..];
        bytes = &found[1..];
        Some(found)
    })
}

/// True when every occurrence of the target dir in a compiled output is the
/// start of one of the unit's own input files (an `OUT_DIR` file pulled in
/// with `include!`). Those name a file whose content is part of the key, so
/// a restored copy only differs in which target dir panic locations, debug
/// line tables, and diagnostics name. Anything else (`env!("OUT_DIR")` kept
/// as a runtime string, a proc macro embedding a target path) would make the
/// restored artifact read another build's files, so the unit is not cached.
pub(crate) fn target_refs_are_inputs(bytes: &[u8], target: &str, inputs: &[String]) -> bool {
    path_refs(bytes, target.as_bytes()).all(|rest| {
        inputs.iter().any(|p| {
            rest.starts_with(p.as_bytes())
                && !rest
                    .get(p.len())
                    .is_some_and(|c| c.is_ascii_alphanumeric() || b"/._-+".contains(c))
        })
    })
}

/// True when `bytes` contain the path `dir` other than as the start of
/// `within` (the target dir, which usually lies under a workspace root and
/// has its own check) or of a longer file name (`/w/app` in `/w/app2`).
pub(crate) fn names_path_outside(bytes: &[u8], dir: &str, within: &str) -> bool {
    let d = dir.trim_end_matches('/').as_bytes();
    if d.len() < 2 {
        return false;
    }
    path_refs(bytes, d).any(|rest| {
        !rest.starts_with(within.as_bytes())
            && !rest
                .get(d.len())
                .is_some_and(|c| c.is_ascii_alphanumeric() || b"._-+".contains(c))
    })
}

/// Set a file's mtime to now: the LRU clock for eviction (`depcache_gc`).
pub(crate) fn touch(path: &Path) {
    if let Ok(f) = std::fs::File::options().append(true).open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

/// The output key a manifest line points at.
pub fn entry_out(line: &str) -> Option<String> {
    serde_json::from_str::<Entry>(line).ok().map(|e| e.out)
}

/// Source paths and env var names from a rustc dep-info file.
pub(crate) fn parse_dep_info(d: &str) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut seen = None::<std::collections::HashSet<String>>;
    let mut env = Vec::new();
    for line in d.lines() {
        if let Some(e) = line.strip_prefix("# env-dep:") {
            let name = e.split_once('=').map_or(e, |(k, _)| k);
            if !env.iter().any(|x| x == name) {
                env.push(name.to_owned());
            }
            continue;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        // `target: dep dep` with spaces escaped as `\ `.
        let Some(idx) = find_rule_colon(line) else {
            continue;
        };
        for dep in split_escaped(&line[idx + 1..]) {
            // Small crates need no extra allocation. Larger crates repeat the
            // same inputs across output rules, making linear scans quadratic.
            if let Some(index) = &mut seen {
                if !index.contains(&dep) {
                    index.insert(dep.clone());
                    files.push(dep);
                }
            } else if !files.contains(&dep) {
                files.push(dep);
                if files.len() == 16 {
                    seen = Some(files.iter().cloned().collect());
                }
            }
        }
    }
    (files, env)
}

fn find_rule_colon(line: &str) -> Option<usize> {
    let b = line.as_bytes();
    (0..b.len()).find(|&i| b[i] == b':' && (i + 1 == b.len() || b[i + 1] == b' '))
}

fn split_escaped(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            ' ' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Copy-on-write clone when the filesystem supports it (btrfs, xfs, APFS),
/// else a plain copy. Keeps the source's permissions.
#[cfg(target_os = "linux")]
pub(crate) fn reflink_or_copy(src: &Path, dst: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let _ = std::fs::remove_file(dst);
    if let (Ok(s), Ok(d)) = (std::fs::File::open(src), std::fs::File::create(dst)) {
        // SAFETY: both fds are open for the duration of the call.
        let r = unsafe { libc::ioctl(d.as_raw_fd(), libc::FICLONE, s.as_raw_fd()) };
        if r == 0 {
            if let Ok(m) = s.metadata() {
                let _ = d.set_permissions(m.permissions());
            }
            return true;
        }
    }
    std::fs::copy(src, dst).is_ok()
}

/// Copy-on-write clone on APFS (`clonefile`, which keeps permissions), else
/// a plain copy. Either way the result gets a fresh mtime, like a new file
/// on Linux: clonefile and macOS `std::fs::copy` keep the cache entry's old
/// one, and cargo then treats a restored rlib as older than the unit's
/// `invoked.timestamp` and rebuilds every dependent ("quote changed").
#[cfg(target_os = "macos")]
pub(crate) fn reflink_or_copy(src: &Path, dst: &Path) -> bool {
    let _ = std::fs::remove_file(dst);
    let cloned = match (
        CString::new(src.as_os_str().as_encoded_bytes()),
        CString::new(dst.as_os_str().as_encoded_bytes()),
    ) {
        // SAFETY: valid NUL-terminated paths. CLONE_NOFOLLOW clones a
        // symlink itself, like `std::fs::copy` would not: never set it.
        (Ok(s), Ok(d)) => (unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) }) == 0,
        _ => false,
    };
    if !cloned && std::fs::copy(src, dst).is_err() {
        return false;
    }
    std::fs::File::options()
        .write(true)
        .open(dst)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()))
        .is_ok()
}

/// A plain copy with a fresh mtime (like a new file on Linux, so cargo
/// never sees a restored rlib as older than its dependents). ReFS block
/// cloning would be the copy-on-write equivalent; NTFS has none.
#[cfg(windows)]
pub(crate) fn reflink_or_copy(src: &Path, dst: &Path) -> bool {
    let _ = std::fs::remove_file(dst);
    if std::fs::copy(src, dst).is_err() {
        return false;
    }
    std::fs::File::options()
        .write(true)
        .open(dst)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonportable_openssl_cache_rejection_is_narrow() {
        let env = |pkg: &str| vec![("CARGO_PKG_NAME".into(), pkg.into())];
        assert!(nonportable_openssl_unit("openssl_src", &env("openssl-src")));
        for script in ["build_script_build", "build_script_main"] {
            assert!(nonportable_openssl_unit(script, &env("openssl-sys")));
            assert!(!nonportable_openssl_unit(script, &env("libz-sys")));
            assert!(!nonportable_openssl_unit(script, &env("openssl")));
        }
        assert!(!nonportable_openssl_unit(
            "openssl_sys",
            &env("openssl-sys")
        ));
        assert!(!nonportable_openssl_unit("openssl", &env("openssl")));
        assert!(!nonportable_openssl_unit(
            "openssl_src",
            &env("openssl-src-helper")
        ));
        assert!(!nonportable_openssl_unit("build_script_main", &[]));
    }

    #[test]
    fn nonportable_openssl_units_never_get_a_cache_plan() {
        for (package, name, kind, out) in [
            ("openssl-src", "openssl_src", "lib", "/t/debug/deps"),
            (
                "openssl-sys",
                "build_script_build",
                "bin",
                "/t/debug/build/openssl-sys-abc",
            ),
            (
                "openssl-sys",
                "build_script_main",
                "bin",
                "/t/debug/build/openssl-sys/0123456789abcdef/out",
            ),
        ] {
            let args = s(&[
                "--crate-name",
                name,
                "src/lib.rs",
                "--crate-type",
                kind,
                "--emit=dep-info,link",
                "-Cextra-filename=-abc",
                "--out-dir",
                out,
            ]);
            assert!(
                shape(&args).is_some(),
                "{package} {name} must otherwise be cacheable"
            );
            let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
            let env = vec![("CARGO_PKG_NAME".into(), package.into())];
            // A control package obtains a plan from the same arguments and
            // compiler. This proves refusal is our portability gate, not an
            // unrelated compiler, linker, or argument validation failure.
            let compiler = Path::new("rustc");
            let control = vec![("CARGO_PKG_NAME".into(), "portable-control".into())];
            assert!(plan(compiler, &args, &control).is_some());
            assert!(plan(compiler, &args, &env).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_version_reuses_only_this_runs_quiet_success() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("tc/bin");
        let real = bin.join("rustc");
        let driver = bin.join("librustc_driver.so");
        let cache = tmp.path().join("cache");
        let run = tmp.path().join("first");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(&real, b"\x7fELF native launcher").unwrap();
        std::fs::write(&driver, "one").unwrap();
        let good = Output {
            status: ExitStatus::from_raw(0),
            stdout: b"rustc 1.2.3\nhost: host-triple\nrelease: 1.2.3\n".to_vec(),
            stderr: vec![],
        };
        let probe = |result: &Output| {
            cargo_version_probe(
                &real,
                &run,
                Some(&cache),
                H128::new(),
                || Ok(result.clone()),
            )
            .unwrap()
        };
        let mut failed = good.clone();
        failed.status = ExitStatus::from_raw(7 << 8);
        let mut noisy = good.clone();
        noisy.stderr = b"compiler warning\n".to_vec();
        let mut short = good.clone();
        short.stdout = b"rustc 1.2.3\n".to_vec();
        for out in [&failed, &noisy, &short, &good] {
            assert_eq!(probe(out), *out);
        }
        assert_eq!(probe(&failed), good);
        assert_eq!(
            rustc_version_on_disk(&real, Some(&cache))
                .unwrap()
                .as_bytes(),
            good.stdout
        );
        // No persistent cache can impersonate the first probe in a new run.
        let next = tmp.path().join("second");
        let other = cargo_version_probe(&real, &next, Some(&cache), H128::new(), || {
            Ok(failed.clone())
        });
        assert_eq!(other.unwrap(), failed);
        let mut other = H128::new();
        other.field(b"different environment");
        assert_eq!(
            cargo_version_probe(&real, &run, Some(&cache), other, || Ok(noisy.clone())).unwrap(),
            noisy
        );
        std::fs::write(&driver, "two!").unwrap();
        assert_eq!(probe(&noisy), noisy);
        let _ = cargo_version_probe(&real, &run, Some(&cache), H128::new(), || {
            std::fs::write(&driver, "another version")?;
            Ok(good.clone())
        });
        assert_eq!(std::fs::read_dir(&run).unwrap().count(), 1);
        assert_eq!(probe(&failed), failed);
    }

    #[test]
    fn rustc_version_is_remembered_per_compiler_identity() {
        let d = std::env::temp_dir().join(format!("jr-rustc-vv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (bin, lib, cache) = (d.join("tc/bin"), d.join("tc/lib"), d.join("cache"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        let rustc = bin.join("rustc");
        let driver = lib.join("librustc_driver-abc.so");
        std::fs::write(&rustc, b"\x7fELF not a real compiler").unwrap();
        std::fs::write(&driver, b"one").unwrap();
        let id = rustc_identity(&rustc).unwrap();
        let memo = |id: &str| {
            let mut h = H128::new();
            h.field(b"rustc-vV-v1");
            h.field(id.as_bytes());
            cache.join("rustc-version").join(h.hex())
        };
        // Not runnable, nothing remembered: no answer, and nothing written.
        assert_eq!(rustc_version_on_disk(&rustc, Some(&cache)), None);
        assert!(!memo(&id).exists());
        // Remembered: answered without running anything.
        std::fs::create_dir_all(cache.join("rustc-version")).unwrap();
        std::fs::write(memo(&id), "rustc 1.0.0\nhost: x\n").unwrap();
        assert_eq!(
            rustc_version_on_disk(&rustc, Some(&cache)).as_deref(),
            Some("rustc 1.0.0\nhost: x\n")
        );
        // A torn or foreign file is not an answer.
        std::fs::write(memo(&id), "rustc 1.0.0").unwrap();
        assert_eq!(rustc_version_on_disk(&rustc, Some(&cache)), None);
        std::fs::write(memo(&id), "rustc 1.0.0\nhost: x\n").unwrap();
        // A replaced compiler library is a different compiler.
        std::fs::write(&driver, b"two!").unwrap();
        let id2 = rustc_identity(&rustc).unwrap();
        assert_ne!(id, id2);
        assert_eq!(rustc_version_on_disk(&rustc, Some(&cache)), None);
        // So is a replaced launcher.
        std::fs::write(&rustc, b"\x7fELF another compiler").unwrap();
        assert_ne!(rustc_identity(&rustc).unwrap(), id2);
        // A script and a rustup proxy are asked every time.
        std::fs::write(&rustc, b"#!/bin/sh\nexec other\n").unwrap();
        assert_eq!(rustc_identity(&rustc), None);
        let rustup = bin.join("rustup");
        std::fs::write(&rustup, b"\x7fELF proxy").unwrap();
        assert_eq!(rustc_identity(&rustup), None);
        let recorder = bin.join("justrust");
        std::fs::write(&recorder, b"\x7fELF recorder").unwrap();
        assert_eq!(rustc_identity(&recorder), None);
        #[cfg(unix)]
        {
            std::fs::remove_file(&rustc).unwrap();
            std::fs::hard_link(&rustup, &rustc).unwrap();
            assert_eq!(rustc_identity(&rustc), None);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn manifest_mismatch_only_rejects_the_exact_input() {
        let mut entry = Entry {
            inputs: vec![
                ("a\"\\\n".into(), "hash1".into()),
                ("b],\"env\":[".into(), "old".into()),
            ],
            env: vec![("b],\"env\":[".into(), Some("old".into()))],
            out: "id".into(),
        };
        let line = |e: &Entry| serde_json::to_string(e).unwrap();
        let missing = InputMismatch::new(&entry, 0, None).unwrap();
        let change = InputMismatch::new(&entry, 1, Some("new")).unwrap();
        assert!(missing.rejects(&line(&entry)));
        assert!(change.rejects(&line(&entry)));
        entry.inputs[1].1 = "new".into();
        assert!(!change.rejects(&line(&entry)));
        assert!(!change.rejects(&line(&entry).replace("new", r"n\u0065w")));
        entry.inputs[1].1 = "different".into();
        assert!(change.rejects(&line(&entry)));
        assert!(!change.rejects(&serde_json::to_string_pretty(&entry).unwrap()));
        entry.inputs.swap(0, 1);
        assert!(!change.rejects(&line(&entry)));
        assert!(!missing.rejects(&line(&entry)));
        entry.inputs.remove(0);
        assert!(!change.rejects(&line(&entry))); // same pair only in env
        assert!(!change.rejects("{\"inputs\":["));
    }

    #[test]
    fn manifest_history_still_checks_all_inputs_and_falls_back_to_older_hits() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut plan = cpu_flag_plan(&[], true).unwrap();
        plan.root = root.join("cache");
        let input = root.join("input");
        fs::write(&input, "current").unwrap();
        let p = input.to_str().unwrap().to_owned();
        let hash = file_hash(&input, false).unwrap();
        let good = Entry {
            inputs: vec![(p.clone(), hash.clone())],
            env: vec![],
            out: "valid".into(),
        };
        let output = plan.root.join("o/valid");
        fs::create_dir_all(&output).unwrap();
        fs::write(
            output.join("meta.json"),
            br#"{"files":[],"stderr":["restored"],"wall":1.0}"#,
        )
        .unwrap();
        let append = |e: &Entry| {
            paths::append_line(&plan.manifest(), &serde_json::to_string(e).unwrap()).unwrap()
        };
        fs::create_dir_all(plan.root.join("m")).unwrap();
        append(&good);
        append(&Entry {
            out: "evicted".into(),
            ..good.clone()
        });
        let mut more = good.clone();
        more.inputs.push((format!("{p}.missing"), hash));
        append(&more);
        let mut changed_env = good.clone();
        changed_env
            .env
            .push(("CARGO_PKG_NAME".into(), Some("different".into())));
        append(&changed_env);
        for i in 0..8 {
            append(&Entry {
                inputs: vec![(p.clone(), i.to_string())],
                ..good.clone()
            });
        }
        let mut err = Vec::new();
        let hit = plan.restore(&mut err).unwrap();
        assert_eq!(hit.line, serde_json::to_string(&good).unwrap());
        assert_eq!(err, b"restored\n");
        fs::write(&input, "another").unwrap();
        assert!(plan.restore(&mut err).is_none());
        fs::remove_file(&input).unwrap();
        assert!(plan.restore(&mut err).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_local_hit_keeps_the_exact_installed_script_pair() {
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::time::UNIX_EPOCH;

        let tmp = tempfile::tempdir().unwrap();
        let mut plan = cpu_flag_plan(&[], true).unwrap();
        plan.root = tmp.path().join("cache");
        plan.out_dir = tmp.path().join("debug/build/a/0123456789abcdef/out");
        plan.crate_name = "build_script_build".into();
        plan.extra.clear();
        let name = &plan.crate_name;
        let cached = plan.root.join("o/script");
        fs::create_dir_all(&cached).unwrap();
        fs::create_dir_all(&plan.out_dir).unwrap();
        fs::create_dir_all(plan.root.join("m")).unwrap();
        let bin = plan.out_dir.join(name);
        let real = plan.out_dir.join(format!(".jr-real-{name}"));
        let image = b"\xcf\xfa\xed\xfereal";
        let hash = hash_file_bytes(image);
        let source = cached.join(name);
        fs::write(&source, image).unwrap();
        crate::sys::set_mode(&source, 0o755).unwrap();
        fs::write(cached.join("script.d"), "dep-info").unwrap();
        let meta = serde_json::json!({
            "files": [{"name":name, "hash":hash, "text":false},
                      {"name":"script.d", "hash":"", "text":true}],
            "stderr":["note"], "wall":1.0
        });
        fs::write(cached.join("meta.json"), meta.to_string()).unwrap();
        fs::write(plan.manifest(), br#"{"inputs":[],"env":[],"out":"script"}"#).unwrap();

        let install = || {
            plan.restore(&mut Vec::new()).unwrap();
            assert_eq!(fs::read(&bin).unwrap(), image);
            crate::buildscript::wrap(&plan.out_dir, name, "").unwrap();
        };
        let id = |p: &Path| crate::sys::file_id(&fs::metadata(p).unwrap());
        let modified = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        let set_time = |p: &Path, t| fs::File::open(p).unwrap().set_modified(t).unwrap();
        install();
        let before = (id(&bin), id(&real), modified(&real));
        set_time(&bin, UNIX_EPOCH);
        fs::remove_file(plan.out_dir.join("script.d")).unwrap();
        let mut stderr = Vec::new();
        plan.restore_local(&mut stderr).unwrap();
        assert_eq!(before, (id(&bin), id(&real), modified(&real)));
        assert!(modified(&bin) > UNIX_EPOCH);
        assert_eq!(
            fs::read(plan.out_dir.join("script.d")).unwrap(),
            b"dep-info"
        );
        assert_eq!(stderr, b"note\n");

        let keep = || crate::buildscript::keep_installed(&source, &bin, &hash);
        let m = modified(&real);
        fs::write(&real, b"\xcf\xfa\xed\xfefake").unwrap();
        set_time(&real, m);
        assert!(keep().is_none(), "same-size edit with a restored mtime");
        plan.restore_local(&mut Vec::new()).unwrap();
        assert_eq!(fs::read(&bin).unwrap(), image, "ordinary replacement");
        install();
        let bad = format!("{}|wrong", stamp(&fs::metadata(&real).unwrap()));
        xattr_set(&real, XATTR, &bad);
        assert_eq!(xattr_get(&real, XATTR), Some(bad));
        assert!(keep().is_none(), "conflicting active hash memo");
        install();
        assert!(keep().is_some());
        for p in [&real, &bin] {
            let alias = tmp.path().join("alias");
            fs::hard_link(p, &alias).unwrap();
            assert!(keep().is_none(), "shared inode");
            fs::remove_file(p).unwrap();
            symlink(&alias, p).unwrap();
            let initial = modified(&alias);
            assert!(keep().is_none(), "symlink");
            assert_eq!(modified(&alias), initial);
            fs::rename(&alias, p).unwrap();
            crate::sys::set_mode(p, 0o644).unwrap();
            assert!(keep().is_none(), "no longer executable");
            crate::sys::set_mode(p, 0o755).unwrap();
        }
        assert!(keep().is_some());
        fs::write(&bin, "#!/bin/sh\n# justrust build-script wrapper\nexit 0\n").unwrap();
        assert!(keep().is_none(), "changed wrapper");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_archive_covers_all_bytes_in_order_and_ignores_worker_count() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("libdemo.rlib");
        let mut data = vec![0u8; 9 * 1024 * 1024 + 17];
        for (i, x) in data.chunks_mut(1024 * 1024).enumerate() {
            x.fill(i as u8);
        }
        std::fs::write(&p, &data).unwrap();
        let f = std::fs::File::open(&p).unwrap();
        let mut h = Sha256::new();
        h.update((data.len() as u64).to_le_bytes());
        for part in data.chunks(1024 * 1024) {
            h.update(Sha256::digest(part));
        }
        let want = format!("p{:x}", h.finalize());
        for n in [1, 2, 3, 6, 12] {
            assert_eq!(local_archive_key(&f, data.len(), n).unwrap(), want);
        }
        assert!(local_archive_key(&f, data.len() + 1, 3).is_none());
        assert_eq!(local_extern_hash(&p, dir.path()).unwrap(), want);
        assert_eq!(local_extern_hash(&p, dir.path()).unwrap(), want);
        let orig = f.metadata().unwrap().modified().unwrap();
        let mut changed = Vec::new();
        for offset in [0, 4 * 1024 * 1024 + 7, data.len() - 1] {
            data[offset] ^= 1;
            std::fs::write(&p, &data).unwrap();
            f.set_modified(orig).unwrap();
            let new = local_extern_hash(&p, dir.path()).unwrap();
            assert_ne!(new, want);
            assert!(!changed.contains(&new));
            changed.push(new);
        }
        let shared = extern_hash(&p).unwrap();
        assert_eq!(shared, format!("f{}", hash_file_bytes(&data)));
        assert_eq!(
            local_extern_hash(&p, dir.path()).unwrap(),
            *changed.last().unwrap()
        );
        assert_eq!(extern_hash(&p).unwrap(), shared);
        std::fs::write(&p, b"small").unwrap();
        assert_eq!(local_extern_hash(&p, dir.path()), extern_hash(&p));
    }

    #[test]
    fn strict_hash_matches_content_and_length_across_buffer_sizes() {
        let dir = std::env::temp_dir().join(format!("jr-strict-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("input");
        for n in [
            0,
            1,
            7,
            8,
            17,
            16383,
            16384,
            16385,
            FILE_HASH_CHUNK - 1,
            FILE_HASH_CHUNK,
            FILE_HASH_CHUNK + 1,
            2 * FILE_HASH_CHUNK + 3,
            8 * FILE_HASH_CHUNK + 1,
        ] {
            let bytes: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &bytes).unwrap();
            let mut expected = H128::new();
            expected.raw(&bytes);
            expected.field(&(bytes.len() as u64).to_le_bytes());
            assert_eq!(file_hash(&path, false), Some(expected.hex()));
            assert_eq!(hash_archive(&bytes[..]), Some(expected.hex()));
            assert_eq!(hash_file_bytes(&bytes), expected.hex());
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(file_hash(&path, false), None);
        assert_eq!(file_hash(&dir, false), None);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn archive_hash_covers_short_reads_and_fails_closed_on_partial_read() {
        use std::io::{Error, Read};
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::other("archive interrupted"))
            }
        }
        let mut bytes = vec![1; FILE_HASH_CHUNK * 3 + 5];
        let first = hash_archive(bytes[..3].chain(&bytes[3..])).unwrap();
        assert_eq!(first, hash_file_bytes(&bytes));
        *bytes.last_mut().unwrap() = 0;
        assert_ne!(first, hash_archive(&bytes[..]).unwrap());
        assert_eq!(hash_archive(bytes.as_slice().chain(Broken)), None);
    }

    /// The key's C library is the host's, read at runtime: a static musl
    /// release build must key a glibc host as glibc, like a glibc build.
    #[test]
    fn libc_family_is_the_hosts() {
        let host_has_glibc_loader = ["/lib", "/lib64", "/usr/lib", "/usr/lib64"]
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("ld-linux"));
        if cfg!(windows) {
            assert!(matches!(detect_libc_family(), "msvc" | "mingw"));
        } else if host_has_glibc_loader {
            assert_eq!(detect_libc_family(), "glibc");
            assert!(host_glibc().is_some_and(|v| v >= (2, 17)));
        }
    }

    #[test]
    fn glibc_needs_are_read_from_the_dynamic_string_table() {
        let d = std::env::temp_dir().join(format!("jr-glibc-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("x.so");
        // Not ELF: needs nothing, even if the bytes look like a version.
        std::fs::write(&f, b"not elf GLIBC_9.99").unwrap();
        assert_eq!(needed_glibc(&f), Some((0, 0)));
        assert_eq!(parse_glibc("2.39.9000"), Some((2, 39)));
        assert!(parse_glibc("x").is_none());
        // The test binary has "GLIBC_9.99" in its data (above) but needs at
        // most the host's glibc, and at least 2.2.5 on x86_64.
        if let (Some(have), Ok(me)) = (host_glibc(), std::env::current_exe()) {
            let need = needed_glibc(&me).unwrap();
            assert!(need >= (2, 2) && need <= have, "{need:?} vs {have:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn extern_keys_hash_dynamic_library_executable_bytes() {
        let d = std::env::temp_dir().join(format!("jr-dynamic-extern-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        // Valid section table for the metadata reader. The trailing native code
        // changes without changing the .rustc section, as can happen when a
        // build script relinks the same Rust proc macro against another C helper.
        let image = |code: u8| {
            let names = b"\0.shstrtab\0.rustc\0";
            let metadata = b"rust-meta";
            let mut bytes = vec![0u8; 256];
            bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
            bytes[0x28..0x30].copy_from_slice(&64u64.to_le_bytes());
            bytes[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
            bytes[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
            bytes[0x3e..0x40].copy_from_slice(&1u16.to_le_bytes());
            for (entry, name, offset, size) in [
                (128usize, 1u32, 256u64, names.len() as u64),
                (192, 11, 256 + names.len() as u64, metadata.len() as u64),
            ] {
                bytes[entry..entry + 4].copy_from_slice(&name.to_le_bytes());
                bytes[entry + 24..entry + 32].copy_from_slice(&offset.to_le_bytes());
                bytes[entry + 32..entry + 40].copy_from_slice(&size.to_le_bytes());
            }
            bytes.extend_from_slice(names);
            bytes.extend_from_slice(metadata);
            bytes.push(code);
            bytes
        };
        for extension in ["so", "dylib"] {
            let a = d.join(format!("liba.{extension}"));
            let b = d.join(format!("libb.{extension}"));
            std::fs::write(&a, image(1)).unwrap();
            std::fs::write(&b, image(2)).unwrap();
            assert_eq!(metadata_bytes(&a), Some(b"rust-meta".to_vec()));
            assert_eq!(metadata_bytes(&a), metadata_bytes(&b));
            let st = stamp(&std::fs::metadata(&a).unwrap());
            xattr_set(&a, "user.justrust.m", &format!("{st}|old-metadata-only"));
            let first = extern_hash(&a).unwrap();
            assert!(first.starts_with('f'));
            assert_ne!(first, "old-metadata-only");
            assert_ne!(Some(first.clone()), extern_hash(&b));
            assert_eq!(Some(first), extern_hash(&a));
            // Compilers replace completed artifacts atomically. A same-size
            // in-place write can share an mtime tick on the hosted filesystem.
            let replacement = d.join(format!("replacement.{extension}"));
            std::fs::write(&replacement, image(2)).unwrap();
            std::fs::rename(&replacement, &a).unwrap();
            assert_eq!(extern_hash(&a), extern_hash(&b));
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_proc_macro_code_changes_hash_and_expansion() {
        use std::process::Command;
        let compiler = paths::find_on_path("rustc", Path::new(""));
        let cc = paths::find_on_path("cc", Path::new(""));
        let ar = paths::find_on_path("ar", Path::new(""));
        let (Some(compiler), Some(cc), Some(ar)) = (compiler, cc, ar) else {
            eprintln!("native proc-macro acceptance requires rustc, cc and ar");
            return;
        };
        let base = std::env::var_os("JCODE_SCRATCH_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let d = base.join(format!("jr-native-proc-key-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("macro.rs"),
            "extern crate proc_macro;\n\
             #[link(name=\"helper\", kind=\"static\")] extern \"C\" { fn native_value() -> i32; }\n\
             #[proc_macro] pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n\
             unsafe { native_value() }.to_string().parse().unwrap() }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("user.rs"),
            "fn main() { println!(\"{}\", native_macro::value!()); }\n",
        )
        .unwrap();
        let run = |command: &mut Command| {
            let result = command.current_dir(&d).output().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            result
        };
        let mut hashes = Vec::new();
        let mut metadata = Vec::new();
        for value in [1, 2] {
            std::fs::write(
                d.join("helper.c"),
                format!("int native_value(void) {{ return {value}; }}\n"),
            )
            .unwrap();
            run(Command::new(&cc).args(["-fPIC", "-c", "helper.c", "-o", "helper.o"]));
            run(Command::new(&ar).args(["crs", "libhelper.a", "helper.o"]));
            let name = format!("libnative_{value}.so");
            run(Command::new(&compiler).args([
                "--edition=2021",
                "--crate-name",
                "native_macro",
                "--crate-type",
                "proc-macro",
                "macro.rs",
                "-L",
                "native=.",
                "-o",
                &name,
            ]));
            let artifact = d.join(&name);
            metadata.push(metadata_bytes(&artifact).unwrap());
            hashes.push(extern_hash(&artifact).unwrap());
            run(Command::new(&compiler).args([
                "--edition=2021",
                "user.rs",
                "--extern",
                &format!("native_macro={name}"),
                "-o",
                "user",
            ]));
            let output = run(&mut Command::new(d.join("user")));
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                value.to_string()
            );
        }
        assert_eq!(
            metadata[0], metadata[1],
            "native helper bytes are absent from Rust metadata"
        );
        assert_ne!(
            hashes[0], hashes[1],
            "different executed macro code must never share a dependent key"
        );
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn large_code_extern_key_matches_serial_content_hash() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = vec![0xab; 8 * FILE_HASH_CHUNK + 7];
        let file = dir.path().join("large.rlib");
        std::fs::write(&file, bytes).unwrap();
        let expected = format!("f{}", hash_file_content(&file).unwrap());
        assert_eq!(extern_hash(&file).as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn extern_archive_keys_include_bundled_object_code() {
        let d = std::env::temp_dir().join(format!("jr-extern-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // An ar archive with a lib.rmeta member and an object file.
        let ar = |obj: &[u8], meta: &[u8]| {
            let mut v = b"!<arch>\n".to_vec();
            for (name, data) in [("x.o/", obj), ("lib.rmeta/", meta)] {
                v.extend(
                    format!(
                        "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                        0,
                        0,
                        0,
                        644,
                        data.len()
                    )
                    .as_bytes(),
                );
                v.extend_from_slice(data);
                if data.len() % 2 == 1 {
                    v.push(b'\n');
                }
            }
            v
        };
        let a = d.join("liba.rlib");
        let b = d.join("libb.rlib");
        std::fs::write(&a, ar(b"object code /home/alice/sysroot", b"rust-meta-1")).unwrap();
        std::fs::write(&b, ar(b"other object code, other paths!", b"rust-meta-1")).unwrap();
        assert_eq!(ar_member(&a, "lib.rmeta").unwrap(), b"rust-meta-1");
        // Same metadata, different object code: different dependent key.
        assert_eq!(metadata_bytes(&a), metadata_bytes(&b));
        let st = stamp(&std::fs::metadata(&a).unwrap());
        for old in ["user.justrust.m", "user.justrust.m2"] {
            xattr_set(&a, old, &format!("{st}|old-metadata-only"));
        }
        let first = extern_hash(&a).unwrap();
        assert!(first.starts_with('f'));
        assert_ne!(first, "old-metadata-only");
        assert_ne!(Some(first.clone()), extern_hash(&b));
        assert_eq!(Some(first), extern_hash(&a));
        // Different metadata: different key (and the memo follows the file).
        std::fs::write(&b, ar(b"other object code, other paths!", b"rust-meta-2")).unwrap();
        assert_ne!(extern_hash(&a), extern_hash(&b));
        // Unparsable: whole-content fallback, still distinct.
        let c = d.join("libc.rlib");
        std::fs::write(&c, b"garbage").unwrap();
        assert!(extern_hash(&c).unwrap().starts_with('f'));
        // A real executable without a .rustc section: the parser must say
        // so rather than misread.
        if let Ok(me) = std::env::current_exe()
            && cfg!(target_os = "linux")
        {
            assert!(elf_section(&me, ".text").is_some());
            assert!(elf_section(&me, ".rustc").is_none());
        }
        if let Ok(me) = std::env::current_exe()
            && cfg!(target_os = "macos")
        {
            assert!(macho_section(&me, "__TEXT", "__text").is_some());
            assert!(macho_section(&me, "__DATA", ".rustc").is_none());
            assert!(elf_section(&me, ".text").is_none());
        }
        if let Ok(me) = std::env::current_exe()
            && cfg!(windows)
        {
            assert!(pe_section(&me, ".text").is_some_and(|t| !t.is_empty()));
            assert!(pe_section(&me, ".rustc").is_none());
            assert!(elf_section(&me, ".text").is_none());
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cargo_home_is_not_keyed() {
        assert!(!keyed_env("CARGO_HOME"));
        assert!(!keyed_env("CARGO_TARGET_DIR"));
        assert!(!keyed_env("CARGO_BUILD_JOBS"));
        for k in [
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_INCREMENTAL",
            "CARGO_PROFILE_RELEASE_OPT_LEVEL",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "CARGO_TARGET_APPLIES_TO_HOST",
            "CARGO_ZIGBUILD_ZIG_PATH",
            "CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST",
        ] {
            assert!(!keyed_env(k), "{k}");
        }
        assert!(!keyed_env("CARGO_RESOLVER_FEATURE_UNIFICATION"));
        assert!(keyed_env("CARGO_MANIFEST_DIR"));
        assert!(keyed_env("RUSTC_BOOTSTRAP"));
        assert!(keyed_env("CARGO_PKG_NAME"));
        assert!(keyed_env("CARGO_ENCODED_RUSTFLAGS"));
    }

    #[test]
    fn user_keyed_env_names_only_what_cargo_does_not_set() {
        let e = |k: &str| (k.to_owned(), "x".to_owned());
        let cargo = [
            "CARGO_PKG_NAME",
            "CARGO_CRATE_NAME",
            "CARGO_MANIFEST_DIR",
            "OUT_DIR",
            "CARGO_RESOLVER_FEATURE_UNIFICATION",
            "CARGO_ENCODED_RUSTFLAGS",
            "PATH",
            "HOME",
            "CARGO_BUILD_JOBS",
        ];
        let env: Vec<_> = cargo.iter().map(|k| e(k)).collect();
        assert!(user_keyed_env(&env).is_empty());
        let mut env2 = env.clone();
        env2.extend([
            e("LIBRARY_PATH"),
            // Neither cargo nor rustc read this; rustc bootstrap sets it only
            // for file! determinism, so keying it splits ordinary builds.
            ("CARGO_RUSTC_CURRENT_DIR".into(), "/private/cwd".into()),
            // A project's `[env]` pointing at its own checkout: not in a
            // dependency's key, so it cannot have split it.
            ("CARGO_WORKSPACE_DIR".into(), "/private/cwd/".into()),
            e("CARGO_PROFILE_DEV_DEBUG"),
            e("RUSTC_ICE"),
            e("LIBRARY_PATH"),
        ]);
        assert_eq!(user_keyed_env(&env2), ["LIBRARY_PATH", "RUSTC_ICE"]);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn rlib_keys_ignore_linker_but_linked_types_do_not() {
        let n = Norm::new(Path::new("/a/t1/debug")).unwrap();
        let key = |v: &[&str]| {
            let mut h = H128::new();
            key_args(&s(v), &n, Path::new("/nonexistent-cwd"), &mut h).unwrap();
            h.hex()
        };
        let lib = ["--crate-type", "lib", "-C", "opt-level=0"];
        assert_eq!(
            key(&lib),
            key(&[
                "--crate-type",
                "lib",
                "-C",
                "linker=/x/ld",
                "-C",
                "opt-level=0"
            ])
        );
        assert_eq!(
            key(&["--crate-type=rlib", "-Clinker=/x/ld"]),
            key(&["--crate-type=rlib", "-Clinker=/y/ld"])
        );
        // Link args are also ignored for rlib and metadata-only check invocations.
        assert_eq!(
            key(&lib),
            key(&[
                "--crate-type",
                "lib",
                "-C",
                "link-arg=-fuse-ld=mold",
                "-C",
                "link-args=-Wl,--as-needed",
                "-C",
                "opt-level=0"
            ])
        );
        assert_eq!(
            key(&[
                "--crate-type",
                "proc-macro",
                "--emit=dep-info,metadata",
                "-C",
                "linker=/x/ld",
                "-C",
                "link-arg=-fuse-ld=mold"
            ]),
            key(&["--crate-type", "proc-macro", "--emit=dep-info,metadata"])
        );
        assert_ne!(
            key(&["--crate-type", "proc-macro", "-C", "linker=/x/ld"]),
            key(&["--crate-type", "proc-macro", "-C", "linker=/y/ld"])
        );
        assert_ne!(
            key(&["--crate-type", "proc-macro", "-C", "link-arg=-fuse-ld=lld"]),
            key(&["--crate-type", "proc-macro", "-C", "link-arg=-fuse-ld=mold"])
        );
        // -Zthreads never changes output artifacts for any crate type.
        assert_eq!(
            key(&lib),
            key(&["--crate-type", "lib", "-Zthreads=8", "-C", "opt-level=0"])
        );
        assert_eq!(
            key(&lib),
            key(&[
                "--crate-type",
                "lib",
                "-Z",
                "threads=4",
                "-C",
                "opt-level=0"
            ])
        );
        assert_eq!(
            key(&["--crate-type", "proc-macro"]),
            key(&["--crate-type", "proc-macro", "-Zthreads=4"])
        );
        // Metadata-only check keys ignore -C codegen-units= and -C strip=, while linked keys keep them.
        assert_eq!(
            key(&["--crate-type", "lib", "--emit=dep-info,metadata"]),
            key(&[
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata",
                "-C",
                "codegen-units=256",
                "-C",
                "strip=debuginfo"
            ])
        );
        assert_ne!(
            key(&["--crate-type", "lib", "--emit=dep-info,metadata,link"]),
            key(&[
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "-C",
                "codegen-units=256"
            ])
        );
        assert_ne!(
            key(&["--crate-type", "lib", "--emit=dep-info,metadata,link"]),
            key(&[
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "-C",
                "strip=debuginfo"
            ])
        );
        assert_ne!(
            key(&[
                "--crate-type",
                "lib",
                "--crate-type",
                "cdylib",
                "-C",
                "linker=/x"
            ]),
            key(&[
                "--crate-type",
                "lib",
                "--crate-type",
                "cdylib",
                "-C",
                "linker=/y"
            ])
        );
    }

    #[test]
    fn normalizes_profile_and_target_dirs() {
        let n = Norm::new(Path::new("/a/t1/debug")).unwrap();
        assert_eq!(
            n.norm("dependency=/a/t1/debug/deps"),
            format!("dependency={PROFILE_TOKEN}/deps")
        );
        assert_eq!(n.norm("/a/t1"), TARGET_TOKEN);
        assert_eq!(n.norm("/home/x/.cargo/src"), "/home/x/.cargo/src");
        let m = Norm::new(Path::new("/b/other/justrust-slots/3/debug")).unwrap();
        let a = n.norm("-L dependency=/a/t1/debug/deps");
        assert_eq!(
            m.denorm(&a),
            "-L dependency=/b/other/justrust-slots/3/debug/deps"
        );
    }

    #[test]
    fn explicit_target_keys_relocate_both_profiles_but_still_bind_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let triple = "x86_64-unknown-linux-gnu";
        for (suffix, joined) in [
            ("deps", false),
            ("build/example/1234567890abcdef/out", true),
        ] {
            let plan = |name: &str, target: &str, opt: &str, content: &[u8]| {
                let root = tmp.path().join(name);
                let host = root.join("release");
                let profile = root.join(target).join("release");
                let out = profile.join(suffix);
                let search = format!("dependency={}", host.join(suffix).display());
                std::fs::create_dir_all(&host).unwrap();
                let tool = host.join("libderive.so");
                std::fs::write(&tool, content).unwrap();
                let mut args = s(&[
                    "--crate-name",
                    "example",
                    "src/lib.rs",
                    "--crate-type=lib",
                    "--emit=dep-info,metadata,link",
                    "-Cextra-filename=-abcd",
                    "--out-dir",
                    out.to_str().unwrap(),
                    "--extern",
                    &format!("derive={}", tool.display()),
                    opt,
                ]);
                if joined {
                    args.extend([format!("--target={target}"), format!("-L{search}")]);
                } else {
                    args.extend(s(&["--target", target, "-L", &search]));
                }
                let args: Vec<_> = args.into_iter().map(OsString::from).collect();
                let env = [(
                    "OUT_DIR".into(),
                    profile.join("build/pkg/out").display().to_string(),
                )];
                plan_with(Path::new("rustc"), &args, &env, None).unwrap()
            };
            let a = plan("a", triple, "-Copt-level=3", b"one");
            let b = plan("longer-b", triple, "-Copt-level=3", b"one");
            assert_eq!(a.base, b.base, "{suffix}");
            assert_eq!(Path::new(&a.norm.target), tmp.path().join("a"));
            let adjacent = format!("native={}-sdk/lib", a.norm.target);
            assert_eq!(a.norm.norm(&adjacent), adjacent);
            assert_eq!(
                b.norm.denorm(&a.norm.norm(a.out_dir.to_str().unwrap())),
                b.out_dir.to_str().unwrap()
            );
            let host = tmp.path().join("a/release/libderive.so");
            assert!(!target_refs_are_inputs(
                host.as_os_str().as_encoded_bytes(),
                &a.norm.target,
                &[]
            ));
            assert_ne!(
                a.base,
                plan("c", "aarch64-unknown-linux-gnu", "-Copt-level=3", b"one").base
            );
            assert_ne!(a.base, plan("d", triple, "-Copt-level=2", b"one").base);
            assert_ne!(a.base, plan("e", triple, "-Copt-level=3", b"two").base);
        }
    }

    #[test]
    fn explicit_target_needs_the_matching_cargo_host_search_dir() {
        let target = "aarch64-unknown-linux-gnu";
        let root = std::env::temp_dir().join("out");
        let out = root.join(target).join("debug").join("deps");
        let host = format!("dependency={}", root.join("debug").join("deps").display());
        for (triple, args) in [
            (None, s(&["-L", &host])),
            (Some("other"), s(&["-L", &host])),
            (Some(target), vec![]),
            (Some(target), s(&["-L", &format!("{host}-other")])),
            (
                Some(target),
                s(&["-L", &host.replace("dependency=", "native=")]),
            ),
        ] {
            let norm = Norm::for_rustc(&out, triple, &args).unwrap();
            assert!(!norm.split_target);
            assert_eq!(norm.norm(&host), host);
        }
    }

    #[test]
    fn cargo_home_is_portable_across_machines() {
        let a = Norm::with_cargo_home(Path::new("/w/t/debug"), Path::new("/home/alice/.cargo"))
            .unwrap();
        let b = Norm::with_cargo_home(Path::new("/x/y/debug"), Path::new("/opt/cargo/")).unwrap();
        let src = "/home/alice/.cargo/registry/src/idx/serde-1.0.0/src/lib.rs";
        let n = a.norm(src);
        assert_eq!(
            n,
            format!("{CARGO_HOME_TOKEN}/registry/src/idx/serde-1.0.0/src/lib.rs")
        );
        assert_eq!(
            n,
            b.norm("/opt/cargo/registry/src/idx/serde-1.0.0/src/lib.rs")
        );
        assert_eq!(
            b.denorm(&n),
            "/opt/cargo/registry/src/idx/serde-1.0.0/src/lib.rs"
        );
        // Both kinds of path in one string.
        let mixed = a.norm("-L dependency=/w/t/debug/deps /home/alice/.cargo/x");
        assert_eq!(
            b.denorm(&mixed),
            "-L dependency=/x/y/debug/deps /opt/cargo/x"
        );
        // A target dir inside the cargo home disables the cargo token.
        let c = Norm::with_cargo_home(Path::new("/c/target/debug"), Path::new("/c")).unwrap();
        assert!(c.cargo.is_none());
    }

    #[test]
    fn finds_profile_dir() {
        assert_eq!(
            profile_dir(Path::new("/t/debug/deps")).unwrap(),
            Path::new("/t/debug")
        );
        assert_eq!(
            profile_dir(Path::new("/t/debug/build/serde-abc")).unwrap(),
            Path::new("/t/debug")
        );
        assert!(profile_dir(Path::new("/t/debug/examples")).is_none());
        // New build-dir layout (pinned nightly cargo): every unit's out dir.
        assert_eq!(
            profile_dir(Path::new("/t/debug/build/serde_json/8ada6c1221654e94/out")).unwrap(),
            Path::new("/t/debug")
        );
        assert_eq!(
            profile_dir(Path::new(
                "/t/debug/build/aho-corasick/054c51e9873a2c10/out"
            ))
            .unwrap(),
            Path::new("/t/debug")
        );
        // Classic build-script OUT_DIR is not an rustc out dir.
        assert!(profile_dir(Path::new("/t/debug/build/serde-abc/out")).is_none());
        assert!(profile_dir(Path::new("/t/debug/build/x/not-a-hash/out")).is_none());
    }

    #[test]
    fn finds_build_script_profile_dir() {
        assert_eq!(
            build_script_profile_dir(Path::new("/t/debug/build/serde-abc/out")).unwrap(),
            Path::new("/t/debug")
        );
        assert_eq!(
            build_script_profile_dir(Path::new("/t/debug/build/serde/4e5510cdae32d8e3/out"))
                .unwrap(),
            Path::new("/t/debug")
        );
        assert!(build_script_profile_dir(Path::new("/t/debug/build/serde-abc")).is_none());
        assert!(build_script_profile_dir(Path::new("/t/debug/x/serde/zz/out")).is_none());
    }

    /// The new layout keys the same as the classic one: the profile dir is
    /// the placeholder, so two target dirs share entries.
    #[test]
    fn new_layout_out_dir_normalizes() {
        let a = Path::new("/a/t1/debug/build/itoa/6a6d3f3d53caa1d6/out");
        let b = Path::new("/b/t2/debug/build/itoa/6a6d3f3d53caa1d6/out");
        let na = Norm::new(&profile_dir(a).unwrap()).unwrap();
        let nb = Norm::new(&profile_dir(b).unwrap()).unwrap();
        assert_eq!(na.norm(a.to_str().unwrap()), nb.norm(b.to_str().unwrap()));
    }

    #[test]
    fn only_plain_outputs_are_cacheable() {
        let base = s(&[
            "--crate-name",
            "libc",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-5f4f",
            "--out-dir",
            "/t/debug/deps",
        ]);
        assert!(shape(&base).is_some());
        let with = |extra: &[&str]| {
            let mut v = base.clone();
            v.extend(s(extra));
            shape(&v)
        };
        assert!(with(&["-C", "incremental=/t/inc"]).is_none());
        assert!(with(&["--print", "cfg"]).is_none());
        assert!(with(&["--crate-type", "cdylib"]).is_none());
        let mut no_dep_info = base.clone();
        no_dep_info[5] = "--emit=metadata".into();
        assert!(shape(&no_dep_info).is_none());
        let mut emit_path = base.clone();
        emit_path[5] = "--emit=dep-info,link=/x/y".into();
        assert!(shape(&emit_path).is_none());
        // New layout build script: no extra-filename, own unit out dir.
        let bs = |out: &str| {
            shape(&s(&[
                "--crate-name",
                "build_script_build",
                "build.rs",
                "--crate-type",
                "bin",
                "--emit=dep-info,link",
                "--out-dir",
                out,
            ]))
        };
        assert!(bs("/t/debug/build/serde/c95beadfc4874447/out").is_some());
        assert!(bs("/t/debug/deps").is_none());
        assert!(bs("/t/debug/build/serde-c95beadfc4874447").is_none());
    }

    fn cpu_flag_plan(extra: &[&str], local: bool) -> Option<Plan> {
        let dir = std::env::temp_dir().join("jr-depcache-cpu-plan");
        let mut args: Vec<OsString> = s(&[
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Cextra-filename=-abcd",
            "--out-dir",
            dir.join("target/debug/deps").to_str().unwrap(),
        ])
        .into_iter()
        .map(OsString::from)
        .collect();
        args.extend(extra.iter().map(OsString::from));
        let original = args.clone();
        let key = local.then(|| LocalKey {
            root: dir.join("localcache"),
            salt: Vec::new(),
            cwd: None,
            portable: false,
        });
        let plan = plan_with(Path::new("rustc"), &args, &[], key);
        assert_eq!(
            args, original,
            "planning must not rewrite cargo's arguments"
        );
        plan
    }

    /// `[env]` variables a project points at its own checkout do not split
    /// dependency keys between checkouts. Local units still key them.
    #[test]
    fn workspace_config_env_does_not_split_dependency_keys() {
        let dir = std::env::temp_dir().join("jr-depcache-wsenv-plan");
        let args: Vec<OsString> = s(&[
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Cextra-filename=-abcd",
            "--out-dir",
            dir.join("target/debug/deps").to_str().unwrap(),
        ])
        .into_iter()
        .map(OsString::from)
        .collect();
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let plan = |e: &[(&str, &str)], local: bool| {
            let key = local.then(|| LocalKey {
                root: dir.join("localcache"),
                salt: Vec::new(),
                cwd: None,
                portable: false,
            });
            plan_with(Path::new("rustc"), &args, &env(e), key).unwrap()
        };
        let none = plan(&[], false);
        // Absolute on every platform: `/checkouts/a` has no drive on Windows.
        let (checkout_a, checkout_b) = (dir.join("checkouts/a"), dir.join("checkouts/b"));
        let (checkout_a, checkout_b) = (checkout_a.to_str().unwrap(), checkout_b.to_str().unwrap());
        for name in ["CARGO_RUSTC_CURRENT_DIR", "CARGO_WORKSPACE_DIR"] {
            assert!(workspace_config_env(name) && keyed_env(name) && !dep_keyed_env(name));
            let a = plan(&[(name, checkout_a)], false);
            let b = plan(&[(name, checkout_b)], false);
            assert_eq!(a.base, b.base, "{name}");
            assert_eq!(a.base, none.base, "{name}");
            // The value is kept for the store-time output check.
            assert_eq!(a.unkeyed_env, env(&[(name, checkout_a)]));
            // Local units key it, and need no check.
            let (la, lb) = (
                plan(&[(name, checkout_a)], true),
                plan(&[(name, checkout_b)], true),
            );
            assert_ne!(la.base, lb.base, "{name}");
            assert!(la.unkeyed_env.is_empty());
        }
        assert!(none.unkeyed_env.is_empty());
        // Other variables still split dependency keys.
        assert_ne!(plan(&[("CARGO_PKG_NAME", "y")], false).base, none.base);
        assert!(dep_keyed_env("CARGO_MANIFEST_DIR") && !dep_keyed_env("CARGO_BUILD_JOBS"));
        // No check where the key already names the checkout (a vendored
        // source's working dir is inside it), or for a relative value.
        let cwd = std::env::current_dir().unwrap();
        let inside = plan(&[("CARGO_WORKSPACE_DIR", cwd.to_str().unwrap())], false);
        assert!(inside.unkeyed_env.is_empty());
        let relative = plan(&[("CARGO_WORKSPACE_DIR", "")], false);
        assert!(relative.unkeyed_env.is_empty());
    }

    #[test]
    fn native_cpu_bypasses_dependency_and_local_plans() {
        // rustc supports both option-name spellings and all four flag forms.
        // Any occurrence bypasses, even if a later setting overrides it.
        let cases: &[&[&str]] = &[
            &["-C", "target-cpu=native"],
            &["-Ctarget-cpu=native"],
            &["--codegen", "target-cpu=native"],
            &["--codegen=target-cpu=native"],
            &["-C", "target_cpu=native"],
            &["-Ctarget_cpu=native"],
            &["--codegen", "target_cpu=native"],
            &["--codegen=target_cpu=native"],
            &["-Ctarget-cpu=native", "-Ctarget-cpu=x86-64"],
            &["-Ctarget-cpu=x86-64", "--codegen=target_cpu=native"],
            &["-Ctarget-cpu=native", "-Ctarget-feature=+sse2"],
            &["-Ctarget-cpu=native", "-Cincremental=/unused/incremental"],
        ];
        let mut cacheable = Vec::new();
        for local in [false, true] {
            assert!(cpu_flag_plan(&[], local).is_some());
            for case in cases {
                if cpu_flag_plan(case, local).is_some() {
                    cacheable.push((local, *case));
                }
            }
        }
        assert!(
            cacheable.is_empty(),
            "native CPU plans accepted: {cacheable:?}"
        );
    }

    #[test]
    fn response_files_bypass_dependency_and_local_plans() {
        let file = std::env::temp_dir().join(format!("jr-native-args-{}", std::process::id()));
        std::fs::write(&file, "-C\ntarget-cpu=native\n").unwrap();
        let arg = format!("@{}", file.display());
        // Real rustc expands the hidden native flag before parsing options.
        let out = std::process::Command::new("rustc")
            .args([&arg, "--print", "cfg"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut cacheable = Vec::new();
        for local in [false, true] {
            assert!(cpu_flag_plan(&[], local).is_some());
            for extra in [
                vec![arg.as_str()],
                vec!["@missing-args"],
                vec!["-C", "@missing-args"],
                vec!["-Zshell-argfiles", "@shell:args"],
            ] {
                if cpu_flag_plan(&extra, local).is_some() {
                    cacheable.push((local, extra));
                }
            }
        }
        std::fs::remove_file(&file).unwrap();
        assert!(
            cacheable.is_empty(),
            "opaque response-file plans accepted: {cacheable:?}"
        );
    }

    #[test]
    fn explicit_cpu_and_inert_native_text_remain_cacheable() {
        let cases: &[&[&str]] = &[
            &[],
            &["-C", "target-cpu=x86-64"],
            &["-Ctarget_cpu=x86-64"],
            &["--codegen", "target-cpu=x86-64"],
            &["--codegen=target_cpu=x86-64"],
            &["-Ctarget-feature=+sse2"],
            &["--cfg=cpu=\"native\""],
            &["-Clink-arg=target-cpu=native"],
            &["--cfg=arg=\"@not-an-argfile\""],
            &["--remap-path-prefix=/native=/portable"],
        ];
        for local in [false, true] {
            for case in cases {
                assert!(
                    cpu_flag_plan(case, local).is_some(),
                    "local={local}: {case:?}"
                );
            }
        }
    }

    #[test]
    fn nonnative_long_codegen_flags_remain_keyed() {
        for local in [false, true] {
            for name in ["target-cpu", "target_cpu"] {
                let generic = format!("{name}=x86-64");
                let tuned = format!("{name}=x86-64-v2");
                let generic_eq = format!("--codegen={generic}");
                let tuned_eq = format!("--codegen={tuned}");
                for (a, b) in [
                    (
                        vec!["--codegen", generic.as_str()],
                        vec!["--codegen", tuned.as_str()],
                    ),
                    (vec![generic_eq.as_str()], vec![tuned_eq.as_str()]),
                ] {
                    let a = cpu_flag_plan(&a, local).unwrap();
                    let b = cpu_flag_plan(&b, local).unwrap();
                    assert_ne!(a.base, b.base, "local={local}: {name}");
                }
            }
        }
    }

    #[test]
    fn native_and_response_file_bypasses_compile_with_original_args() {
        let dir = std::env::temp_dir().join(format!("jr-native-compile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("lib.rs");
        std::fs::write(&source, "pub fn answer() -> u32 { 42 }\n").unwrap();
        let file = dir.join("args");
        std::fs::write(&file, "--codegen=target_cpu=native\n").unwrap();
        let response = format!("@{}", file.display());
        for (name, flag) in [
            ("native", "-Ctarget-cpu=native"),
            ("response", response.as_str()),
        ] {
            let out_dir = dir.join(name).join("target/debug/deps");
            std::fs::create_dir_all(&out_dir).unwrap();
            let args: Vec<OsString> = s(&[
                "--crate-name",
                "x",
                source.to_str().unwrap(),
                "--crate-type=lib",
                "--emit=dep-info,metadata,link",
                "-Cextra-filename=-abcd",
                "--out-dir",
                out_dir.to_str().unwrap(),
                flag,
            ])
            .into_iter()
            .map(OsString::from)
            .collect();
            let original = args.clone();
            for local in [false, true] {
                let key = || {
                    local.then(|| LocalKey {
                        root: dir.join("localcache"),
                        salt: Vec::new(),
                        cwd: None,
                        portable: false,
                    })
                };
                assert!(
                    plan_with(Path::new("rustc"), &args[..args.len() - 1], &[], key()).is_some()
                );
                assert!(plan_with(Path::new("rustc"), &args, &[], key()).is_none());
                assert_eq!(args, original);
            }
            // The bypass must still let the compiler succeed with exactly the
            // argv cargo supplied, with no cache remaps or CPU substitutions.
            let out = std::process::Command::new("rustc")
                .args(&args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            for output in ["libx-abcd.rlib", "libx-abcd.rmeta", "x-abcd.d"] {
                assert!(out_dir.join(output).is_file(), "{name}: {output}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn base_key_ignores_target_dir_but_not_flags() {
        let dir = std::env::temp_dir().join(format!("jr-depcache-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = |t: &str, opt: &str| {
            let n = Norm::new(&dir.join(t).join("debug")).unwrap();
            let p = dir.join(t).join("debug/deps");
            let args = s(&[
                "--crate-name",
                "x",
                "-C",
                opt,
                "-L",
                &format!("dependency={}", p.display()),
                "--diagnostic-width=80",
            ]);
            let mut h = H128::new();
            key_args(&args, &n, &dir, &mut h).unwrap();
            h.hex()
        };
        assert_eq!(key("t1", "opt-level=0"), key("t2", "opt-level=0"));
        assert_ne!(key("t1", "opt-level=0"), key("t1", "opt-level=1"));
    }

    #[cfg(unix)]
    #[test]
    fn remaps_make_keys_independent_of_cargo_home_and_symlinks() {
        let dir = std::env::temp_dir().join(format!("jr-depcache-remap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real_registry = dir.join("shared-registry");
        std::fs::create_dir_all(&real_registry).unwrap();
        // Home a: plain cargo home. Home b: registry is a symlink elsewhere.
        std::fs::create_dir_all(dir.join("a/.cargo/registry")).unwrap();
        std::fs::create_dir_all(dir.join("b/.cargo")).unwrap();
        std::os::unix::fs::symlink(&real_registry, dir.join("b/.cargo/registry")).unwrap();
        let args = s(&["--crate-name", "x"]);
        let remaps = |home: &str, t: &str| {
            let n =
                Norm::with_cargo_home(&dir.join(t).join("debug"), &dir.join(home).join(".cargo"))
                    .unwrap();
            remap_args(&args, &n)
        };
        let (ra, rb) = (remaps("a", "t1"), remaps("b", "t2"));
        // Same shape on every machine: cargo home, registry, git, target.
        assert_eq!(ra.len(), 4, "{ra:?}");
        assert_eq!(rb.len(), 4, "{rb:?}");
        assert!(rb[1].starts_with(&format!(
            "--remap-path-prefix={}=",
            real_registry.canonicalize().unwrap().display()
        )));
        let dests = |r: &[String]| -> Vec<String> {
            r.iter()
                .map(|a| a.rsplit_once('=').unwrap().1.to_owned())
                .collect()
        };
        assert_eq!(dests(&ra), dests(&rb));
        assert!(rb.last().unwrap().ends_with(&format!("={REMAPPED_TARGET}")));
        let key = |r: &[String]| {
            let mut h = H128::new();
            key_remaps(r, &mut h);
            h.hex()
        };
        assert_eq!(key(&ra), key(&rb));
        // The resolved registry path normalizes to the same placeholder.
        let nb = Norm::with_cargo_home(&dir.join("t2/debug"), &dir.join("b/.cargo")).unwrap();
        let na = Norm::with_cargo_home(&dir.join("t1/debug"), &dir.join("a/.cargo")).unwrap();
        let real = real_registry.canonicalize().unwrap();
        assert_eq!(
            nb.norm(&format!("{}/src/x", real.display())),
            na.norm(&format!(
                "{}/registry/src/x",
                dir.join("a/.cargo").display()
            ))
        );
        // The caller remaps itself: nothing added.
        let own = s(&["--remap-path-prefix=/x=/y"]);
        let n = Norm::new(&dir.join("t1/debug")).unwrap();
        assert!(remap_args(&own, &n).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_dep_info() {
        let d = "/t/debug/deps/x-1.d: src/lib.rs /t/debug/build/x-2/out/gen\\ x.rs\n\n\
                 src/lib.rs:\n\n# env-dep:CARGO_PKG_NAME=x\n# env-dep:FOO\n";
        let (files, env) = parse_dep_info(d);
        assert_eq!(files, vec!["src/lib.rs", "/t/debug/build/x-2/out/gen x.rs"]);
        assert_eq!(env, vec!["CARGO_PKG_NAME", "FOO"]);
    }

    #[test]
    fn dep_info_keeps_first_seen_order_across_index_transition() {
        let names: Vec<_> = (0..23).rev().map(|i| format!("src/{i} x.rs")).collect();
        let escaped: Vec<_> = names.iter().map(|s| s.replace(' ', "\\ ")).collect();
        let d = format!(
            "a: {}\nb: {}\nc: {}\n# env-dep:B=first\n# env-dep:A\n# env-dep:B=last\n",
            escaped[..15].join(" "),
            escaped.join(" "),
            escaped.iter().rev().cloned().collect::<Vec<_>>().join(" ")
        );
        let (files, env) = parse_dep_info(&d);
        assert_eq!(files, names);
        assert_eq!(env, ["B", "A"]);
    }

    #[test]
    fn target_paths_only_allowed_as_input_file_names() {
        let inputs = vec!["/t/debug/build/x-1/out/gen.rs".to_string()];
        let ok = b"\x00/t/debug/build/x-1/out/gen.rs\x01 and /home/src/lib.rs";
        assert!(target_refs_are_inputs(ok, "/t", &inputs));
        assert!(target_refs_are_inputs(
            b"no paths /tmp/x",
            "/t/debug-not",
            &inputs
        ));
        // env!("OUT_DIR") as a value: the bare dir is not an input.
        let bare = b"\x00/t/debug/build/x-1/out\x00";
        assert!(!target_refs_are_inputs(bare, "/t", &inputs));
        // A longer path that only shares the input's prefix.
        let longer = b"/t/debug/build/x-1/out/gen.rs.bak";
        assert!(!target_refs_are_inputs(longer, "/t", &inputs));
        assert!(!target_refs_are_inputs(b"/t/debug/deps", "/t", &[]));
    }

    #[test]
    fn path_refs_match_every_byte_offset_including_overlaps() {
        let bytes = b"\xff/x/x/x\0////aaaab\xff/x/x";
        for start in 0..=bytes.len() {
            for end in start..=bytes.len() {
                let needle = &bytes[start..end];
                let expected = (0..bytes.len())
                    .map(|i| &bytes[i..])
                    .filter(|rest| !needle.is_empty() && rest.starts_with(needle));
                assert!(path_refs(bytes, needle).eq(expected), "{needle:?}");
            }
        }
        let allowed = ["/x/x/x".to_owned()];
        assert!(!target_refs_are_inputs(b"/x/x/x", "/x/x", &allowed));
        assert!(names_path_outside(b"/x/x/x", "/x/x/", "/x/x/x"));
        assert!(target_refs_are_inputs(bytes, "", &[]));
    }

    #[test]
    fn path_guards_keep_distinct_file_and_directory_boundaries() {
        let inputs = ["/t/a".to_owned()];
        for c in 0..=u8::MAX {
            let bytes = [b'/', b't', b'/', b'a', c];
            let longer_name = c.is_ascii_alphanumeric() || b"._-+".contains(&c);
            assert_eq!(
                target_refs_are_inputs(&bytes, "/t", &inputs),
                !longer_name && c != b'/'
            );
            assert_eq!(names_path_outside(&bytes, "/t/a", "/other"), !longer_name);
        }
    }

    /// A dependency output carrying an unkeyed workspace path it did not
    /// declare reading is not stored. A declared read is, with its value.
    #[test]
    fn undeclared_unkeyed_workspace_path_is_not_stored() {
        let dir = std::env::temp_dir().join(format!("jr-depcache-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ws = dir.join("app");
        let deps = dir.join("app/target/debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(dir.join("src.rs"), "pub fn f() {}").unwrap();
        let plan = |cache: &str| Plan {
            base: "b".repeat(32),
            out_dir: deps.clone(),
            extra: "-abc".into(),
            crate_name: "x".into(),
            cwd: dir.clone(),
            norm: Norm::new(deps.parent().unwrap()).unwrap(),
            root: dir.join(cache),
            extra_args: Vec::new(),
            unkeyed_env: vec![("JR_TEST_WS_DIR".into(), ws.display().to_string())],
        };
        let write = |rmeta: String, declared: &str| {
            std::fs::write(
                deps.join("x-abc.d"),
                format!(
                    "{0}/x-abc.d: {1}\n\n{1}:\n{declared}",
                    deps.display(),
                    dir.join("src.rs").display()
                ),
            )
            .unwrap();
            std::fs::write(deps.join("libx-abc.rmeta"), rmeta).unwrap();
        };
        // Not named at all, or only as a longer sibling name.
        write(format!("{0}2/x {0}-old/y", ws.display()), "");
        assert!(plan("c1").store(0.0, 1.0, &[]).is_some());
        // Named, undeclared.
        write(format!("{}/fixtures", ws.display()), "");
        assert!(plan("c2").store(0.0, 1.0, &[]).is_none());
        write(ws.display().to_string(), "");
        assert!(plan("c2").store(0.0, 1.0, &[]).is_none());
        assert!(!dir.join("c2/m").exists());
        // Named and declared (`env!`): the entry records the dependence.
        write(
            format!("{}/fixtures", ws.display()),
            "# env-dep:JR_TEST_WS_DIR\n",
        );
        let line = plan("c3").store(0.0, 1.0, &[]).unwrap();
        let e: Entry = serde_json::from_str(&line).unwrap();
        assert_eq!(e.env, [("JR_TEST_WS_DIR".to_owned(), None)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_path_outside_ignores_the_target_dir_and_longer_names() {
        let t = "/w/app/target";
        assert!(names_path_outside(b"x /w/app/src/a.rs", "/w/app", t));
        assert!(names_path_outside(b"/w/app\0", "/w/app/", t));
        assert!(names_path_outside(b"/w/app", "/w/app", t));
        assert!(!names_path_outside(b"/w/app/target/debug", "/w/app", t));
        assert!(!names_path_outside(
            b"/w/app2/src /w/app-old /w/ap",
            "/w/app",
            t
        ));
        assert!(!names_path_outside(b"anything /", "/", t));
        assert!(names_path_outside(b"/w/app/target/x /w/app/y", "/w/app", t));
    }

    /// Store a fake compile from one target dir, restore into another, and
    /// check that a changed source, a corrupt manifest, or missing cached
    /// files all miss instead of restoring something wrong.
    #[test]
    fn round_trip_and_fail_open() {
        let dir = std::env::temp_dir().join(format!("jr-depcache-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src.rs");
        std::fs::create_dir_all(dir.join("t1/debug/deps")).unwrap();
        std::fs::create_dir_all(dir.join("t2/debug/deps")).unwrap();
        std::fs::write(&src, "pub fn f() {}").unwrap();
        let mk = |t: &str| {
            let out_dir = dir.join(t).join("debug/deps");
            Plan {
                base: "b".repeat(32),
                out_dir: out_dir.clone(),
                extra: "-abc".into(),
                crate_name: "x".into(),
                cwd: dir.clone(),
                norm: Norm::new(out_dir.parent().unwrap()).unwrap(),
                root: dir.join("cache"),
                extra_args: Vec::new(),
                unkeyed_env: Vec::new(),
            }
        };
        let p1 = mk("t1");
        let deps1 = &p1.out_dir;
        std::fs::write(
            deps1.join("x-abc.d"),
            format!("{0}/x-abc.d: {1}\n\n{1}:\n", deps1.display(), src.display()),
        )
        .unwrap();
        std::fs::write(deps1.join("libx-abc.rmeta"), b"rmeta").unwrap();
        let notice = format!(
            r#"{{"$message_type":"artifact","artifact":"{}/libx-abc.rmeta","emit":"metadata"}}"#,
            deps1.display()
        );
        p1.store(0.0, 2.5, &[notice.into_bytes()]).unwrap();

        let p2 = mk("t2");
        let mut err = Vec::new();
        let hit = p2.restore(&mut err).expect("hit");
        assert_eq!(hit.saved_secs, 2.5);
        let stored = std::fs::read_to_string(p2.manifest()).unwrap();
        assert_eq!(stored.lines().last().unwrap(), hit.line);
        assert_eq!(entry_out(&hit.line).as_deref(), Some(hit.out.as_str()));
        let deps2 = &p2.out_dir;
        assert_eq!(
            std::fs::read(deps2.join("libx-abc.rmeta")).unwrap(),
            b"rmeta"
        );
        let d2 = std::fs::read_to_string(deps2.join("x-abc.d")).unwrap();
        assert!(d2.starts_with(&format!("{}/x-abc.d", deps2.display())));
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains(&format!("{}/libx-abc.rmeta", deps2.display())));

        // An entry needing a newer glibc than this host has is skipped.
        if host_glibc().is_some() {
            let mp = p2.root.join("o").join(&hit.out).join("meta.json");
            let orig = std::fs::read(&mp).unwrap();
            let mut v: serde_json::Value = serde_json::from_slice(&orig).unwrap();
            v["glibc"] = serde_json::json!([99, 0]);
            std::fs::write(&mp, v.to_string()).unwrap();
            assert!(p2.restore(&mut Vec::new()).is_none());
            v["glibc"] = serde_json::json!([2, 2]);
            std::fs::write(&mp, v.to_string()).unwrap();
            assert!(p2.restore(&mut Vec::new()).is_some());
            std::fs::write(&mp, orig).unwrap();
        }

        // Changed source: miss.
        std::fs::write(&src, "pub fn g() {}").unwrap();
        assert!(p2.restore(&mut Vec::new()).is_none());
        std::fs::write(&src, "pub fn f() {}").unwrap();
        assert!(p2.restore(&mut Vec::new()).is_some());

        // A newer matching line whose outputs never arrived (a peer's line,
        // or an evicted entry): skipped, the older line still restores.
        let good = std::fs::read_to_string(p2.manifest()).unwrap();
        let good_line = good.lines().last().unwrap().to_owned();
        let mut e: Entry = serde_json::from_str(&good_line).unwrap();
        e.out = "f".repeat(32);
        let newer = serde_json::to_string(&e).unwrap();
        paths::append_line(&p2.manifest(), &newer).unwrap();
        let mut err = Vec::new();
        let hit = p2.restore(&mut err).expect("older line restores");
        assert_eq!(hit.line, good_line);
        assert!(!err.is_empty());
        // A newer line whose meta.json lists a file that is gone: skipped too.
        let broken = dir.join("cache/o").join("e".repeat(32));
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(
            broken.join("meta.json"),
            r#"{"files":[{"name":"libx-abc.rmeta","hash":"h","text":false}],"stderr":["bad"],"wall":9.0}"#,
        )
        .unwrap();
        e.out = "e".repeat(32);
        paths::append_line(&p2.manifest(), &serde_json::to_string(&e).unwrap()).unwrap();
        let mut err = Vec::new();
        let hit = p2.restore(&mut err).expect("older line restores");
        assert_eq!(hit.line, good_line);
        assert!(!String::from_utf8(err).unwrap().contains("bad"));

        // Cached outputs gone: miss, nothing replayed.
        let o = dir.join("cache/o");
        for e in std::fs::read_dir(&o).unwrap().flatten() {
            let _ = std::fs::remove_file(e.path().join("libx-abc.rmeta"));
        }
        let mut err = Vec::new();
        assert!(p2.restore(&mut err).is_none());
        assert!(err.is_empty());

        // Corrupt manifest: miss.
        std::fs::write(p2.manifest(), "not json\n").unwrap();
        assert!(p2.restore(&mut Vec::new()).is_none());

        // Unusable cache root: store and restore just fail.
        let mut p3 = mk("t1");
        // A file where the root directory should be: nothing can be created.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"").unwrap();
        p3.root = blocker.join("root");
        assert!(p3.store(0.0, 1.0, &[]).is_none());
        assert!(p3.restore(&mut Vec::new()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metadata_only_unions_repeated_emit_flags() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!metadata_only(&a(&["--emit=link", "--emit=metadata"])));
        assert!(!metadata_only(&a(&[
            "--emit", "link", "--emit", "metadata"
        ])));
        assert!(metadata_only(&a(&["--emit=dep-info", "--emit=metadata"])));
        assert!(metadata_only(&a(&["--emit=dep-info,metadata"])));
        assert!(!metadata_only(&a(&["--emit=dep-info"])));
    }

    #[test]
    fn metadata_only_ignores_native_archive_bytes() {
        let dir = std::env::temp_dir().join(format!("jr-meta-native-{}", std::process::id()));
        let target = dir.join("target");
        let native_dir = target.join("debug/build/ring-1234567890abcdef/out");
        std::fs::create_dir_all(&native_dir).unwrap();
        let archive = native_dir.join("libring_core.a");
        let norm = Norm::new(&target.join("debug")).unwrap();
        let key_for = |emit: &str| {
            let args = vec![
                format!("--emit={emit}"),
                "-L".into(),
                format!("native={}", native_dir.display()),
            ];
            let mut h = H128::new();
            key_args_with(&args, &norm, &dir, &mut h, &|_| Some("x".into())).unwrap();
            h.hex()
        };

        std::fs::write(&archive, b"archive-bytes-from-fleet").unwrap();
        let meta_a = key_for("dep-info,metadata");
        let link_a = key_for("dep-info,metadata,link");

        std::fs::write(&archive, b"archive-bytes-from-host-cc").unwrap();
        let meta_b = key_for("dep-info,metadata");
        let link_b = key_for("dep-info,metadata,link");

        assert_eq!(
            meta_a, meta_b,
            "metadata-only key must ignore native .a bytes"
        );
        assert_ne!(
            link_a, link_b,
            "linked rlib key must include native .a bytes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Kani proofs (`justrust verify --harness depcache_proofs`).
#[cfg(kani)]
mod depcache_proofs {
    use super::*;

    /// A bounded path over the characters that matter to dep-info escaping.
    fn any_path<const N: usize>() -> String {
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= N);
        let mut s = String::new();
        for _ in 0..len {
            let c: u8 = kani::any();
            kani::assume(c < 4);
            s.push([b'a', b' ', b'\\', b':'][c as usize] as char);
        }
        s
    }

    /// rustc's dep-info writer escapes only spaces (`escape_dep_filename`).
    fn escape(p: &str) -> String {
        p.replace(' ', "\\ ")
    }

    /// The dep-info parser recovers exactly the paths rustc wrote, which is
    /// what keeps a depcache hit from skipping a changed source file. Holds
    /// for paths that do not end in a backslash (rustc's escaping cannot
    /// represent those unambiguously).
    #[kani::proof]
    #[kani::unwind(12)]
    fn dep_info_rule_roundtrip() {
        let a = any_path::<3>();
        let b = any_path::<3>();
        kani::assume(!a.ends_with('\\') && !b.ends_with('\\'));
        let line = format!("out.rmeta: {} {}", escape(&a), escape(&b));
        let idx = find_rule_colon(&line).unwrap();
        assert_eq!(idx, "out.rmeta".len());
        let got = split_escaped(&line[idx + 1..]);
        assert_eq!(got, vec![a, b]);
    }

    impl FieldSink for Vec<u8> {
        fn len_prefix(&mut self, n: u64) {
            self.extend_from_slice(&n.to_le_bytes());
        }
        fn raw(&mut self, b: &[u8]) {
            self.extend_from_slice(b);
        }
    }

    fn any_bytes<const N: usize>() -> Vec<u8> {
        let len: usize = kani::any();
        kani::assume(len <= N);
        let mut v = Vec::new();
        for _ in 0..len {
            v.push(kani::any());
        }
        v
    }

    /// Cache keys length-prefix every field, so two different field lists
    /// never feed the same byte stream to the hash.
    #[kani::proof]
    #[kani::unwind(22)]
    fn field_encoding_injective() {
        let (a1, a2, b1, b2) = (
            any_bytes::<2>(),
            any_bytes::<2>(),
            any_bytes::<2>(),
            any_bytes::<2>(),
        );
        let mut x = Vec::new();
        x.field(&a1);
        x.field(&a2);
        let mut y = Vec::new();
        y.field(&b1);
        y.field(&b2);
        if x == y {
            assert!(a1 == b1 && a2 == b2);
        }
    }

    /// A unit hash is exactly 16 ASCII hex digits.
    #[kani::proof]
    #[kani::unwind(18)]
    fn is_unit_hash_exact() {
        let len: usize = kani::any();
        kani::assume(len <= 17);
        let bytes: [u8; 17] = kani::any();
        // ASCII only: `is_unit_hash` checks bytes, and non-ASCII bytes are
        // never hex digits. Skipping `from_utf8` keeps CBMC within memory.
        for b in bytes {
            kani::assume(b < 128);
        }
        // SAFETY: every byte is ASCII, so the slice is valid UTF-8.
        let s = unsafe { std::str::from_utf8_unchecked(&bytes[..len]) };
        let expect = len == 16 && bytes[..len].iter().all(|b| b.is_ascii_hexdigit());
        assert_eq!(is_unit_hash(s), expect);
    }
}

/// Exhaustive checks over fixed token lists. These were Kani harnesses, but
/// CBMC spent minutes per run on std string searching for inputs a loop
/// covers in microseconds.
#[cfg(test)]
mod depcache_exhaustive {
    use super::*;

    const TOKENS: [&str; 12] = [
        "linker=x",
        "link-arg=y",
        "link-args=z",
        "codegen-units=1",
        "strip=none",
        "opt-level=3",
        "-Zthreads=8",
        "-Zthreads",
        "-Z",
        "threads=4",
        "threads",
        "-Zfoo",
    ];

    /// Link-only codegen flags are exactly linker/link-arg/link-args, and
    /// metadata-only ignores are exactly codegen-units/strip; the two sets are
    /// disjoint from flags that change output (opt-level).
    #[test]
    fn ignored_codegen_rules_are_exact() {
        for v in TOKENS {
            let link = v.starts_with("linker=")
                || v.starts_with("link-arg=")
                || v.starts_with("link-args=");
            assert_eq!(is_ignored_link_codegen(v), link, "{v}");
            let meta = v.starts_with("codegen-units=") || v.starts_with("strip=");
            assert_eq!(is_ignored_metadata_only_codegen(v), meta, "{v}");
        }
        assert!(!is_ignored_link_codegen("opt-level=3"));
        assert!(!is_ignored_metadata_only_codegen("opt-level=3"));
    }

    /// The `-Zthreads` rule skips only thread-count tokens and never another `-Z`.
    #[test]
    fn z_threads_skips_only_threads() {
        let nexts = TOKENS.iter().map(|n| Some(*n)).chain([None]);
        for a in TOKENS {
            for next in nexts.clone() {
                match ignored_z_threads_step(a, next) {
                    Some(1) => assert!(a == "-Zthreads" || a.starts_with("-Zthreads=")),
                    Some(2) => {
                        assert_eq!(a, "-Z");
                        let n = next.unwrap();
                        assert!(n == "threads" || n.starts_with("threads="));
                    }
                    Some(k) => panic!("{a} {next:?} skipped {k}"),
                    None => assert!(a != "-Zthreads" && !a.starts_with("-Zthreads=")),
                }
            }
        }
    }

    /// `metadata_only` is true iff some `--emit` asks for metadata and none for link.
    #[test]
    fn metadata_only_matches_union() {
        let picks = [
            "--emit=link",
            "--emit=metadata",
            "--emit=dep-info,metadata",
            "--emit=metadata,link",
            "-O",
        ];
        for p in picks {
            for q in picks {
                let args = vec![p.to_string(), q.to_string()];
                let link = args.iter().any(|a| a.contains("link"));
                let meta = args.iter().any(|a| a.contains("metadata"));
                assert_eq!(metadata_only(&args), meta && !link, "{args:?}");
            }
        }
    }
}
