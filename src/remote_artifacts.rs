//! Bring the outputs of a remote `build` back to this machine (FINDINGS 45).
//!
//! After a successful remote `build`, the client runs `justrust __artifacts`
//! on the machine over the shared ssh connection. It lists the uplifted
//! artifacts in the profile dir (`target/<profile>/` executables, shared
//! libraries, and `examples/`), skips the ones this machine already has,
//! and streams the rest as zstd frames. Each is a `--patch-from` delta
//! against the copy the machine sent last time when this machine still has
//! that copy unchanged, else a full zstd copy. A one-line edit to a 10 MB
//! release binary comes back as ~2 MB in ~0.4 s.
//!
//! ```text
//! ~/.justrust/remote/fetched.json   client: path -> {id, size, mtime} of each file it wrote
//! ~/.justrust/sent/<path key>       machine: the last copy sent of each artifact
//! ~/.justrust/sent/<path key>.id    machine: its id (size-mtime_ns on the machine)
//! ~/.justrust/sent/test-<scope>-<id> immutable selected-test basis (age-evicted)
//! ~/.justrust/remote/checkout-bases-v1/ private client copies for new checkouts
//! ~/.justrust/sent/checkout-v1-<key>  worker links to issued snapshots
//! ```
//!
//! Safety: names are checked to stay inside the profile dir, every file is
//! verified (zstd content checksum, size) and checked with `ldd` for
//! missing libraries or too-new glibc before it atomically replaces the
//! local file. Any failure is an error: the router then builds locally.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

#[path = "remote_artifact_checkout.rs"]
mod checkout;
#[path = "remote_artifacts_darwin_output.rs"]
mod darwin_output;
#[path = "remote_artifacts_macos_link.rs"]
mod macos_link;
#[path = "remote_artifact_prediction.rs"]
mod prediction;
#[path = "remote_artifact_stream.rs"]
mod stream;
#[cfg(target_os = "linux")]
#[path = "remote_artifacts_worker.rs"]
mod worker;
pub(crate) use darwin_output::DarwinOutput;
pub(crate) use macos_link::fetch_macos_link;
#[cfg(target_os = "linux")]
pub(crate) use worker::prepare_worker;

/// Hidden subcommand the machine runs (`justrust __artifacts`).
pub const ARG: &str = "__artifacts";
/// Clock slack between this machine and the build machine.
const SLACK_SECS: f64 = 5.0;

#[derive(Serialize, Deserialize, Debug)]
struct Request {
    cwd: String,
    /// The cargo args of the build, subcommand first.
    args: Vec<String>,
    /// When the client started the build (Unix seconds).
    start: f64,
    have: Vec<Have>,
    /// Select test executables from this successful run, never by scanning deps.
    #[serde(default)]
    test_run: Option<String>,
    /// The client can apply a delta against an earlier file of the same
    /// stream (`Frame::File::base`). Older hosts ignore it.
    #[serde(default)]
    anchors: bool,
    /// Chunked full frames for builds and singleton selected test manifests.
    #[serde(default)]
    stream_full_v1: bool,
    /// Client understands aligned 8 KiB residual blocks with an output digest.
    #[serde(default)]
    prediction_v1: bool,
    /// Client also understands recipes whose unchanged runs are copy records
    /// and checks the digest against the file it wrote, read back.
    #[serde(default)]
    prediction_v2: bool,
    /// The original v2 decoder rejects files above 512 MiB. Never send it
    /// a larger result (or ask it to read a larger basis).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    large_prediction_v2: bool,
    /// A dictionary for a missing destination is not evidence that the
    /// client has this output. It never participates in `needed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkout_v1: Option<checkout::Offer>,
}

impl Request {
    fn v2_limit(&self) -> u64 {
        if self.large_prediction_v2 && self.prediction_v2 {
            prediction::MAX_V2
        } else {
            prediction::MAX
        }
    }
}

/// An artifact the client already has.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Have {
    name: String,
    /// The machine id it was fetched as, when the file is unchanged since.
    id: Option<String>,
    mtime: f64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "t")]
enum Frame {
    Hello {
        arch: String,
        #[serde(default)]
        os: String,
        dir: String,
    },
    Selected {
        artifacts: Vec<serde_json::Value>,
    },
    File {
        name: String,
        id: String,
        mode: u32,
        size: u64,
        patch: bool,
        #[serde(default)]
        prediction_v1: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        prediction_v2: bool,
        /// Full stream issues a ticket. A patch also uses the previous
        /// ticket offered for this exact name, not the destination path.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        checkout_v1: bool,
        len: u64,
        /// Host snapshot through completed encoding for spooled files. For a
        /// live stream this stops at first encoder output, before any wire write.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pack_us: Option<u64>,
        /// Delta base: an earlier file of this stream (its name), when there
        /// is no previous copy of this one. Test binaries of one crate share
        /// most of their code: this halves a fresh `test --no-run` transfer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    End,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Record {
    id: String,
    size: u64,
    mtime: f64,
}

fn mtime_of(m: &std::fs::Metadata) -> f64 {
    crate::sys::mtime_f64(m)
}

fn id_of(m: &std::fs::Metadata) -> String {
    let (s, ns) = crate::sys::mtime(m);
    format!("{}-{s}{ns:09}", m.len())
}

/// `foo-0123456789abcdef` (cargo's hashed copies in `examples/`).
fn is_hashed(n: &str) -> bool {
    let stem = n.split('.').next().unwrap_or(n);
    stem.rsplit_once('-')
        .is_some_and(|(_, h)| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn library_name(name: &str) -> bool {
    name.ends_with(".so")
        || name.contains(".so.")
        || name.ends_with(".dylib")
        || name.ends_with(".dll")
}

/// An uplifted artifact worth bringing back: an executable or a shared
/// library, not a dep-info file, rlib, or our own temp files.
fn artifact_name(n: &str, mode: u32) -> bool {
    if n.starts_with('.')
        || [".d", ".rlib", ".rmeta", ".a", ".jrtmp", ".zst"]
            .iter()
            .any(|e| n.ends_with(e))
    {
        return false;
    }
    n.ends_with(".wasm") || n.ends_with(".exe") || library_name(n) || mode & 0o111 != 0
}

/// Artifacts in a profile dir: top-level files and `examples/`.
fn candidates(dir: &Path) -> Vec<(String, std::fs::Metadata)> {
    let mut out = Vec::new();
    for sub in ["", "examples"] {
        let d = if sub.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(sub)
        };
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = std::fs::metadata(e.path()) else {
                continue;
            };
            let n = e.file_name().to_string_lossy().into_owned();
            if !m.is_file()
                || !artifact_name(&n, crate::sys::mode(&m, &e.path()))
                || (!sub.is_empty() && is_hashed(&n))
            {
                continue;
            }
            out.push((
                if sub.is_empty() {
                    n
                } else {
                    format!("{sub}/{n}")
                },
                m,
            ));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[derive(Debug, PartialEq)]
enum BuildSelection {
    Bins(Vec<String>),
    Examples(Vec<String>),
    AllExamples,
}

/// Narrow only unambiguous build requests. Mixed target selectors retain the
/// historical scan because they can request outputs beyond the named targets.
fn exclusive_build_targets(args: &[String]) -> Option<BuildSelection> {
    if !matches!(args.first().map(String::as_str), Some("build" | "zigbuild")) {
        return None;
    }
    let suffix = match build_target(args) {
        Some("") => return None,
        Some(WASM) => ".wasm",
        target if target.map_or(cfg!(windows), |t| t.contains("windows")) => ".exe",
        _ => "",
    };
    let mut selector = None;
    let mut names = Vec::new();
    let mut args_iter = args
        .iter()
        .skip(1)
        .map(String::as_str)
        .take_while(|&arg| arg != "--");
    while let Some(arg) = args_iter.next() {
        let mut parts = arg.splitn(2, '=');
        let flag = parts.next()?;
        match flag {
            "--bin" | "--example" | "--examples" => (),
            "--lib" | "--bins" | "--test" | "--tests" | "--bench" | "--benches"
            | "--all-targets" => return None,
            _ => continue,
        }
        if selector.replace(flag).is_some_and(|prev| prev != flag) {
            return None;
        }
        if flag == "--examples" {
            if parts.next().is_some() {
                return None;
            }
            continue;
        }
        let name = parts.next().or_else(|| args_iter.next())?;
        if name.starts_with('-')
            || !safe_name(name)
            || name.contains(['/', '\\', '*', '?', '[', ']'])
        {
            return None;
        }
        let prefix = if flag == "--example" { "examples/" } else { "" };
        names.push(format!("{prefix}{name}{suffix}"));
    }
    match selector? {
        "--bin" => Some(BuildSelection::Bins(names)),
        // A Wasm cdylib replaces hyphens with underscores, but a stale
        // executable with the exact target name may also be present.
        "--example" if suffix == ".wasm" && names.iter().any(|n| n.contains('-')) => {
            Some(BuildSelection::AllExamples)
        }
        "--example" => Some(BuildSelection::Examples(names)),
        _ => Some(BuildSelection::AllExamples),
    }
}

fn build_candidates(dir: &Path, args: &[String]) -> Vec<(String, std::fs::Metadata)> {
    let mut files = candidates(dir);
    let named = match exclusive_build_targets(args) {
        None => return files,
        Some(BuildSelection::Bins(names)) => Some(names),
        Some(BuildSelection::AllExamples) => None,
        Some(BuildSelection::Examples(names)) => {
            // Examples need not be executables. Keep all of examples/ if
            // even one requested output uses an unexpected filename.
            let found = names
                .iter()
                .all(|n| files.iter().any(|(name, _)| name == n));
            found.then_some(names)
        }
    };
    // Keep runtime libraries alongside executables and in examples/.
    files.retain(|(name, _)| {
        library_name(name)
            || match &named {
                Some(names) => names.contains(name),
                None => name.starts_with("examples/"),
            }
    });
    files
}

/// What the machine should send: missing here or newer than the client's copy.
/// Cargo may reuse an old output on the host for a fresh CI checkout.
fn needed(have: Option<&Have>, rid: &str, rmtime: f64, start: f64) -> bool {
    if have.and_then(|h| h.id.as_deref()) == Some(rid) {
        return false;
    }
    have.is_none()
        || rmtime >= start - SLACK_SECS
        || have.is_some_and(|h| h.id.is_some() || h.mtime < rmtime)
}

/// A relative name that stays inside the profile dir.
fn safe_name(n: &str) -> bool {
    let p = Path::new(n);
    !n.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

fn write_frame(w: &mut impl Write, f: &Frame, data: &[u8]) -> Result<()> {
    serde_json::to_writer(&mut *w, f)?;
    w.write_all(b"\n")?;
    w.write_all(data)?;
    Ok(())
}

fn profile_dir(cwd: &Path, args: &[String]) -> Result<PathBuf> {
    let os: Vec<OsString> = args.iter().map(OsString::from).collect();
    let target = crate::slots::target_dir_in_result(cwd, &os)
        .context("could not resolve the target dir (cargo metadata)")?;
    Ok(target.join(crate::slots::profile_dir(&os)))
}

// Explicit targets still lock the host's target/release for build scripts
// and proc macros. Keep concurrent Linux release lanes independent, but
// stable across runs of one lane and inside the mirror's evicted target/.
const ARM64_FLAG: &str = "--target-dir=target/justrust-cross/aarch64-unknown-linux-gnu";

#[derive(Clone, Copy)]
pub(crate) enum BuildOutput<'a> {
    Standard,
    Darwin(&'a DarwinOutput),
    Arm64,
}

impl BuildOutput<'_> {
    /// Keep this decision bound to the build across transfers and retries.
    /// A CLI flag, not CARGO_TARGET_DIR: do not redirect nested Cargo runs.
    pub(crate) fn worker_args(self, args: &[String]) -> Vec<String> {
        let mut args = args.to_vec();
        if matches!(self, Self::Arm64) {
            args.insert(1, ARM64_FLAG.into());
        }
        args
    }
}

pub(crate) fn arm64_worker_args(args: &[impl AsRef<std::ffi::OsStr>]) -> bool {
    args.get(1).is_some_and(|a| a.as_ref() == ARM64_FLAG)
        && args.first().is_some_and(|a| a.as_ref() == "build")
        && arm64_options(&args[2..])
}

pub(crate) fn arm64_release(args: &[impl AsRef<std::ffi::OsStr>]) -> bool {
    args.first().is_some_and(|a| a.as_ref() == "build") && arm64_options(&args[1..])
}

fn arm64_options(args: &[impl AsRef<std::ffi::OsStr>]) -> bool {
    if build_target(args) != Some(crate::arm64_tools::TARGET) {
        return false;
    }
    let mut release = false;
    for arg in args.iter().map(AsRef::as_ref).take_while(|a| *a != "--") {
        let Some(arg) = arg.to_str() else {
            return false;
        };
        release |= matches!(arg, "--release" | "-r");
        match arg.split('=').next().unwrap_or(arg) {
            "--target-dir" | "--build-dir" | "--config" | "--profile" | "--artifact-dir"
            | "--out-dir" | "--message-format" | "--manifest-path" | "-m" => return false,
            _ => (),
        }
    }
    release
}

fn check_arm64_output(cwd: &Path, dir: &Path, args: &[String]) -> Result<()> {
    // A stale client binary must not make a missing private output look
    // successful. Never fall back to the old shared directory.
    let target = ARM64_FLAG.strip_prefix("--target-dir=").unwrap();
    let expected = cwd
        .canonicalize()?
        .join(target)
        .join(crate::arm64_tools::TARGET)
        .join("release");
    anyhow::ensure!(
        dir.canonicalize()? == expected,
        "unexpected hosted ARM64 output directory"
    );
    ensure_requested_bins(dir, args)
}

/// Artifact lookup uses Cargo's output triple, not cargo-zigbuild's ABI
/// selector. Normalize on the client too: deployed hosts may predate support
/// for the selector. The original args still control local ELF validation.
fn artifact_args(output: BuildOutput<'_>, args: &[String]) -> Vec<String> {
    let mut args = output.worker_args(args);
    let mut target_value = false;
    for arg in &mut args {
        if arg == "--" {
            break;
        }
        if target_value {
            *arg = rust_target(arg).to_owned();
            target_value = false;
        } else if arg == "--target" {
            target_value = true;
        } else if let Some(target) = arg.strip_prefix("--target=") {
            *arg = format!("--target={}", rust_target(target));
        }
    }
    args
}

fn ensure_requested_bins(dir: &Path, args: &[String]) -> Result<()> {
    let mut bin_value = false;
    for arg in args.iter().take_while(|arg| arg.as_str() != "--") {
        let bin = if bin_value {
            bin_value = false;
            Some(arg.as_str())
        } else if arg == "--bin" {
            bin_value = true;
            None
        } else {
            arg.strip_prefix("--bin=")
        };
        if let Some(bin) = bin {
            let name = if build_target(args) == Some(WASM) {
                format!("{bin}.wasm")
            } else if build_target(args).is_some_and(|target| target.contains("windows")) {
                format!("{bin}.exe")
            } else {
                bin.to_owned()
            };
            if !safe_name(&name) || !dir.join(&name).is_file() {
                bail!(
                    "host did not return requested binary {name} in {}",
                    dir.display()
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn test_no_run(args: &[String]) -> bool {
    args.first().is_some_and(|s| s == "test")
        && args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "--no-run")
}

/// Resolve only Cargo's selected test executables, including fresh artifacts.
/// Source paths are not artifact authorities: every executable must be a real
/// file within this run's resolved target directory, without symlink escapes.
fn selected_tests(dir: &Path, output: &str, windows: bool) -> Result<Vec<serde_json::Value>> {
    let root = dir
        .canonicalize()
        .context("test target directory missing")?;
    let mut selected = BTreeMap::new();
    let mut success = false;
    for line in output.lines() {
        let line: crate::record::OutputLine = serde_json::from_str(line)?;
        if line.s != "o" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line.l) else {
            continue;
        };
        if value["reason"] == "build-finished" {
            if value["success"] != true {
                bail!("test artifact stream contains an unsuccessful Cargo build-finished event");
            }
            success = true;
        }
        if value["reason"] != "compiler-artifact" || value["profile"]["test"] != true {
            continue;
        }
        let Some(executable) = value["executable"].as_str() else {
            continue;
        };
        let path = Path::new(executable);
        let relative = path
            .strip_prefix(dir)
            .context("selected executable outside target directory")?;
        let name = relative.to_str().context("non-UTF-8 test executable")?;
        if !safe_name(name)
            || library_name(name)
            || !path.is_file()
            || path.canonicalize()? != root.join(relative)
        {
            bail!("unsafe selected test executable {executable:?}");
        }
        if windows {
            if path.extension().is_none_or(|e| e != "exe") {
                bail!("selected Windows test artifact is not an .exe: {executable}");
            }
        } else if crate::sys::mode(&std::fs::metadata(path)?, path) & 0o111 == 0 {
            bail!("selected test artifact is not executable: {executable}");
        }
        selected.insert(name.to_owned(), value);
    }
    if !success {
        bail!("test artifacts require a successful Cargo build-finished event");
    }
    Ok(selected.into_values().collect())
}

fn selected_run(req: &Request) -> Result<(PathBuf, Vec<serde_json::Value>)> {
    let id = req
        .test_run
        .as_deref()
        .context("missing selected test run")?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("unsafe test run id");
    }
    let run = crate::paths::runs_dir()?.join(id);
    let summary: crate::summary::Summary =
        serde_json::from_slice(&std::fs::read(run.join("summary.json"))?)?;
    if summary.id != id
        || summary.exit != 0
        || summary.cwd != req.cwd
        || !test_no_run(&summary.args)
    {
        bail!("test artifact request does not match a successful compile-only run");
    }
    let os: Vec<OsString> = summary.args.iter().map(OsString::from).collect();
    let dir = if let Some(slot) = summary.slot {
        PathBuf::from(slot.target_dir)
    } else {
        crate::slots::target_dir_in_result(Path::new(&summary.cwd), &os)?
    };
    let windows = build_target(&summary.args) == Some(crate::cross_tools::WINDOWS_GNU);
    let artifacts = selected_tests(
        &dir,
        &std::fs::read_to_string(run.join("output.jsonl"))?,
        windows,
    )?;
    Ok((dir, artifacts))
}

/// Cargo's explicit target selector, before any trailing command arguments.
/// Empty means malformed or multiple selectors, which routing must reject.
pub(crate) fn build_target(args: &[impl AsRef<std::ffi::OsStr>]) -> Option<&str> {
    let mut args = args.iter().map(AsRef::as_ref).take_while(|a| *a != "--");
    let mut target = None;
    while let Some(arg) = args.next() {
        if arg == "--target" {
            if target.is_some() {
                return Some("");
            }
            target = Some(args.next().and_then(|a| a.to_str()).unwrap_or(""));
        } else if let Some(value) = arg.as_encoded_bytes().strip_prefix(b"--target=") {
            if target.is_some() {
                return Some("");
            }
            target = Some(std::str::from_utf8(value).unwrap_or(""));
        }
    }
    target
}

pub(crate) const WASM: &str = "wasm32-unknown-unknown";

fn check_wasm(name: &str, data: &[u8]) -> Result<()> {
    if !name.ends_with(".wasm") || !data.starts_with(b"\0asm\x01\0\0\0") {
        bail!("expected a WebAssembly module: {name}");
    }
    Ok(())
}

pub(crate) const GLIBC_217_TARGET: &str = "x86_64-unknown-linux-gnu.2.17";

pub(crate) fn glibc_target(target: &str) -> bool {
    target == GLIBC_217_TARGET
}

/// Only the explicitly supported Zig ABI suffix is stripped. Cargo-zigbuild
/// receives the original selector, while rustc and Cargo output paths do not.
pub(crate) fn rust_target(target: &str) -> &str {
    if glibc_target(target) {
        "x86_64-unknown-linux-gnu"
    } else {
        target
    }
}

pub(crate) fn musl_target(target: &str) -> bool {
    matches!(
        target,
        "x86_64-unknown-linux-musl" | "aarch64-unknown-linux-musl"
    )
}

/// Do not execute cross binaries or trust `ldd`'s success on the wrong CPU.
/// Read the ELF program headers, including stripped/static-PIE binaries.
fn check_static_musl(data: &[u8], target: &str) -> Result<()> {
    use object::read::elf::{Dyn, ElfFile64, FileHeader, ProgramHeader};
    let expected = match target {
        "x86_64-unknown-linux-musl" => object::elf::EM_X86_64,
        "aarch64-unknown-linux-musl" => object::elf::EM_AARCH64,
        _ => bail!("unsupported musl artifact target {target}"),
    };
    let elf =
        ElfFile64::<object::Endianness>::parse(data).context("expected ELF64 musl artifact")?;
    let endian = elf.endian();
    if elf.elf_header().e_machine(endian) != expected {
        bail!("artifact architecture does not match {target}");
    }
    if !matches!(
        elf.elf_header().e_type(endian),
        object::elf::ET_EXEC | object::elf::ET_DYN
    ) {
        bail!("musl artifact is not an executable ELF");
    }
    if elf.elf_program_headers().is_empty() {
        bail!("musl artifact has no program headers");
    }
    for header in elf.elf_program_headers() {
        if header.p_type(endian) == object::elf::PT_INTERP {
            bail!("musl release artifact has a dynamic interpreter");
        }
        if let Some(dynamic) = header.dynamic(endian, data)?
            && dynamic
                .iter()
                .any(|entry| entry.tag32(endian) == Some(object::elf::DT_NEEDED))
        {
            bail!("musl release artifact depends on shared libraries");
        }
    }
    Ok(())
}

/// Machine side: `justrust __artifacts`, request on stdin, frames on stdout.
pub fn serve_main() -> ! {
    let code = match serve(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("justrust artifacts: {e:#}");
            1
        }
    };
    std::process::exit(code)
}

fn serve(mut inp: impl Read, out: impl Write) -> Result<()> {
    let mut s = String::new();
    inp.read_to_string(&mut s)?;
    if let Some(request) = s.strip_prefix(macos_link::PREFIX) {
        return macos_link::serve(request, out);
    }
    let req: Request = serde_json::from_str(&s).context("bad request")?;
    let (dir, selected) = if req.test_run.is_some() {
        let (dir, artifacts) = selected_run(&req)?;
        (dir, Some(artifacts))
    } else {
        let cwd = Path::new(&req.cwd);
        let dir = profile_dir(cwd, &req.args)?;
        if arm64_worker_args(&req.args) {
            check_arm64_output(cwd, &dir, &req.args)?;
        }
        (dir, None)
    };
    let sent_root = crate::paths::home()?.join("sent");
    std::fs::create_dir_all(&sent_root)?;
    serve_selected_dir(&dir, &req, &sent_root, out, selected)
}

#[cfg(all(test, unix))]
fn serve_dir(dir: &Path, req: &Request, sent_root: &Path, out: impl Write) -> Result<()> {
    serve_selected_dir(dir, req, sent_root, out, None)
}

// Self-managed SSH hosts may lack the parallel CLI encoder. Emit the same
// checksummed wire format there, including raw --patch-from prefixes.
fn encode_bundled(snapshot: &Path, reference: Option<&Path>, dest: &Path) -> Result<()> {
    let prefix = reference
        .map(|p| prediction::read_prefix(p, 1 << 31))
        .transpose()?
        .unwrap_or_default();
    let mut input = std::fs::File::open(snapshot)?;
    let mut encoder = zstd::Encoder::with_ref_prefix(std::fs::File::create(dest)?, 3, &prefix)?;
    encoder.include_checksum(true)?;
    encoder.set_pledged_src_size(Some(input.metadata()?.len()))?;
    std::io::copy(&mut input, &mut encoder)?;
    encoder.finish()?;
    Ok(())
}

fn serve_selected_dir(
    dir: &Path,
    req: &Request,
    sent_root: &Path,
    out: impl Write,
    selected: Option<Vec<serde_json::Value>>,
) -> Result<()> {
    let scratch = selected
        .as_ref()
        .map(|_| TestScratch::new(sent_root))
        .transpose()?;
    let mut out = BufWriter::new(out);
    write_frame(
        &mut out,
        &Frame::Hello {
            arch: std::env::consts::ARCH.into(),
            os: std::env::consts::OS.into(),
            dir: dir.display().to_string(),
        },
        &[],
    )?;
    let files = if let Some(artifacts) = selected {
        let files = artifacts
            .iter()
            .map(|artifact| {
                let path = Path::new(
                    artifact["executable"]
                        .as_str()
                        .context("missing executable")?,
                );
                Ok((
                    path.strip_prefix(dir)?.to_string_lossy().into_owned(),
                    std::fs::metadata(path)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        write_frame(&mut out, &Frame::Selected { artifacts }, &[])?;
        files
    } else {
        build_candidates(dir, &req.args)
    };
    let multiple_tests = scratch.is_some() && files.len() > 1;
    // stdout stays on this thread (StdoutLock is not Send). The producer can
    // snapshot, hash and compress the next selected test while SSH drains the
    // preceding frame. A rendezvous bounds lookahead to exactly one file.
    let produce = move |emit: &mut dyn FnMut(Frame, std::fs::File) -> Result<()>| -> Result<()> {
        produce_files(dir, req, sent_root, scratch, files, emit)
    };
    let mut send = |frame: Frame, mut data: std::fs::File| -> Result<()> {
        let Frame::File { len, size, .. } = &frame else {
            unreachable!()
        };
        if *len == stream::TAG {
            let size = *size;
            return stream::send(&mut out, frame, data, size);
        }
        write_frame(&mut out, &frame, &[])?;
        if std::io::copy(&mut (&mut data).take(*len), &mut out)? != *len {
            bail!("truncated compressed artifact on the build machine");
        }
        Ok(())
    };
    let mut produce = Some(produce);
    if multiple_tests {
        let pending = &mut produce;
        std::thread::scope(|scope| -> Result<()> {
            let (tx, rx) = std::sync::mpsc::sync_channel(0);
            let Ok(encoder) = std::thread::Builder::new()
                .name("artifact-encoder".into())
                .spawn_scoped(scope, move || {
                    let produce = pending.take().expect("single artifact producer");
                    produce(&mut |frame, file| {
                        tx.send((frame, file))
                            .map_err(|_| anyhow::anyhow!("artifact stream closed"))
                    })
                })
            else {
                // No worker started: the same producer can still run inline.
                return Ok(());
            };
            // Dropping the receiver on a write error releases any blocked send.
            let written = rx
                .into_iter()
                .try_for_each(|(frame, file)| send(frame, file));
            let encoded = encoder
                .join()
                .map_err(|_| anyhow::anyhow!("artifact encoder panicked"))?;
            written.and(encoded)
        })?;
    }
    if let Some(produce) = produce {
        // In particular, mutable build bases still advance only after writing.
        produce(&mut send)?;
    }
    write_frame(&mut out, &Frame::End, &[])?;
    out.flush()?;
    Ok(())
}

fn valid_test_id(id: &str) -> bool {
    id.strip_prefix("t1-")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn produce_files(
    dir: &Path,
    req: &Request,
    sent_root: &Path,
    scratch: Option<TestScratch>,
    files: Vec<(String, std::fs::Metadata)>,
    emit: &mut dyn FnMut(Frame, std::fs::File) -> Result<()>,
) -> Result<()> {
    let have: BTreeMap<&str, &Have> = req.have.iter().map(|h| (h.name.as_str(), h)).collect();
    // A singleton runs inline, so emit observes the encoder result. For multiple
    // tests emit only hands a completed spool to the writer thread. Keep that
    // pipeline even if all but one of the selected tests are already cached.
    let stream_full = req.stream_full_v1 && (scratch.is_none() || files.len() == 1);
    // Files sent earlier in this stream: (name, size, host copy).
    let mut streamed: Vec<(String, u64, PathBuf)> = Vec::new();
    for (index, (name, m)) in files.into_iter().enumerate() {
        let rid = id_of(&m);
        let h = have.get(name.as_str()).copied();
        if scratch.is_none() && !needed(h, &rid, mtime_of(&m), req.start) {
            continue;
        }
        let packing = Instant::now();
        let path = dir.join(&name);
        // A path flattened into a single cache filename can exceed NAME_MAX
        // in deep workspaces. Leave room for .new and .zst, keeping existing
        // short-path bases reusable. Hash the original, unflattened bytes.
        let key = if path.as_os_str().as_encoded_bytes().len() > 251 {
            use sha2::{Digest, Sha256};
            format!(
                "path-{:x}",
                Sha256::digest(path.as_os_str().as_encoded_bytes())
            )
        } else {
            path.display().to_string().replace('/', "%")
        };
        let mut sent = sent_root.join(&key);
        let sent_id = sent_root.join(format!("{key}.id"));
        let mut patch = scratch.is_none()
            && h.and_then(|h| h.id.as_deref())
                .is_some_and(|id| std::fs::read_to_string(&sent_id).ok().as_deref() == Some(id))
            && sent.is_file();
        // Snapshot first: the build tree may be rewritten under us, and the
        // delta base must be exactly what was sent.
        let try_large = scratch.is_none()
            && stream_full
            && req.prediction_v1
            && m.len() > prediction::MAX
            && m.len() <= req.v2_limit();
        let stream_scratch = (scratch.is_none()
            && stream_full
            && (!patch || try_large)
            && m.len() >= stream::MIN_SIZE)
            .then(|| TestScratch::new(sent_root))
            .transpose()?;
        let snap = scratch.as_ref().or(stream_scratch.as_ref()).map_or_else(
            || sent_root.join(format!("{key}.new")),
            |s| s.0.join(format!("{index}.new")),
        );
        std::fs::copy(&path, &snap).with_context(|| format!("copy {}", path.display()))?;
        let (rid, m, publication) = if let Some(s) = &scratch {
            use sha2::{Digest, Sha256};
            // cwd was authenticated against the successful run. Include the complete
            // relative target/profile/name, never the interchangeable physical slot.
            let family = dir
                .parent()
                .filter(|p| {
                    p.file_name().is_some_and(|s| s == "justrust-slots")
                        && dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.parse::<usize>().is_ok())
                })
                .unwrap_or(dir);
            let scope = Sha256::digest(serde_json::to_vec(&(&req.cwd, family, &name))?);
            let m = snap.metadata()?;
            let mut digest = Sha256::new();
            digest.update(scope);
            digest.update((crate::sys::mode(&m, &path) & 0o7777).to_le_bytes());
            std::io::copy(&mut std::fs::File::open(&snap)?, &mut digest)?;
            let rid = format!("t1-{:x}", digest.finalize());
            let offered = h.and_then(|h| h.id.as_deref());
            if offered == Some(&rid) {
                // No frame means no publication or in-stream anchor needs this copy.
                // If unlink fails, TestScratch still retries cleanup on drop.
                let _ = std::fs::remove_file(&snap);
                continue;
            }
            let prefix = format!("test-{scope:x}-");
            sent = s.0.join("basis");
            let _ = std::fs::remove_file(&sent);
            if let Some(id) = offered.filter(|id| valid_test_id(id)) {
                // Pin the immutable published inode across concurrent eviction.
                patch = std::fs::hard_link(sent_root.join(format!("{prefix}{id}")), &sent).is_ok();
            }
            let publication = sent_root.join(format!("{prefix}{rid}"));
            (rid, m, Some(publication))
        } else {
            (rid, m, None)
        };
        // A rebuild can change the metadata id without changing the output.
        // Only compare against a base the client explicitly still has. Keep
        // that base and its old id when skipping: advancing the id here would
        // forget the client's provenance and force the next request to resend.
        // Compare the snapshot, not the live build output, just as for deltas.
        if publication.is_none() && patch && identical_artifact(&snap, &sent).unwrap_or(false) {
            let _ = std::fs::remove_file(&snap);
            continue;
        }
        let zst = scratch.as_ref().or(stream_scratch.as_ref()).map_or_else(
            || sent_root.join(format!("{key}.zst")),
            |s| s.0.join(format!("payload-{index}.zst")),
        );
        // A compiler/linker switch can make the previous executable a worse
        // dictionary than no basis. Don't pay for either the large index or
        // a dense --patch-from when the same-path layout is unrelated.
        let unrelated = patch
            && try_large
            && prediction::is_elf(&snap)
            && !prediction::similar_layout(&sent, &snap).unwrap_or(false);
        patch &= !unrelated;
        let base = (!patch && !unrelated && req.anchors)
            .then(|| anchor(&streamed, m.len()))
            .flatten();
        let reference = if patch {
            Some(sent.as_path())
        } else {
            base.map(|(_, _, from)| from.as_path())
        };
        // Publish the same snapshot for a completed stream or a spooled frame.
        // Selected tests never advance a mutable build basis or its .id file.
        let publish = |snap: PathBuf, sent: PathBuf| -> Result<PathBuf> {
            if let Some(publication) = publication {
                // Cache publication is optional. Never overwrite a published inode.
                let _ = std::fs::hard_link(&snap, publication);
                Ok(snap)
            } else {
                std::fs::rename(&snap, &sent)?;
                std::fs::write(&sent_id, &rid)?;
                Ok(sent)
            }
        };
        if stream_full && reference.is_none() && m.len() >= stream::MIN_SIZE {
            let offer = stream_scratch
                .as_ref()
                .and_then(|_| checkout::Offer::for_file(req, &name, &snap, m.len()));
            let recipe = offer.and_then(|offered| {
                offered.recipe(
                    sent_root,
                    &stream_scratch.as_ref()?.0,
                    &snap,
                    m.len(),
                    req.v2_limit(),
                )
            });
            let patch = recipe.is_some();
            let (data, len) = match recipe {
                Some(recipe) => recipe,
                None => (std::fs::File::open(&snap)?, stream::TAG),
            };
            let result = emit(
                Frame::File {
                    name: name.clone(),
                    id: rid.clone(),
                    mode: crate::sys::mode(&m, &path) & 0o7777,
                    size: m.len(),
                    patch,
                    prediction_v1: false,
                    prediction_v2: patch,
                    checkout_v1: offer.is_some(),
                    len,
                    pack_us: Some(packing.elapsed().as_micros() as u64),
                    base: None,
                },
                data,
            );
            match result {
                Ok(()) => {
                    if let Some(offer) = offer {
                        offer.publish(sent_root, &snap);
                    }
                    streamed.push((name, m.len(), publish(snap, sent)?));
                    continue;
                }
                Err(e) if !patch && e.is::<stream::BeforeHeader>() => (), // legacy encoder, same snapshot
                Err(e) => return Err(e),
            }
        }
        // A short match table forgets much of a large previous executable.
        // Limit the denser encoder to measured same-file deltas. Two workers
        // bound its per-worker tables even on very wide hosted machines.
        let large = m.len() >= 256 << 20;
        // The smaller-file measurements cover ELF executables. Other formats,
        // anchors, and older clients keep their existing compression policy.
        let medium_elf = patch && req.prediction_v1 && prediction::medium_elf(&snap, m.len());
        let enough_memory = patch && (large || medium_elf) && delta_memory_available(m.len());
        let dense = large && enough_memory;
        let encode = |dense: bool| -> Result<bool> {
            let mut c = Command::new("zstd");
            c.args(["-q", "-f"]);
            if dense {
                c.args(["-3", "-T2", "--long=31", "--zstd=chainLog=25"]);
            } else if reference.is_none() && m.len() >= 32 * 1024 * 1024 {
                c.args(["-9", "-T0"]);
            } else {
                c.args(["-3", "-T0", "--long=31"]);
            }
            if let Some(from) = reference {
                c.arg(format!("--patch-from={}", from.display()));
            }
            match c
                .arg(&snap)
                .arg("-o")
                .arg(&zst)
                .stdin(Stdio::null())
                .status()
            {
                Ok(status) => Ok(status.success()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    encode_bundled(&snap, reference, &zst)?;
                    Ok(true)
                }
                Err(e) => Err(e).context("zstd on the build machine"),
            }
        };
        // Older zstd versions and memory-constrained hosts keep the existing
        // compatible encoder. No frame is emitted until compression succeeds.
        let predictable = enough_memory && req.prediction_v1;
        let v2_limit = if m.len() <= prediction::MAX {
            prediction::MAX
        } else {
            req.v2_limit()
        };
        let predicted_v2 = predictable
            && req.prediction_v2
            && m.len() <= v2_limit
            && (m.len() <= prediction::MAX || prediction::is_elf(&snap))
            && prediction::compress_v2(&sent, &snap, m.len(), &zst, v2_limit).is_ok();
        let predicted = !predicted_v2
            && predictable
            && m.len() <= prediction::MAX
            && prediction::compress(&sent, &snap, m.len(), &zst).is_ok();
        if !predicted && !predicted_v2 && !encode(dense)? && (!dense || !encode(false)?) {
            bail!("zstd failed on {name}");
        }
        let data = std::fs::File::open(&zst)?;
        let len = data.metadata()?.len();
        let _ = std::fs::remove_file(&zst);
        emit(
            Frame::File {
                name: name.clone(),
                id: rid.clone(),
                mode: crate::sys::mode(&m, &path) & 0o7777,
                size: m.len(),
                patch,
                prediction_v1: predicted,
                prediction_v2: predicted_v2,
                checkout_v1: false,
                pack_us: Some(packing.elapsed().as_micros() as u64),
                len,
                base: base.map(|(n, _, _)| n.clone()),
            },
            data,
        )?;
        streamed.push((name, m.len(), publish(snap, sent)?));
    }
    Ok(())
}

fn delta_memory_available(size: u64) -> bool {
    crate::procfs::meminfo()
        .is_some_and(|mem| mem.available_mb > (size / (1024 * 1024)).saturating_mul(2) + 1024)
}

struct TestScratch(PathBuf);

impl TestScratch {
    fn new(root: &Path) -> std::io::Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        loop {
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = root.join(format!("test-stream-{}-{n}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for TestScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Exact comparison with bounded memory. Modes are part of the output contract,
/// so a chmod must still produce a frame even when all bytes are unchanged.
fn identical_artifact(a: &Path, b: &Path) -> std::io::Result<bool> {
    let mut a_file = std::fs::File::open(a)?;
    let mut b_file = std::fs::File::open(b)?;
    let a_meta = a_file.metadata()?;
    let b_meta = b_file.metadata()?;
    if a_meta.len() != b_meta.len()
        || crate::sys::mode(&a_meta, a) & 0o7777 != crate::sys::mode(&b_meta, b) & 0o7777
    {
        return Ok(false);
    }
    let mut a_buf = [0; 64 * 1024];
    let mut b_buf = [0; 64 * 1024];
    let mut remaining = a_meta.len();
    while remaining > 0 {
        let n = remaining.min(a_buf.len() as u64) as usize;
        a_file.read_exact(&mut a_buf[..n])?;
        b_file.read_exact(&mut b_buf[..n])?;
        if a_buf[..n] != b_buf[..n] {
            return Ok(false);
        }
        remaining -= n as u64;
    }
    // Do not call a concurrently extended snapshot identical.
    Ok(a_file.read(&mut a_buf[..1])? == 0 && b_file.read(&mut b_buf[..1])? == 0)
}

#[cfg(test)]
#[path = "remote_artifacts_darwin_tests.rs"]
mod darwin_tests;

#[cfg(all(test, unix))]
#[path = "remote_artifacts_transfer_tests.rs"]
mod transfer_tests;

/// The earlier file of this stream closest in size to a `size`-byte file,
/// when it is similar enough to be worth a delta: both at least 1 MB, sizes
/// within a factor of two.
fn anchor(streamed: &[(String, u64, PathBuf)], size: u64) -> Option<&(String, u64, PathBuf)> {
    const MIN: u64 = 1 << 20;
    if size < MIN {
        return None;
    }
    streamed
        .iter()
        .filter(|(_, s, _)| *s >= MIN && *s <= size * 2 && *s * 2 >= size)
        .min_by_key(|(_, s, _)| s.abs_diff(size))
}

/// Whether a machine reporting this `uname -sm` builds executables that are
/// not this host's. Unknown counts as the same platform.
fn foreign_platform(remote: Option<&str>) -> bool {
    remote.is_some_and(|p| crate::remote::platform_differs(p, &crate::remote::local_platform()))
}

fn records_path() -> Result<PathBuf> {
    Ok(crate::remote::dir()?.join("fetched.json"))
}

fn load_records() -> BTreeMap<String, Record> {
    records_path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn have_list(dir: &Path, records: &BTreeMap<String, Record>) -> Vec<Have> {
    candidates(dir)
        .into_iter()
        .map(|(name, m)| {
            let p = dir.join(&name).display().to_string();
            let id = records
                .get(&p)
                .filter(|r| r.size == m.len() && r.mtime == mtime_of(&m))
                .map(|r| r.id.clone());
            Have {
                name,
                id,
                mtime: mtime_of(&m),
            }
        })
        .collect()
}

fn recorded_have_list(dir: &Path, records: &BTreeMap<String, Record>) -> Vec<Have> {
    let Ok(root) = dir.canonicalize() else {
        return Vec::new();
    };
    records
        .iter()
        .filter_map(|(path, record)| {
            let path = Path::new(path);
            let name = path.strip_prefix(dir).ok()?.to_str()?;
            if !safe_name(name) {
                return None;
            }
            let metadata = path.symlink_metadata().ok()?;
            if !metadata.is_file()
                || metadata.len() != record.size
                || mtime_of(&metadata) != record.mtime
                || path.canonicalize().ok()? != root.join(name)
            {
                return None;
            }
            Some(Have {
                name: name.to_owned(),
                id: Some(record.id.clone()),
                mtime: record.mtime,
            })
        })
        .collect()
}

/// Missing shared libraries or symbol versions (a machine with a newer
/// glibc) make the binary useless here. `ldd` prints "not found" for both.
fn check_libs(p: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let _ = Command::new("codesign")
            .args(["-s", "-", "-f"])
            .arg(p)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return Ok(());
    }
    let Ok(o) = Command::new("ldd").arg(p).stdin(Stdio::null()).output() else {
        return Ok(());
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    let missing: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("not found"))
        .map(str::trim)
        .collect();
    if !missing.is_empty() {
        bail!(
            "the remote binary does not run here: {}",
            missing.join("; ")
        );
    }
    Ok(())
}

fn macos_target(arch: &str) -> Result<&'static str> {
    match arch {
        "aarch64" => Ok("aarch64-apple-darwin"),
        "x86_64" => Ok("x86_64-apple-darwin"),
        _ => bail!("unsupported macOS architecture {arch}"),
    }
}

fn check_native_test(data: &[u8]) -> Result<()> {
    use object::{Object, ObjectKind};
    if cfg!(target_os = "macos") {
        return check_darwin(data, macos_target(std::env::consts::ARCH)?);
    }
    let file = object::File::parse(data).context("selected test is not a native executable")?;
    let expected = match std::env::consts::ARCH {
        "x86_64" => object::Architecture::X86_64,
        "aarch64" => object::Architecture::Aarch64,
        arch => bail!("unsupported native test architecture {arch}"),
    };
    if file.format() != object::BinaryFormat::Elf
        || file.architecture() != expected
        || !matches!(file.kind(), ObjectKind::Executable | ObjectKind::Dynamic)
    {
        bail!("selected test artifact is not a matching native executable");
    }
    Ok(())
}

pub(crate) fn check_windows_for_target(data: &[u8], executable: bool, target: &str) -> Result<()> {
    use object::{Object, ObjectKind, ObjectSection};
    let expected = match target {
        "aarch64-pc-windows-msvc" => object::Architecture::Aarch64,
        "x86_64-pc-windows-msvc" | "x86_64-pc-windows-gnu" => object::Architecture::X86_64,
        _ => bail!("unsupported Windows artifact target"),
    };
    let file = object::File::parse(data).context("expected Windows PE artifact")?;
    if file.format() != object::BinaryFormat::Pe
        || file.architecture() != expected
        || !file.is_64()
        || !matches!(file.flags(), object::FileFlags::Coff { characteristics } if characteristics & object::pe::IMAGE_FILE_EXECUTABLE_IMAGE != 0)
        || !matches!(file.kind(), ObjectKind::Executable | ObjectKind::Dynamic)
        || (executable && file.kind() != ObjectKind::Executable)
    {
        bail!(
            "artifact is not a matching Windows PE {target} {}",
            if executable { "executable" } else { "image" }
        );
    }
    for section in file.sections() {
        section
            .data()
            .context("invalid Windows PE section extent")?;
    }
    Ok(())
}

#[cfg(test)]
fn check_windows(data: &[u8], executable: bool) -> Result<()> {
    check_windows_for_target(data, executable, crate::cross_tools::WINDOWS_GNU)
}

/// A runnable image only. In particular a selected test is never a dylib,
/// even when its remote filename suggests otherwise.
pub(crate) fn check_darwin(data: &[u8], target: &str) -> Result<()> {
    check_darwin_image(data, target, object::ObjectKind::Executable)
}

fn check_darwin_image(data: &[u8], target: &str, kind: object::ObjectKind) -> Result<()> {
    use object::macho;
    use object::read::macho::{LoadCommandVariant, MachOFile64, Section, Segment};
    use object::{Architecture, LittleEndian, Object, ObjectKind};

    let (arch, platform) = match target {
        "aarch64-apple-darwin" => (Architecture::Aarch64, macho::PLATFORM_MACOS),
        "x86_64-apple-darwin" => (Architecture::X86_64, macho::PLATFORM_MACOS),
        "aarch64-apple-ios" => (Architecture::Aarch64, macho::PLATFORM_IOS),
        _ => bail!("unsupported Darwin artifact target {target}"),
    };
    let file = MachOFile64::<LittleEndian>::parse(data).context("expected Mach-O 64 artifact")?;
    if file.architecture() != arch || file.kind() != kind {
        bail!("artifact is not a matching Mach-O {kind:?} for {target}");
    }
    let endian = file.endian();
    let header = file.macho_header();
    let command_size = header.sizeofcmds.get(endian);
    let header_end = size_of_val(header) as u64 + u64::from(command_size);
    let entry = file.entry(); // LC_MAIN is a file offset, not a virtual address.
    let mut has_code = false;
    let mut has_platform = false;
    let mut consumed = 0;
    // The generic object reader can stop at a malformed load command. Walk
    // the entire table, including any platform declarations after the first.
    for command in file.macho_load_commands()? {
        let command = command?;
        if !command.cmdsize().is_multiple_of(8) {
            bail!("misaligned Mach-O load command");
        }
        consumed += command.cmdsize();
        let declared = match command.variant()? {
            LoadCommandVariant::BuildVersion(version) => {
                let tools = u64::from(version.ntools.get(endian));
                if u64::from(command.cmdsize()) != size_of_val(version) as u64 + 8 * tools {
                    bail!("invalid Mach-O build version tool table");
                }
                version.platform.get(endian)
            }
            LoadCommandVariant::VersionMin(version) => {
                if command.cmdsize() as usize != size_of_val(version) {
                    bail!("invalid Mach-O minimum version command");
                }
                match command.cmd() {
                    macho::LC_VERSION_MIN_MACOSX => macho::PLATFORM_MACOS,
                    macho::LC_VERSION_MIN_IPHONEOS => macho::PLATFORM_IOS,
                    _ => bail!("Mach-O platform does not match {target}"),
                }
            }
            LoadCommandVariant::Segment32(..) => bail!("32-bit segment in Mach-O 64 artifact"),
            LoadCommandVariant::Segment64(segment, table) => {
                let (offset, size) = segment.file_range(endian);
                let end = offset
                    .checked_add(size)
                    .filter(|&end| end <= data.len() as u64)
                    .context("invalid Mach-O segment extent")?;
                let addr = segment.vmaddr.get(endian);
                let vm_size = segment.vmsize.get(endian);
                let vm_end = addr
                    .checked_add(vm_size)
                    .filter(|_| size <= vm_size)
                    .context("invalid Mach-O segment mapping")?;
                let sections = segment.sections(endian, table)?;
                if size_of_val(sections) != table.len() {
                    bail!("invalid Mach-O section table");
                }
                for section in sections {
                    let start = section.addr.get(endian);
                    // Zero-fill sections occupy VM space but no file bytes.
                    if start < addr
                        || start
                            .checked_add(section.size.get(endian))
                            .is_none_or(|s| s > vm_end)
                        || section.file_range(endian).is_some_and(|(pos, len)| {
                            pos < offset || pos.checked_add(len).is_none_or(|s| s > end)
                        })
                    {
                        bail!("invalid Mach-O section extent");
                    }
                }
                if segment.initprot.get(endian) & macho::VM_PROT_EXECUTE != 0 {
                    let code = offset.max(header_end)..end;
                    has_code |= if kind == ObjectKind::Executable {
                        code.contains(&entry)
                    } else {
                        !code.is_empty()
                    };
                }
                continue;
            }
            _ => continue,
        };
        if declared != platform {
            bail!("Mach-O platform does not match {target}");
        }
        has_platform = true;
    }
    if consumed != command_size || !has_platform || !has_code {
        bail!("invalid Mach-O load commands, platform or executable segment for {target}");
    }
    Ok(())
}

/// Inspect structured ELF version requirements, never strings in arbitrary data.
/// Missing version metadata fails closed, including section-stripped binaries.
fn check_glibc_217(data: &[u8]) -> Result<()> {
    use object::read::elf::{ElfFile64, FileHeader, SectionHeader};
    let elf = ElfFile64::<object::Endianness>::parse(data)
        .context("expected ELF64 glibc baseline artifact")?;
    let endian = elf.endian();
    if endian != object::Endianness::Little
        || elf.elf_header().e_machine(endian) != object::elf::EM_X86_64
        || !matches!(
            elf.elf_header().e_type(endian),
            object::elf::ET_EXEC | object::elf::ET_DYN
        )
        || elf.elf_program_headers().is_empty()
    {
        bail!("glibc baseline artifact is not an x86-64 Linux executable ELF");
    }
    let sections = elf.elf_section_table();
    let mut requirements = 0;
    for section in sections.iter() {
        if let Some((mut needs, link)) = section.gnu_verneed(endian, data)? {
            let strings = sections.strings(endian, data, link)?;
            while let Some((_, mut aux)) = needs.next()? {
                while let Some(need) = aux.next()? {
                    let name = need.name(endian, strings)?;
                    if let Some(version) = name.strip_prefix(b"GLIBC_") {
                        check_glibc_version(version)?;
                        requirements += 1;
                    }
                }
            }
        }
    }
    if requirements == 0 {
        bail!("glibc baseline artifact has no verifiable GLIBC version requirements");
    }
    Ok(())
}

fn check_glibc_version(version: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(version).context("invalid GLIBC version")?;
    let parts = text
        .split('.')
        .map(str::parse::<u32>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("non-numeric GLIBC version requirement")?;
    if !(2..=3).contains(&parts.len())
        || parts[0] != 2
        || parts[1] > 17
        || (parts[1] == 17 && parts.get(2).copied().unwrap_or(0) > 0)
    {
        bail!("artifact requires GLIBC_{text}, exceeds GLIBC_2.17 baseline");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Validation<'a> {
    Wasm,
    NativeBuild,
    Glibc217,
    Musl(&'a str),
    Test,
    WindowsBuild(&'a str),
    WindowsTest(&'a str),
    DarwinBuild(&'a str),
    DarwinTest(&'a str),
    Arm64,
}

impl<'a> Validation<'a> {
    fn for_target(target: Option<&'a str>, test: bool) -> Self {
        match target {
            Some(t) if t == crate::cross_tools::WINDOWS_GNU || crate::msvc_tools::supported(t) => {
                if test {
                    Self::WindowsTest(t)
                } else {
                    Self::WindowsBuild(t)
                }
            }
            Some(t) if crate::darwin_tools::supported(t) || crate::ios_tools::supported(t) => {
                if test {
                    Self::DarwinTest(t)
                } else {
                    Self::DarwinBuild(t)
                }
            }
            _ if test => Self::Test,
            Some(WASM) => Self::Wasm,
            Some(t) if musl_target(t) => Self::Musl(t),
            Some(t) if glibc_target(t) => Self::Glibc217,
            Some(t) if crate::arm64_tools::supported(t) => Self::Arm64,
            _ => Self::NativeBuild,
        }
    }

    fn is_test(self) -> bool {
        matches!(
            self,
            Self::Test | Self::WindowsTest(_) | Self::DarwinTest(_)
        )
    }

    fn check_test_mode(self, mode: u32) -> Result<()> {
        if matches!(self, Self::Test | Self::DarwinTest(_)) && mode & 0o111 == 0 {
            bail!("selected test artifact is not executable");
        }
        Ok(())
    }

    /// Use the same target and artifact role for new frames and cache hits.
    fn check(self, name: &str, data: &[u8]) -> Result<()> {
        if self.is_test() && library_name(name) {
            bail!("selected test artifact has a library name: {name}");
        }
        match self {
            Self::Wasm => check_wasm(name, data),
            Self::Glibc217 => check_glibc_217(data),
            Self::Test => check_native_test(data),
            Self::Musl(target) => check_static_musl(data, target),
            Self::WindowsBuild(target) => {
                check_windows_for_target(data, name.ends_with(".exe"), target)
            }
            Self::WindowsTest(_) if !name.ends_with(".exe") => {
                bail!("selected Windows test is not an .exe")
            }
            Self::WindowsTest(target) => check_windows_for_target(data, true, target),
            Self::DarwinBuild(target) if name.ends_with(".dylib") => {
                check_darwin_image(data, target, object::ObjectKind::Dynamic)
            }
            Self::DarwinBuild(target) | Self::DarwinTest(target) => check_darwin(data, target),
            Self::Arm64 => crate::arm64_tools::validate_artifact(data),
            Self::NativeBuild => Ok(()), // Checked by path with check_libs.
        }
    }
}

#[cfg(all(test, unix))]
fn apply(
    dir: &Path,
    name: &str,
    mode: u32,
    size: u64,
    from: Option<&Path>,
    data: &[u8],
    validation: Validation<'_>,
) -> Result<PathBuf> {
    apply_frame(
        dir,
        name,
        mode,
        size,
        from.map(Basis::Zstd),
        data.take(data.len() as u64),
        validation,
    )
}

#[derive(Clone, Copy)]
enum Basis<'a> {
    Zstd(&'a Path),
    Predicted(&'a Path),
    PredictedV2(&'a Path),
    Checkout(&'a checkout::Pin),
}

struct TimedInput<R> {
    inner: R,
    reads: std::time::Duration,
}

impl<R: Read> Read for TimedInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = Instant::now();
        let result = self.inner.read(buf);
        self.reads += start.elapsed();
        result
    }
}

#[cfg(all(test, unix))]
fn apply_frame(
    dir: &Path,
    name: &str,
    mode: u32,
    size: u64,
    from: Option<Basis<'_>>,
    frame: std::io::Take<impl Read>,
    validation: Validation<'_>,
) -> Result<PathBuf> {
    install_frame(dir, name, mode, size, from, frame, validation).map(|installed| installed.path)
}

struct Installed {
    path: PathBuf,
    metadata: std::fs::Metadata,
    file: std::fs::File,
}

impl Installed {
    fn record(&self, id: String) -> Record {
        Record {
            id,
            size: self.metadata.len(),
            mtime: mtime_of(&self.metadata),
        }
    }
}

fn install_frame(
    dir: &Path,
    name: &str,
    mode: u32,
    size: u64,
    from: Option<Basis<'_>>,
    frame: std::io::Take<impl Read>,
    validation: Validation<'_>,
) -> Result<Installed> {
    let patch = from.is_some();
    if !safe_name(name) {
        bail!("unsafe artifact name {name:?}");
    }
    if validation.is_test() {
        validation.check_test_mode(mode)?;
        // Check before create_dir_all, which would otherwise follow a symlink
        // and create missing directories outside the target tree. A symlink at
        // the leaf would also redirect a same-name delta basis.
        let mut part = dir.to_path_buf();
        for component in Path::new(name).components() {
            part.push(component);
            if part.is_symlink() {
                bail!("unsafe selected test destination {name:?}");
            }
        }
    }
    let dst = dir.join(name);
    let parent = dst.parent().context("no parent")?;
    std::fs::create_dir_all(parent)?;
    if validation.is_test() && !parent.canonicalize()?.starts_with(dir.canonicalize()?) {
        bail!("selected test destination escapes target directory");
    }
    // Concurrent clients can fetch the same worker result. Never open or
    // unlink another transfer's staging name, including on a decode failure.
    // Keep it beside the executable for atomic publication and $ORIGIN.
    let (file, tmp) = tempfile::Builder::new()
        .suffix(".jrtmp")
        .tempfile_in(parent)?
        .into_parts();
    {
        let receiving = Instant::now();
        let len = frame.limit();
        let mut input = TimedInput {
            inner: frame,
            reads: Default::default(),
        };
        let mut frame = (&mut input).take(len);
        // The whole-file digest check of a version 2 recipe is verification.
        let mut checked = 0.0;
        if let Some(Basis::Checkout(pin)) = from {
            checked = pin
                .expand(size, frame, file)
                .context("could not decode checkout artifact (delta)")?;
        } else if let Some(Basis::PredictedV2(path)) = from {
            let old = std::fs::File::open(path).context("reading artifact basis (delta)")?;
            checked = prediction::expand_v2(&old, size, frame, file)
                .context("could not decode artifact (delta)")?;
        } else if let Some(Basis::Predicted(old)) = from {
            prediction::expand(old, size, frame, file)
                .context("could not decode artifact (delta)")?;
        } else {
            // Bound the input before buffering so the next protocol header stays
            // untouched. Read through EOF (including the checksum) but never
            // expand more than one byte beyond the advertised output size.
            let prefix = match from {
                Some(Basis::Zstd(path)) => prediction::read_prefix(path, 1 << 31)
                    .context("reading artifact basis (delta)")?,
                _ => Vec::new(),
            };
            let mut decoder = zstd::Decoder::with_ref_prefix(BufReader::new(&mut frame), &prefix)?;
            decoder.window_log_max(31)?;
            let mut output = file;
            let written = std::io::copy(&mut decoder.take(size.saturating_add(1)), &mut output)
                .with_context(|| {
                    format!(
                        "could not decode {name}{}",
                        if patch { " (delta)" } else { "" }
                    )
                })?;
            if written > size {
                bail!("{name}: decoded artifact exceeds {size} bytes");
            }
            if len != stream::TAG && frame.limit() != 0 {
                bail!("truncated compressed artifact frame for {name}");
            }
        }
        // A simultaneous install can replace dst immediately after persist.
        // Record only the inode we validated and pin it for any cache copy.
        let file = std::fs::File::open(&tmp)?;
        let metadata = file.metadata()?;
        let got = metadata.len();
        if got != size {
            bail!("{name}: {got} bytes, expected {size}");
        }
        // Client-wall partition: time spent reading the wire versus decoding
        // and writing the artifact, excluding the separate digest check.
        let receive = (receiving.elapsed().as_secs_f64() - checked).max(0.0);
        let read = input.reads.as_secs_f64().min(receive);
        crate::e2e::note("artifacts.receive", receive);
        crate::e2e::note("artifacts.wire_read", read);
        crate::e2e::note("artifacts.unpack_exposed", receive - read);
        let verifying = Instant::now();
        crate::sys::set_mode(&tmp, mode)?;
        let mapped;
        let owned;
        let bytes: &[u8] = if matches!(validation, Validation::NativeBuild) {
            &[]
        } else if len == stream::TAG {
            // Decoding has finished. This is our private scratch inode, not
            // a mutable build output or the published destination.
            mapped = unsafe { memmap2::Mmap::map(&file)? };
            &mapped
        } else {
            owned = std::fs::read(&tmp)?;
            &owned
        };
        validation.check(name, bytes)?;
        if matches!(validation, Validation::NativeBuild)
            && (mode & 0o111 != 0 || name.contains(".so") || name.ends_with(".dylib"))
        {
            check_libs(&tmp)?;
        }
        tmp.persist(&dst)?;
        crate::e2e::note(
            "artifacts.verify",
            verifying.elapsed().as_secs_f64() + checked,
        );
        Ok(Installed {
            path: dst,
            metadata,
            file,
        })
    }
}

/// Client side: bring back what the remote `build` (args, subcommand
/// first) produced. Returns a one-line summary.
pub(crate) fn fetch(
    args: &[String],
    start: f64,
    remote_cwd: &str,
    output: BuildOutput<'_>,
) -> Result<String> {
    retry_full(|full| fetch_inner(args, start, None, remote_cwd, full, output, None))
        .map(|(line, _)| line)
}

/// A delta only decodes against the exact base the machine remembers. When
/// the local copy changed under it (another build, a concurrent fetch), the
/// decode fails: ask once more, advertising nothing, so the machine sends
/// full copies instead of the whole build failing.
fn retry_full<T>(mut f: impl FnMut(bool) -> Result<T>) -> Result<T> {
    match f(false) {
        Err(e) if is_delta_failure(&e) => {
            eprintln!("justrust remote: delta did not apply ({e:#}); fetching full copies");
            f(true)
        }
        r => r,
    }
}

fn is_delta_failure(e: &anyhow::Error) -> bool {
    if e.is::<stream::TransferFailure>() {
        return false;
    }
    let s = format!("{e:#}");
    s.contains("(delta)") || s.contains("artifact delta against unknown base")
}

/// Selected Cargo test artifacts, with only local executable/filename paths.
/// Persisted at `<justrust runs>/<run-id>/selected-artifacts.json` by the client.
pub(crate) fn fetch_tests(
    args: &[String],
    start: f64,
    run_id: &str,
    remote_cwd: &str,
) -> Result<(String, Vec<serde_json::Value>)> {
    retry_full(|full| {
        fetch_inner(
            args,
            start,
            Some(run_id),
            remote_cwd,
            full,
            BuildOutput::Standard,
            None,
        )
    })
}

/// Never execute from the project's mutable target directory. Use an empty
/// private staging directory, no cached bases and no scan for old harnesses.
pub(crate) fn fetch_mac_tests(
    args: &[String],
    start: f64,
    run_id: &str,
    cwd: &str,
    tests: &mut Vec<Vec<u8>>,
) -> Result<String> {
    let staging = tempfile::tempdir()?;
    let (line, artifacts) = fetch_inner(
        args,
        start,
        Some(run_id),
        cwd,
        true,
        BuildOutput::Standard,
        Some(staging.path()),
    )?;
    let target = build_target(args)
        .filter(|t| crate::darwin_tools::supported(t))
        .context("expected macOS test target")?;
    let mut selected = std::collections::HashSet::new();
    let mut total = 0;
    anyhow::ensure!(
        (1..=256).contains(&artifacts.len()),
        "expected 1 to 256 selected Mac harnesses"
    );
    for artifact in &artifacts {
        let path = Path::new(
            artifact["executable"]
                .as_str()
                .context("missing test path")?,
        );
        anyhow::ensure!(
            selected.insert(path) && path.starts_with(staging.path()),
            "duplicate or invalid test selection"
        );
        let data = crate::macos_link::read(path)?;
        total += data.len() as u64;
        anyhow::ensure!(
            total <= crate::macos_link::MAX_BYTES,
            "Mac harnesses exceed 512 MiB"
        );
        check_darwin(&data, target)?;
        tests.push(data);
    }
    Ok(line)
}

/// Selected tests may have no File frame only when we advertised this copy.
/// Check the final path even for fresh frames, and validate reused bytes just
/// as we would before publishing a transfer. A bad basis gets one full retry.
fn verify_selected_test(
    dir: &Path,
    path: &Path,
    validation: Validation<'_>,
    have: &[Have],
    streamed: &std::collections::HashSet<String>,
) -> Result<()> {
    let name = path
        .strip_prefix(dir)?
        .to_str()
        .context("invalid test path")?;
    if !safe_name(name) || !path.is_file() || path.canonicalize()? != dir.canonicalize()?.join(name)
    {
        bail!(
            "missing or unsafe selected test executable: {}",
            path.display()
        );
    }
    if streamed.contains(name) {
        return Ok(());
    }
    let offered = have
        .iter()
        .find(|h| h.name == name && h.id.is_some())
        .with_context(|| format!("selected test executable was not downloaded: {name}"))?;
    let metadata = path.metadata()?;
    if mtime_of(&metadata) != offered.mtime {
        bail!("cached selected test changed (delta): {name}");
    }
    if cfg!(unix) {
        validation
            .check_test_mode(crate::sys::mode(&metadata, path))
            .context("invalid cached selected test mode (delta)")?;
    }
    validation
        .check(name, &std::fs::read(path)?)
        .with_context(|| format!("invalid cached selected test (delta): {name}"))
}

fn artifact_command(toolchain: Option<&str>) -> String {
    let pin = toolchain
        .map(|pin| {
            format!(
                "export JUSTRUST_TOOLCHAIN={}; ",
                crate::remote_build::shell_quote(pin)
            )
        })
        .unwrap_or_default();
    format!(
        "{pin}export PATH=\"$HOME/.cargo/bin:/opt/homebrew/bin:$HOME/.homebrew/bin:/usr/local/bin:$PATH\"; {} {ARG}",
        crate::remote_build::machine_justrust()
    )
}

fn artifact_command_response<T>(
    child: &mut std::process::Child,
    receive: impl FnOnce(&mut BufReader<std::process::ChildStdout>) -> T,
) -> Result<(T, std::process::ExitStatus, Vec<u8>)> {
    let mut stdout = BufReader::new(child.stdout.take().context("stdout")?);
    let mut stderr = child.stderr.take().context("stderr")?;
    // The native client forwards stderr synchronously while receiving frames.
    // Waiting for End before reading stderr can fill this pipe and prevent the
    // client from ever reading End. SSH peers can hit the same pipe cycle.
    // Retain every diagnostic byte, independently of stdout protocol parsing.
    let diagnostics = std::thread::Builder::new()
        .name("jr-artifact-stderr".into())
        .spawn(move || {
            let mut diagnostics = Vec::new();
            stderr.read_to_end(&mut diagnostics).map(|_| diagnostics)
        })
        .context("start artifact stderr reader")?;
    let response = receive(&mut stdout);
    // End and parser failures are both terminal for this stdout consumer. Do
    // not keep an unread pipe open while waiting for a peer's remaining output.
    drop(stdout);
    let status = child.wait();
    let diagnostics = diagnostics
        .join()
        .map_err(|_| anyhow::anyhow!("artifact stderr reader panicked"))?
        .context("read artifact stderr")?;
    let status = status?;
    Ok((response, status, diagnostics))
}

fn start_request(
    t: &crate::remote_backend::Target,
    prefix: &str,
    request: &impl Serialize,
) -> Result<std::process::Child> {
    let command = artifact_command(std::env::var("JUSTRUST_TOOLCHAIN").ok().as_deref());
    let mut child = t
        .command()
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting artifact transport")?;
    let mut si = child.stdin.take().context("stdin")?;
    si.write_all(prefix.as_bytes())?;
    serde_json::to_writer(&mut si, request)?;
    Ok(child)
}

fn fetch_inner(
    args: &[String],
    start: f64,
    test_run: Option<&str>,
    remote_cwd: &str,
    force_full: bool,
    build_output: BuildOutput<'_>,
    staging: Option<&Path>,
) -> Result<(String, Vec<serde_json::Value>)> {
    let t0 = Instant::now();
    let cwd = std::env::current_dir()?;
    let output = match build_output {
        BuildOutput::Darwin(output) => Some(output),
        _ => None,
    };
    let dir = if let Some(dir) = staging {
        dir.to_owned()
    } else if let Some(output) = output {
        output.profile_dir()?
    } else if test_run.is_some() {
        let os: Vec<OsString> = args.iter().map(OsString::from).collect();
        crate::slots::target_dir_in_result(&cwd, &os)?
    } else {
        profile_dir(&cwd, args)?
    };
    let target = build_target(args);
    let mut validation = Validation::for_target(target, test_run.is_some());
    // An untargeted build on an ssh machine with another OS or CPU yields that
    // machine's executables. A newer file built here is a different program.
    let foreign = target.is_none()
        && matches!(
            crate::remote_backend::load(),
            Some(crate::remote_backend::Backend::Ssh { ref host, ref opts })
                if foreign_platform(crate::remote::ssh_platform(host, opts).as_deref())
        );
    let mut records = load_records();
    // A newer locally built file is not evidence that it is this hosted
    // release. Only reuse files with known remote provenance for musl.
    let have = if force_full {
        Vec::new()
    } else if test_run.is_some() {
        recorded_have_list(&dir, &records)
    } else {
        have_list(&dir, &records)
    }
    .into_iter()
    .filter(|h| (matches!(validation, Validation::NativeBuild) && !foreign) || h.id.is_some())
    .filter(|h| output.is_none() || DarwinOutput::check_file(&dir, &h.name).is_ok())
    .filter(|h| {
        // Only the manifest tells us which cached tests are being reused.
        // Validate those below, not every binary in this target directory.
        if validation.is_test()
            || matches!(validation, Validation::NativeBuild | Validation::Musl(_))
        {
            return true;
        }
        std::fs::read(dir.join(&h.name)).is_ok_and(|data| validation.check(&h.name, &data).is_ok())
    })
    .collect();
    let backend = crate::remote_backend::load().context("no remote machine configured")?;
    let is_ssh_backend = matches!(backend, crate::remote_backend::Backend::Ssh { .. });
    let t = backend.ensure_ready()?;
    let mut req = Request {
        cwd: remote_cwd.to_owned(),
        args: artifact_args(build_output, args),
        start,
        have,
        test_run: test_run.map(str::to_owned),
        prediction_v1: !force_full
            && crate::procfs::meminfo().is_some_and(|mem| mem.available_mb >= 1024),
        prediction_v2: !force_full,
        large_prediction_v2: !force_full && test_run.is_none() && cfg!(target_os = "linux"),
        checkout_v1: None,
        stream_full_v1: true,
        anchors: !force_full,
    };
    let cache = (backend == crate::remote_backend::Backend::Hosted
        && matches!(build_output, BuildOutput::Standard)
        && matches!(validation, Validation::NativeBuild)
        && staging.is_none())
    .then(|| checkout::Cache::begin(&cwd, &dir, &req))
    .flatten();
    req.checkout_v1 = cache.as_ref().map(|c| c.offer.clone());
    let mut child = start_request(&t, "", &req)?;
    let mut files = 0;
    let mut patched = 0;
    let mut bytes = 0u64;
    let mut remote_dir = None;
    let mut selected = None;
    let mut streamed: std::collections::HashSet<String> = Default::default();
    let mut staged_bytes = 0_u64;
    let mut new_basis = None;
    let requested = Instant::now();
    let (res, st, err) = artifact_command_response(&mut child, |r| -> Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            // Header wait includes unhidden pack work and transport latency.
            // The next file may already have been encoded during this one.
            let waiting = Instant::now();
            if r.read_line(&mut line)? == 0 {
                bail!("the machine closed the artifact stream early");
            }
            let frame = serde_json::from_str::<Frame>(&line).context("bad artifact frame")?;
            match &frame {
                Frame::Hello { .. } => {
                    crate::e2e::note("artifacts.connect", requested.elapsed().as_secs_f64())
                }
                _ => crate::e2e::note("artifacts.encode", waiting.elapsed().as_secs_f64()),
            }
            let checkout_basis = checkout::validate(&frame, cache.as_ref())?;
            match frame {
                Frame::Hello { arch, os, dir } => {
                    if matches!(validation, Validation::NativeBuild)
                        && is_ssh_backend
                        && os == "macos"
                        && std::env::consts::OS != "macos"
                    {
                        validation = Validation::DarwinBuild(macos_target(&arch)?);
                    }
                    if matches!(validation, Validation::NativeBuild | Validation::Test)
                        && arch != std::env::consts::ARCH
                    {
                        bail!(
                            "the machine builds for {arch}, this machine is {}",
                            std::env::consts::ARCH
                        );
                    }
                    remote_dir = Some(PathBuf::from(dir));
                }
                Frame::Selected { artifacts } => {
                    if test_run.is_none() || selected.is_some() {
                        bail!("unexpected selected test artifacts");
                    }
                    let remote = remote_dir
                        .as_deref()
                        .context("missing artifact profile root")?;
                    let mut mapped = Vec::new();
                    for mut artifact in artifacts {
                        if artifact["reason"] != "compiler-artifact"
                            || artifact["profile"]["test"] != true
                        {
                            bail!("invalid selected test artifact");
                        }
                        let executable = artifact["executable"]
                            .as_str()
                            .context("missing test executable")?;
                        let name = Path::new(executable)
                            .strip_prefix(remote)?
                            .to_str()
                            .context("invalid test path")?;
                        if !safe_name(name) {
                            bail!("unsafe selected test path");
                        }
                        let local = dir.join(name).to_string_lossy().into_owned();
                        artifact["executable"] = serde_json::json!(local);
                        // Non-executable outputs were not downloaded. Never advertise
                        // stale remote rlibs or dep-info as local bundle inputs.
                        artifact["filenames"] = serde_json::json!([local]);
                        mapped.push(artifact);
                    }
                    selected = Some(mapped);
                }
                Frame::File {
                    name,
                    id,
                    mode,
                    size,
                    patch,
                    prediction_v1,
                    prediction_v2,
                    checkout_v1,
                    len,
                    pack_us,
                    base,
                } => {
                    staged_bytes = staged_bytes.saturating_add(size);
                    if staging.is_some()
                        && (patch
                            || base.is_some()
                            || staged_bytes > crate::macos_link::MAX_BYTES
                            || streamed.contains(&name)
                            || streamed.len() >= 256)
                    {
                        bail!("unexpected Mac harness frame");
                    }
                    if let Some(output) = output {
                        DarwinOutput::check_file(&output.profile_dir()?, &name)?;
                        if patch && !req.have.iter().any(|h| h.name == name && h.id.is_some()) {
                            bail!("unoffered macOS output basis");
                        }
                    }
                    if len == stream::TAG
                        && (!req.stream_full_v1
                            || patch
                            || base.is_some()
                            || prediction_v1
                            || prediction_v2
                            || size < stream::MIN_SIZE
                            || (test_run.is_some()
                                && (!valid_test_id(&id)
                                    || !streamed.is_empty()
                                    || selected.as_ref().is_none_or(|a| a.len() != 1))))
                    {
                        return Err(anyhow::anyhow!("unexpected streaming artifact")
                            .context(stream::TransferFailure));
                    }
                    if let Some(us) = pack_us {
                        let key = if len == stream::TAG {
                            "artifacts.stream_startup"
                        } else {
                            "artifacts.pack"
                        };
                        crate::e2e::note(key, us as f64 / 1e6);
                    }
                    if test_run.is_some()
                        && !selected.as_ref().is_some_and(|artifacts| {
                            artifacts
                                .iter()
                                .any(|a| a["executable"].as_str() == dir.join(&name).to_str())
                        })
                    {
                        bail!("unselected test artifact {name:?}");
                    }
                    // A base must be a file this stream already wrote and
                    // verified, never anything else in the target dir.
                    let from = match (&base, patch) {
                        (Some(b), false) if streamed.contains(b) => Some(dir.join(b)),
                        (Some(b), _) => bail!("artifact delta against unknown base {b:?}"),
                        (None, true) if checkout_v1 => None,
                        (None, true) => Some(dir.join(&name)),
                        (None, false) => None,
                    };
                    if (prediction_v1 || prediction_v2)
                        && ((prediction_v1 && prediction_v2)
                            || !(if prediction_v2 {
                                req.prediction_v2 && size <= req.v2_limit()
                            } else {
                                req.prediction_v1
                            })
                            || !patch
                            || base.is_some()
                            || (!checkout_v1
                                && !req.have.iter().any(|h| h.name == name && h.id.is_some())))
                    {
                        bail!("unnegotiated or unoffered artifact prediction (delta)");
                    }
                    let (installed, len) = if len == stream::TAG {
                        let mut chunks = stream::Chunks::new(&mut *r, size)?;
                        let dst = install_frame(
                            &dir,
                            &name,
                            mode,
                            size,
                            None,
                            (&mut chunks).take(stream::TAG),
                            validation,
                        )
                        .map_err(|e| e.context(stream::TransferFailure))?;
                        crate::e2e::note("artifacts.streamed_full_files", 1.);
                        (dst, chunks.total)
                    } else {
                        (
                            install_frame(
                                &dir,
                                &name,
                                mode,
                                size,
                                checkout_basis.map(Basis::Checkout).or_else(|| {
                                    from.as_deref().map(|p| {
                                        if prediction_v2 {
                                            Basis::PredictedV2(p)
                                        } else if prediction_v1 {
                                            Basis::Predicted(p)
                                        } else {
                                            Basis::Zstd(p)
                                        }
                                    })
                                }),
                                (&mut *r).take(len),
                                validation,
                            )?,
                            len,
                        )
                    };
                    streamed.insert(name.clone());
                    records.insert(installed.path.display().to_string(), installed.record(id));
                    if checkout_v1 {
                        new_basis = Some((installed.file, size));
                    }
                    files += 1;
                    patched += (patch || base.is_some()) as usize;
                    bytes += len;
                    crate::e2e::note("artifacts.bytes", len as f64);
                }
                Frame::End => return Ok(()),
            }
        }
    })?;
    let err = String::from_utf8_lossy(&err);
    if staging.is_none()
        && let Ok(p) = records_path()
    {
        let _ = std::fs::write(p, serde_json::to_vec(&records)?);
    }
    res.map_err(|e| {
        let err = err.trim();
        if err.is_empty() {
            e
        } else {
            e.context(err.to_string())
        }
    })?;
    if !st.success() {
        if err.trim().is_empty() {
            bail!("artifact command failed ({st})");
        }
        bail!("{}", err.trim());
    }
    if !err.is_empty() {
        eprint!("{err}");
    }
    let selected = if test_run.is_some() {
        let artifacts = selected.context("host did not return selected test manifest")?;
        for artifact in &artifacts {
            let path = Path::new(
                artifact["executable"]
                    .as_str()
                    .context("missing local executable")?,
            );
            verify_selected_test(&dir, path, validation, &req.have, &streamed)?;
        }
        artifacts
    } else {
        Vec::new()
    };
    if test_run.is_none() {
        ensure_requested_bins(&dir, args)?;
    }
    if let (Some(cache), Some((file, size))) = (cache, new_basis) {
        cache.remember(file, size);
    }
    Ok((
        if files == 0 && test_run.is_some() && !selected.is_empty() {
            format!(
                "selected test executables already up to date here ({:.2}s)",
                t0.elapsed().as_secs_f64()
            )
        } else if files == 0 && candidates(&dir).is_empty() {
            format!(
                "host returned no uplifted build artifacts ({:.2}s)",
                t0.elapsed().as_secs_f64()
            )
        } else if files == 0 {
            format!(
                "artifacts already up to date here ({:.2}s)",
                t0.elapsed().as_secs_f64()
            )
        } else {
            format!(
                "brought back {files} artifact{} ({:.1} MB, {patched} as delta) in {:.2}s",
                if files == 1 { "" } else { "s" },
                bytes as f64 / 1e6,
                t0.elapsed().as_secs_f64()
            )
        },
        selected,
    ))
}

/// Interoperability fixtures use the build machine’s CLI encoder.
#[cfg(all(test, unix))]
fn available() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        Command::new("zstd")
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_command_preserves_explicit_managed_pin_without_shell_injection() {
        let pin = "nightly-2026-10-08'; touch /unwanted; '";
        let command = artifact_command(Some(pin));
        assert!(command.starts_with(&format!(
            "export JUSTRUST_TOOLCHAIN={}; ",
            crate::remote_build::shell_quote(pin)
        )));
        // This client's own copy on the machine when there is one, else the
        // shared path.
        assert!(command.ends_with(" __artifacts"));
        assert!(command.contains("/.cargo/bin/justrust"));
        assert!(!artifact_command(None).contains("JUSTRUST_TOOLCHAIN="));
    }

    #[cfg(unix)]
    #[test]
    fn artifact_response_drains_large_stderr_before_end_and_preserves_status() {
        use std::os::unix::process::CommandExt;
        use std::sync::mpsc;
        use std::time::Duration;

        for code in [0, 37] {
            // Real pipe backpressure, not an in-memory reader: stderr exceeds
            // pipe capacity before the peer can emit its terminal stdout frame.
            let mut child = Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(
                        "head -c 1048576 /dev/zero >&2; printf '{{\"t\":\"End\"}}\\n'; exit {code}"
                    ),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            let pid = child.id();
            let (finished, completion) = mpsc::channel();
            let watchdog = std::thread::spawn(move || {
                if completion.recv_timeout(Duration::from_secs(10)).is_err() {
                    // Kill only this fixture's process group, including head,
                    // so a regression fails boundedly without leaking a child.
                    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                    true
                } else {
                    false
                }
            });
            let result = artifact_command_response(&mut child, |stdout| {
                let mut line = String::new();
                stdout.read_line(&mut line).map(|_| line)
            });
            let _ = finished.send(());
            assert!(
                !watchdog.join().unwrap(),
                "artifact response deadlocked on a full stderr pipe before End (exit {code})"
            );
            let (line, status, diagnostics) = result.unwrap();
            assert_eq!(
                serde_json::from_str::<Frame>(&line.unwrap()).unwrap(),
                Frame::End
            );
            assert_eq!(status.code(), Some(code));
            assert_eq!(diagnostics, vec![0; 1048576]);
        }
    }

    fn pe_fixture(machine: u16, dll: bool) -> Vec<u8> {
        let mut bytes = vec![0; 1024];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&128u32.to_le_bytes());
        bytes[128..132].copy_from_slice(b"PE\0\0");
        bytes[132..134].copy_from_slice(&machine.to_le_bytes());
        bytes[134..136].copy_from_slice(&1u16.to_le_bytes());
        bytes[148..150].copy_from_slice(&240u16.to_le_bytes());
        bytes[150..152].copy_from_slice(&(if dll { 0x2022u16 } else { 0x22u16 }).to_le_bytes());
        bytes[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        bytes[184..188].copy_from_slice(&4096u32.to_le_bytes());
        bytes[188..192].copy_from_slice(&512u32.to_le_bytes());
        bytes[208..212].copy_from_slice(&8192u32.to_le_bytes());
        bytes[212..216].copy_from_slice(&512u32.to_le_bytes());
        bytes[260..264].copy_from_slice(&16u32.to_le_bytes());
        bytes[392..397].copy_from_slice(b".text");
        bytes[400..404].copy_from_slice(&1u32.to_le_bytes());
        bytes[404..408].copy_from_slice(&4096u32.to_le_bytes());
        bytes[408..412].copy_from_slice(&512u32.to_le_bytes());
        bytes[412..416].copy_from_slice(&512u32.to_le_bytes());
        bytes[428..432].copy_from_slice(&0x60000020u32.to_le_bytes());
        bytes
    }

    #[test]
    fn windows_artifacts_require_x86_64_pe_and_tests_cannot_be_dlls() {
        check_windows(&pe_fixture(0x8664, false), true).unwrap();
        assert!(check_windows(&pe_fixture(0x8664, true), false).is_ok());
        assert!(check_windows(&pe_fixture(0x8664, true), true).is_err());
        assert!(check_windows(&pe_fixture(0xaa64, false), true).is_err());
        assert!(check_windows(b"#!/bin/sh\necho not a PE", true).is_err());
        assert!(
            check_windows(
                &elf_fixture(object::elf::EM_X86_64, object::elf::PT_LOAD, false),
                true
            )
            .is_err()
        );
        assert!(artifact_name("test.exe", 0o644));
        assert!(artifact_name("runtime.dll", 0o644));
        let mut not_executable = pe_fixture(0x8664, false);
        not_executable[150..152].copy_from_slice(&0u16.to_le_bytes());
        assert!(check_windows(&not_executable, true).is_err());
        assert!(check_windows(&pe_fixture(0x8664, false)[..512], true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn selected_windows_test_needs_exe_not_unix_executable_mode() {
        let root = std::env::temp_dir().join(format!("jr-selected-pe-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let exe = root.join("test.exe");
        std::fs::write(&exe, pe_fixture(0x8664, false)).unwrap();
        crate::sys::set_mode(&exe, 0o644).unwrap();
        let events = [
            serde_json::json!({"reason":"compiler-artifact", "profile":{"test":true}, "executable":exe}),
            serde_json::json!({"reason":"build-finished", "success":true}),
        ];
        let output = events
            .into_iter()
            .map(|event| {
                serde_json::to_string(&crate::record::OutputLine {
                    t: 0.0,
                    s: "o".into(),
                    l: event.to_string(),
                })
                .unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(selected_tests(&root, &output, true).unwrap().len(), 1);
        assert!(selected_tests(&root, &output, false).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn selected_tests_use_only_successful_cargo_artifacts() {
        let selected_tests = |root: &Path, output: &str| super::selected_tests(root, output, false);
        let root = std::env::temp_dir().join(format!("jr-selected-{}", std::process::id()));
        std::fs::create_dir_all(root.join("debug/deps")).unwrap();
        let selected = root.join("debug/deps/selected-123");
        let stale = root.join("debug/deps/stale-456");
        for p in [&selected, &stale] {
            std::fs::write(p, b"not executed").unwrap();
            crate::sys::set_mode(p, 0o755).unwrap();
        }
        let artifact = |p: &Path, test| {
            serde_json::json!({
                "reason": "compiler-artifact", "profile": {"test": test},
                "executable": p, "fresh": true,
            })
        };
        let log = |values: Vec<serde_json::Value>| {
            values
                .into_iter()
                .map(|v| {
                    serde_json::to_string(&crate::record::OutputLine {
                        t: 0.0,
                        s: "o".into(),
                        l: v.to_string(),
                    })
                    .unwrap()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let success = serde_json::json!({"reason":"build-finished","success":true});
        let output = log(vec![
            artifact(&selected, true),
            artifact(&stale, false),
            success.clone(),
        ]);
        let got = selected_tests(&root, &output).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["executable"], serde_json::json!(selected));
        assert!(selected_tests(&root, &log(vec![artifact(&selected, true)])).is_err());
        assert!(
            selected_tests(
                &root,
                &log(vec![
                    artifact(&selected, true),
                    serde_json::json!({"reason":"build-finished","success":false})
                ])
            )
            .is_err()
        );
        assert!(
            selected_tests(
                &root,
                &log(vec![
                    artifact(&selected, true),
                    serde_json::json!({"reason":"build-finished","success":false}),
                    success.clone(),
                ])
            )
            .is_err()
        );
        assert!(
            selected_tests(
                &root,
                &log(vec![artifact(Path::new("/bin/sh"), true), success.clone()])
            )
            .is_err()
        );
        let escape = root.join("debug/deps/escape");
        std::os::unix::fs::symlink("/bin/sh", &escape).unwrap();
        assert!(
            selected_tests(&root, &log(vec![artifact(&escape, true), success.clone()])).is_err()
        );
        let traversal = root.join("debug/deps/../deps/selected-123");
        assert!(selected_tests(&root, &log(vec![artifact(&traversal, true), success])).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_run_must_be_a_cargo_flag() {
        let args = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(test_no_run(&args(&["test", "--no-run"])));
        assert!(!test_no_run(&args(&["test", "--", "--no-run"])));
        assert!(!test_no_run(&args(&["build", "--no-run"])));
        assert!(!test_no_run(&args(&["test"])));
    }

    #[test]
    fn baseline_target_normalizes_only_the_approved_selector() {
        assert_eq!(rust_target(GLIBC_217_TARGET), "x86_64-unknown-linux-gnu");
        for target in [
            "x86_64-unknown-linux-gnu.2.18",
            "x86_64-unknown-linux-gnu.2.17.0",
            "x86_64-unknown-linux-gnu.2.17/../bad",
        ] {
            assert!(!glibc_target(target));
            assert_eq!(rust_target(target), target);
        }
        let args = ["zigbuild", "--release", "--target", GLIBC_217_TARGET].map(OsString::from);
        assert_eq!(
            crate::slots::profile_dir(&args),
            Path::new("x86_64-unknown-linux-gnu/release")
        );
    }

    #[test]
    fn artifact_request_normalizes_zig_target_without_changing_build_args() {
        for target in [
            vec!["--target", GLIBC_217_TARGET],
            vec!["--target=x86_64-unknown-linux-gnu.2.17"],
        ] {
            let args: Vec<String> = ["zigbuild", "--profile", "selfdev"]
                .into_iter()
                .chain(target)
                .map(str::to_owned)
                .collect();
            let normalized = artifact_args(BuildOutput::Standard, &args);
            assert_eq!(build_target(&args), Some(GLIBC_217_TARGET));
            assert_eq!(build_target(&normalized), Some("x86_64-unknown-linux-gnu"));
            let os: Vec<OsString> = normalized.iter().map(OsString::from).collect();
            assert_eq!(
                crate::slots::profile_dir(&os),
                Path::new("x86_64-unknown-linux-gnu/selfdev")
            );
        }
        let args = vec![
            "build".into(),
            "--".into(),
            format!("--target={GLIBC_217_TARGET}"),
        ];
        assert_eq!(artifact_args(BuildOutput::Standard, &args), args);
    }

    #[test]
    fn empty_stream_cannot_satisfy_an_explicit_binary_request() {
        let root = std::env::temp_dir().join(format!("jr-artifacts-bin-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let args = ["zigbuild", "--bin", "jcode"].map(str::to_owned);
        assert!(ensure_requested_bins(&root, &args).is_err());
        std::fs::write(root.join("jcode"), b"binary").unwrap();
        assert!(ensure_requested_bins(&root, &args).is_ok());
        let args = ["build", "--bin=jcode", "--target=x86_64-pc-windows-gnu"].map(str::to_owned);
        assert!(ensure_requested_bins(&root, &args).is_err());
        std::fs::write(root.join("jcode.exe"), b"binary").unwrap();
        assert!(ensure_requested_bins(&root, &args).is_ok());
        assert!(ensure_requested_bins(&root, &["build".into(), "--lib".into()]).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn glibc_fixture(version: &str) -> Vec<u8> {
        let mut bytes = elf_fixture(object::elf::EM_X86_64, object::elf::PT_LOAD, false);
        // Three ELF section headers: null, version needs, linked string table.
        bytes.resize(416, 0);
        bytes[40..48].copy_from_slice(&136u64.to_le_bytes());
        bytes[58..60].copy_from_slice(&64u16.to_le_bytes());
        bytes[60..62].copy_from_slice(&3u16.to_le_bytes());
        bytes[62..64].copy_from_slice(&2u16.to_le_bytes());
        let needs = 200;
        bytes[needs + 4..needs + 8].copy_from_slice(&object::elf::SHT_GNU_VERNEED.to_le_bytes());
        bytes[needs + 24..needs + 32].copy_from_slice(&328u64.to_le_bytes());
        bytes[needs + 32..needs + 40].copy_from_slice(&32u64.to_le_bytes());
        bytes[needs + 40..needs + 44].copy_from_slice(&2u32.to_le_bytes());
        let strings = 264;
        bytes[strings + 4..strings + 8].copy_from_slice(&object::elf::SHT_STRTAB.to_le_bytes());
        bytes[strings + 24..strings + 32].copy_from_slice(&360u64.to_le_bytes());
        let names = format!("\0libc.so.6\0GLIBC_{version}\0");
        bytes[strings + 32..strings + 40].copy_from_slice(&(names.len() as u64).to_le_bytes());
        bytes[328..330].copy_from_slice(&1u16.to_le_bytes());
        bytes[330..332].copy_from_slice(&1u16.to_le_bytes());
        bytes[332..336].copy_from_slice(&1u32.to_le_bytes());
        bytes[336..340].copy_from_slice(&16u32.to_le_bytes());
        bytes[352..356].copy_from_slice(&11u32.to_le_bytes());
        bytes[360..360 + names.len()].copy_from_slice(names.as_bytes());
        bytes
    }

    #[test]
    fn glibc_baseline_checks_elf_version_needs_not_arbitrary_strings() {
        for version in ["2.2.5", "2.3.4", "2.17"] {
            let mut data = glibc_fixture(version);
            data.extend_from_slice(b"GLIBC_2.99");
            check_glibc_217(&data).unwrap();
        }
        for version in ["2.18", "2.39", "2.17.1", "PRIVATE", "ABI_DT_RELR", "2.x"] {
            assert!(
                check_glibc_217(&glibc_fixture(version)).is_err(),
                "{version}"
            );
        }
        let mut wrong_arch = glibc_fixture("2.17");
        wrong_arch[18..20].copy_from_slice(&object::elf::EM_AARCH64.to_le_bytes());
        assert!(check_glibc_217(&wrong_arch).is_err());
        let mut malformed = glibc_fixture("2.17");
        malformed[336..340].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(check_glibc_217(&malformed).is_err());
        assert!(
            check_glibc_217(&elf_fixture(
                object::elf::EM_X86_64,
                object::elf::PT_LOAD,
                false
            ))
            .is_err()
        );
        assert!(check_glibc_217(b"GLIBC_2.17").is_err());
    }

    #[test]
    fn msvc_pe_architecture_must_match_request() {
        let arm = pe_fixture(0xaa64, false);
        check_windows_for_target(&arm, true, "aarch64-pc-windows-msvc").unwrap();
        assert!(check_windows_for_target(&arm, true, "x86_64-pc-windows-msvc").is_err());
        assert!(
            check_windows_for_target(&pe_fixture(0x8664, false), true, "aarch64-pc-windows-msvc")
                .is_err()
        );
        assert!(check_windows_for_target(&arm, true, "untrusted-target").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn bundled_prefix_round_trip_rejects_bad_frames_before_publication() {
        let root = std::env::temp_dir().join(format!("jr-prefix-{}", crate::record::new_run_id()));
        std::fs::create_dir_all(&root).unwrap();
        let basis = root.join("app");
        let src = root.join("input");
        let payload = root.join("payload");
        let mut data: Vec<u8> = (0u32..8192).flat_map(u32::to_le_bytes).collect();
        std::fs::write(&basis, &data).unwrap();
        data[1024] ^= 1;
        std::fs::write(&src, &data).unwrap();
        encode_bundled(&src, Some(&basis), &payload).unwrap();
        let encoded = std::fs::read(payload).unwrap();
        assert!(encoded.len() < 256);
        let unpack = |bytes: &[u8], size| {
            apply(
                &root,
                "app",
                0o644,
                size,
                Some(&basis),
                bytes,
                Validation::NativeBuild,
            )
        };
        let size = data.len() as u64;
        let mut corrupt = encoded.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(is_delta_failure(&unpack(&corrupt, size).unwrap_err()));
        assert!(unpack(&encoded[..encoded.len() - 1], size).is_err());
        assert!(unpack(&encoded, size - 1).is_err());
        unpack(&encoded, size).unwrap();
        assert_eq!(std::fs::read(basis).unwrap(), data);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn wasm_bin_round_trip_checks_module_before_replacing() {
        let root = std::env::temp_dir().join(format!("jr-wasm-{}", crate::record::new_run_id()));
        std::fs::create_dir_all(&root).unwrap();
        let args = [
            "build".into(),
            format!("--target={WASM}"),
            "--bin=app".into(),
        ];
        let module = b"\0asm\x01\0\0\0";
        for body in [module, b"not wasm"] {
            let src = root.join("input");
            std::fs::write(&src, body).unwrap();
            let compressed = root.join("payload.zst");
            encode_bundled(&root.join("input"), None, &compressed).unwrap();
            let encoded = std::fs::read(compressed).unwrap();
            let result = apply(
                &root,
                "app.wasm",
                0o644,
                body.len() as u64,
                None,
                &encoded,
                Validation::Wasm,
            );
            assert_eq!(result.is_ok(), body == module);
            assert_eq!(std::fs::read(root.join("app.wasm")).unwrap(), module);
        }
        ensure_requested_bins(&root, &args).unwrap();
        assert_eq!(build_candidates(&root, &args)[0].0, "app.wasm");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn glibc_baseline_rejects_before_replacing_artifacts() {
        if !available() {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("jr-glibc-art-{}", crate::record::new_run_id()));
        std::fs::create_dir_all(&root).unwrap();
        let destination = root.join("app");
        std::fs::write(&destination, b"keep original").unwrap();
        for version in ["2.39", "2.17"] {
            let body = glibc_fixture(version);
            let mut child = Command::new("zstd")
                .args(["-q", "-c"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&body).unwrap();
            let encoded = child.wait_with_output().unwrap();
            assert!(encoded.status.success());
            let result = apply(
                &root,
                "app",
                0o755,
                body.len() as u64,
                None,
                &encoded.stdout,
                Validation::Glibc217,
            );
            if version == "2.39" {
                assert!(result.is_err());
                assert_eq!(std::fs::read(&destination).unwrap(), b"keep original");
                assert!(!root.join(".app.jrtmp").exists());
            } else {
                result.unwrap();
                assert_eq!(std::fs::read(&destination).unwrap(), body);
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn elf_fixture(machine: u16, kind: u32, needed: bool) -> Vec<u8> {
        let mut bytes = vec![0; 136];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&object::elf::ET_EXEC.to_le_bytes());
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
        bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
        bytes[64..68].copy_from_slice(&kind.to_le_bytes());
        bytes[72..80].copy_from_slice(&120u64.to_le_bytes());
        bytes[96..104].copy_from_slice(&16u64.to_le_bytes());
        if needed {
            bytes[120..128].copy_from_slice(&(object::elf::DT_NEEDED as u64).to_le_bytes());
        }
        bytes
    }

    #[test]
    fn static_musl_requires_matching_elf_without_dynamic_dependencies() {
        for (target, machine) in [
            ("x86_64-unknown-linux-musl", object::elf::EM_X86_64),
            ("aarch64-unknown-linux-musl", object::elf::EM_AARCH64),
        ] {
            assert!(
                check_static_musl(&elf_fixture(machine, object::elf::PT_LOAD, false), target)
                    .is_ok()
            );
            assert!(
                check_static_musl(
                    &elf_fixture(machine, object::elf::PT_DYNAMIC, false),
                    target
                )
                .is_ok()
            );
            assert!(
                check_static_musl(&elf_fixture(machine, object::elf::PT_INTERP, false), target)
                    .is_err()
            );
            assert!(
                check_static_musl(&elf_fixture(machine, object::elf::PT_DYNAMIC, true), target)
                    .is_err()
            );
            assert!(
                check_static_musl(
                    &elf_fixture(object::elf::EM_ARM, object::elf::PT_LOAD, false),
                    target
                )
                .is_err()
            );
            assert!(check_static_musl(b"not ELF", target).is_err());
        }
    }

    #[test]
    fn explicit_target_forms_and_separator() {
        let s = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(
            build_target(&s(&["build", "--target", "x86_64-unknown-linux-gnu"])),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            build_target(&s(&["build", "--target=x86_64-unknown-linux-gnu"])),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(build_target(&s(&["build", "--", "--target=ignored"])), None);
        assert_eq!(build_target(&s(&["build", "--target"])), Some(""));
        assert_eq!(
            build_target(&s(&["build", "--target=a", "--target=b"])),
            Some("")
        );
        assert_eq!(
            build_target(&s(&["build", "--target", "a", "--target=a"])),
            Some("")
        );
    }

    fn have(id: Option<&str>, mtime: f64) -> Have {
        Have {
            name: "x".into(),
            id: id.map(str::to_string),
            mtime,
        }
    }

    #[test]
    fn names() {
        assert!(artifact_name("justrust", 0o755));
        assert!(artifact_name("libfoo.so", 0o644));
        assert!(artifact_name("libfoo.dylib", 0o644));
        assert!(!artifact_name("justrust.d", 0o755));
        assert!(!artifact_name("libfoo.rlib", 0o644));
        assert!(!artifact_name("notes.txt", 0o644));
        assert!(!artifact_name(".justrust.jrtmp", 0o755));
        assert!(is_hashed("demo-0123456789abcdef"));
        assert!(is_hashed("libdemo-0123456789abcdef.so"));
        assert!(!is_hashed("demo"));
        assert!(!is_hashed("my-tool"));
        assert!(safe_name("examples/demo"));
        assert!(!safe_name("../x"));
        assert!(!safe_name("/etc/passwd"));
        assert!(!safe_name(""));
    }

    #[test]
    fn only_a_known_different_platform_is_foreign() {
        let here = crate::remote::local_platform();
        assert!(!foreign_platform(None));
        assert!(!foreign_platform(Some(&here)));
        assert!(foreign_platform(Some("Plan9 mips")));
    }

    #[test]
    fn needed_rules() {
        // Same id: never.
        assert!(!needed(Some(&have(Some("a"), 1.0)), "a", 100.0, 100.0));
        // Built by this run: always.
        assert!(needed(None, "a", 100.0, 100.0));
        // Fresh CI runner must receive cached output even when Cargo did no work.
        assert!(needed(None, "a", 10.0, 100.0));
        // Client copy came from us and differs: send.
        assert!(needed(Some(&have(Some("b"), 50.0)), "a", 10.0, 100.0));
        // Client built it itself, older than ours: send. Newer: keep.
        assert!(needed(Some(&have(None, 5.0)), "a", 10.0, 100.0));
        assert!(!needed(Some(&have(None, 20.0)), "a", 10.0, 100.0));
    }

    #[test]
    fn delta_failure_retries_once_with_full_copies() {
        let mut calls = Vec::new();
        let r: Result<u32> = retry_full(|full| {
            calls.push(full);
            if calls.len() == 1 {
                bail!("could not decode jcode (delta)")
            }
            Ok(7)
        });
        assert_eq!(r.unwrap(), 7);
        assert_eq!(calls, vec![false, true]);
        // Other failures are not retried.
        let mut n = 0;
        let r: Result<()> = retry_full(|full| {
            assert!(!full);
            n += 1;
            bail!("could not decode jcode")
        });
        assert!(r.is_err());
        assert_eq!(n, 1);
    }

    /// Full round trip through serve and apply, then a delta against the
    /// copy sent the first time. Needs `zstd`. Unix only: artifacts are
    /// picked by their executable bit, which Windows files do not have.
    #[cfg(unix)]
    #[test]
    fn round_trip_full_then_delta() {
        if !available() {
            return;
        }
        let root = std::env::temp_dir().join(format!("jr-art-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (remote, local, sent) = (root.join("r"), root.join("l"), root.join("sent"));
        for d in [&remote, &local, &sent] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut body: Vec<u8> = (0..400_000u32)
            .flat_map(|i| (i * 7).to_le_bytes())
            .collect();
        let write = |p: &Path, b: &[u8]| {
            std::fs::write(p, b).unwrap();
            crate::sys::set_mode(p, 0o755).unwrap();
        };
        write(&remote.join("app"), &body);
        std::fs::write(remote.join("app.d"), b"dep info").unwrap();
        let run = |have: Vec<Have>| -> Vec<(String, u64, bool)> {
            let req = Request {
                cwd: String::new(),
                args: vec![],
                // All outputs predate this request, as in a warm-host CI build.
                start: crate::sys::mtime_f64(&std::fs::metadata(remote.join("app")).unwrap())
                    + 60.0,
                have,
                test_run: None,
                prediction_v1: false,
                prediction_v2: false,
                large_prediction_v2: false,
                checkout_v1: None,
                anchors: true,
                stream_full_v1: false,
            };
            let mut out = Vec::new();
            serve_dir(&remote, &req, &sent, &mut out).unwrap();
            let mut r = BufReader::new(&out[..]);
            let mut got = Vec::new();
            let mut line = String::new();
            loop {
                line.clear();
                r.read_line(&mut line).unwrap();
                match serde_json::from_str::<Frame>(&line).unwrap() {
                    Frame::Hello { .. } => {}
                    Frame::Selected { .. } => panic!("unexpected selected manifest"),
                    Frame::File {
                        name,
                        id: _,
                        mode,
                        size,
                        patch,
                        prediction_v1: _,
                        prediction_v2: _,
                        checkout_v1: _,
                        pack_us: _,
                        len,
                        base,
                    } => {
                        let mut d = vec![0; len as usize];
                        r.read_exact(&mut d).unwrap();
                        let from = match (&base, patch) {
                            (Some(b), _) => Some(local.join(b)),
                            (None, true) => Some(local.join(&name)),
                            (None, false) => None,
                        };
                        apply(
                            &local,
                            &name,
                            mode,
                            size,
                            from.as_deref(),
                            &d,
                            Validation::NativeBuild,
                        )
                        .unwrap();
                        got.push((name, len, patch));
                    }
                    Frame::End => return got,
                }
            }
        };
        let first = run(vec![]);
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(!first[0].2);
        assert_eq!(std::fs::read(local.join("app")).unwrap(), body);
        // The client now holds the sent copy: an unchanged artifact is skipped.
        let id = id_of(&std::fs::metadata(remote.join("app")).unwrap());
        let mt = mtime_of(&std::fs::metadata(local.join("app")).unwrap());
        let h = vec![Have {
            name: "app".into(),
            id: Some(id.clone()),
            mtime: mt,
        }];
        assert!(run(h.clone()).is_empty());
        // A small change comes back as a delta and reproduces the file.
        body[1000..1010].copy_from_slice(b"0123456789");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&remote.join("app"), &body);
        let second = run(h);
        assert_eq!(second.len(), 1);
        assert!(second[0].2, "{second:?}");
        assert!(second[0].1 < first[0].1 / 10, "{second:?} vs {first:?}");
        assert_eq!(std::fs::read(local.join("app")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn acknowledged_selected_snapshots_are_gone_before_next_frame() {
        if !available() {
            return;
        }
        let root = TestScratch::new(&std::env::temp_dir()).unwrap();
        let names = ["warm", "first", "second"];
        for name in names {
            std::fs::write(root.0.join(name), vec![42; 1 << 20]).unwrap();
            crate::sys::set_mode(&root.0.join(name), 0o751).unwrap();
        }
        let mut req = Request {
            cwd: "fixture".into(),
            args: vec![],
            start: 0.0,
            have: vec![],
            test_run: Some("fixture".into()),
            anchors: true,
            stream_full_v1: false,
            prediction_v1: false,
            prediction_v2: false,
            large_prediction_v2: false,
            checkout_v1: None,
        };
        let run = |names: &[&str], req: &Request, mixed: bool| {
            let scratch = TestScratch::new(&root.0).unwrap();
            let path = scratch.0.clone();
            let files = names
                .iter()
                .map(|&n| (n.to_owned(), root.0.join(n).metadata().unwrap()))
                .collect();
            let mut frames = Vec::new();
            produce_files(
                &root.0,
                req,
                &root.0,
                Some(scratch),
                files,
                &mut |mut frame, mut data| {
                    // Compare deterministic protocol fields, not this run's wall clock.
                    if let Frame::File { pack_us, .. } = &mut frame {
                        assert!(pack_us.take().is_some());
                    }
                    if mixed {
                        assert!(!path.join("0.new").exists());
                        if !frames.is_empty() {
                            assert!(path.join("1.new").is_file());
                        }
                    }
                    let mut bytes = Vec::new();
                    data.read_to_end(&mut bytes)?;
                    frames.push((frame, bytes));
                    Ok(())
                },
            )
            .unwrap();
            frames
        };
        let warm = run(&names[..1], &req, false);
        let Frame::File { id, .. } = &warm[0].0 else {
            panic!()
        };
        req.have.push(Have {
            name: "warm".into(),
            id: Some(id.clone()),
            mtime: 0.0,
        });
        assert!(run(&names[..1], &req, false).is_empty());
        // An offered but unpublished basis must still fall back to a full frame.
        req.have.push(Have {
            name: "first".into(),
            id: Some(id.clone()),
            mtime: 0.0,
        });
        let reference = run(&names[1..], &req, false);
        let mixed = run(&names, &req, true);
        assert_eq!(mixed, reference); // headers, modes, order and compressed bytes
        assert_eq!(mixed.len(), 2);
        assert!(
            matches!(&mixed[0].0, Frame::File { name, mode: 0o751, patch: false, base: None, .. } if name == "first")
        );
        assert!(
            matches!(&mixed[1].0, Frame::File { name, mode: 0o751, patch: false, base: Some(base), .. } if name == "second" && base == "first")
        );
    }

    #[test]
    fn anchor_picks_closest_similar_earlier_file() {
        let mb = 1u64 << 20;
        let s = |n: &str, size| (n.to_string(), size, PathBuf::from(n));
        let streamed = vec![s("tiny", 1000), s("a", 20 * mb), s("b", 26 * mb)];
        assert_eq!(anchor(&streamed, 25 * mb).unwrap().0, "b");
        assert_eq!(anchor(&streamed, 19 * mb).unwrap().0, "a");
        // Small files and very different sizes are sent whole.
        assert!(anchor(&streamed, 1000).is_none());
        assert!(anchor(&streamed, 80 * mb).is_none());
        assert!(anchor(&[], 20 * mb).is_none());
    }

    /// Two new, similar test binaries in one stream: the second comes back
    /// as a delta against the first, and both are reproduced exactly.
    #[cfg(unix)]
    #[test]
    fn similar_new_files_stream_as_deltas_of_each_other() {
        if !available() {
            return;
        }
        let root = std::env::temp_dir().join(format!("jr-art-anchor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (remote, local, sent) = (root.join("r"), root.join("l"), root.join("sent"));
        for d in [&remote, &local, &sent] {
            std::fs::create_dir_all(d).unwrap();
        }
        // Incompressible shared body, so only a delta can make it small.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let shared: Vec<u8> = (0..(3usize << 20))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let mut one = shared.clone();
        one.extend_from_slice(b"first test binary");
        let mut two = shared;
        two.extend_from_slice(b"second test binary");
        for (n, b) in [("one", &one), ("two", &two)] {
            std::fs::write(remote.join(n), b).unwrap();
            crate::sys::set_mode(&remote.join(n), 0o755).unwrap();
        }
        let req = Request {
            cwd: String::new(),
            args: vec![],
            start: 0.0,
            have: vec![],
            test_run: None,
            prediction_v1: false,
            prediction_v2: false,
            large_prediction_v2: false,
            checkout_v1: None,
            anchors: true,
            stream_full_v1: false,
        };
        let mut out = Vec::new();
        serve_dir(&remote, &req, &sent, &mut out).unwrap();
        let mut r = BufReader::new(&out[..]);
        let mut line = String::new();
        let mut lens = Vec::new();
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            match serde_json::from_str::<Frame>(&line).unwrap() {
                Frame::File {
                    name,
                    mode,
                    size,
                    len,
                    base,
                    ..
                } => {
                    let mut d = vec![0; len as usize];
                    r.read_exact(&mut d).unwrap();
                    let from = base.as_ref().map(|b| local.join(b));
                    apply(
                        &local,
                        &name,
                        mode,
                        size,
                        from.as_deref(),
                        &d,
                        Validation::NativeBuild,
                    )
                    .unwrap();
                    lens.push((name, len, base));
                }
                Frame::End => break,
                _ => {}
            }
        }
        assert_eq!(lens.len(), 2, "{lens:?}");
        assert!(lens[0].2.is_none());
        assert_eq!(lens[1].2.as_deref(), Some(lens[0].0.as_str()));
        assert!(lens[1].1 < lens[0].1 / 20, "{lens:?}");
        assert_eq!(std::fs::read(local.join("one")).unwrap(), one);
        assert_eq!(std::fs::read(local.join("two")).unwrap(), two);
        let _ = std::fs::remove_dir_all(&root);
    }
}
