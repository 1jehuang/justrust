//! Automatic local vs remote routing for `justrust check|clippy|test`.
//!
//! Every agent-mode build asks [`maybe_remote`] first. It returns (build
//! locally) unless the build belongs on the remote machine, in which case it
//! runs the build remotely and exits with its code.
//!
//! Signed in to hosted builds, the default is hosted-first (`nolocal.rs`):
//! every build hosted can serve goes there, history and recent failures
//! notwithstanding, and an infrastructure failure ends the command with
//! triage steps instead of a local compile. `justrust local on` restores
//! the router and the fallback described below.
//!
//! Without a hosted account local is the default and costs nothing extra:
//! - `JUSTRUST_REMOTE=0|off`: always local, nothing is read.
//! - `run` and debug `build` are always local (their artifacts are needed
//!   here). An optimized `build` routes on history like the rest and brings
//!   its binaries back as zstd deltas (`remote_artifacts.rs`).
//! - No backend configured, or the machine is not known to be up: local,
//!   with no network call, no daemon start, and no machine start.
//! - `JUSTRUST_REMOTE=1|force`: remote for check, clippy and test, starting
//!   the machine if needed.
//!
//! The prediction uses the run index: for this cwd and these exact args,
//! the median of the last few local walls against the median of the last
//! few remote client walls (what the caller actually waited, sync and ssh
//! included). With no recent remote sample, a command whose local median
//! is over [`EXPLORE_LOCAL_SECS`] tries remote once to get one. Remote
//! samples expire after [`REMOTE_MAX_AGE`], so a command that lost on
//! remote is retried now and then.
//!
//! With local compiles on, any infrastructure failure falls back to a local
//! build, says so in one line, and pauses auto routing for [`FAIL_BACKOFF`]
//! seconds.

use std::ffi::OsString;
use std::path::Path;

use crate::remote_backend::{self, Backend};
use crate::remote_build::{self, Infra};
use crate::summary::IndexEntry;

/// Local median above which a command with no remote sample tries remote.
const EXPLORE_LOCAL_SECS: f64 = 3.0;
/// Same for an optimized `build`, which also pays the artifact download.
const EXPLORE_BUILD_SECS: f64 = 5.0;
/// Samples per side used for the median.
const RECENT: usize = 5;
/// Local samples older than this are ignored (seconds).
const LOCAL_MAX_AGE: f64 = 14.0 * 86400.0;
/// Remote samples older than this are ignored, so remote gets re-explored.
const REMOTE_MAX_AGE: f64 = 2.0 * 86400.0;
/// Remote must win by this factor and by at least [`MIN_GAIN_SECS`].
const WIN_FACTOR: f64 = 0.8;
const MIN_GAIN_SECS: f64 = 0.5;
/// Fixed client cost of a remote call when the client wall is unknown.
const REMOTE_OVERHEAD_SECS: f64 = 0.6;
/// After an infrastructure failure, auto routing stays local this long.
const FAIL_BACKOFF: f64 = 600.0;
/// The AWS machine stops itself after this many idle minutes by default.
const DEFAULT_IDLE_MINUTES: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Off,
    /// The router: remote only when predicted faster.
    Auto,
    Force,
    /// `JUSTRUST_REMOTE` unset: remote when signed in to hosted builds (API
    /// key or subscription), else the router.
    Default,
}

pub fn mode() -> Mode {
    required_mode(requested_mode(), remote_required())
}

/// A local-build prohibition alone is not a request for a native runtime.
pub(crate) fn requested_mode() -> Mode {
    mode_from(std::env::var("JUSTRUST_REMOTE").ok().as_deref())
}

fn remote_required() -> bool {
    crate::nolocal::disabled()
        || matches!(
            std::env::var("JUSTRUST_REMOTE_REQUIRED").as_deref(),
            Ok("1" | "true" | "yes")
        )
}

fn required_mode(mode: Mode, required: bool) -> Mode {
    if required && mode != Mode::Off {
        Mode::Force
    } else {
        mode
    }
}

fn mode_from(v: Option<&str>) -> Mode {
    match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "no" | "false" | "local") => Mode::Off,
        Some("1" | "force" | "on" | "yes" | "true" | "remote") => Mode::Force,
        Some("auto" | "router") => Mode::Auto,
        _ => Mode::Default,
    }
}

/// On by default. `JUSTRUST_REQUIRE_LOCAL_REASON=0` (env, or the shared
/// Jcode env file) turns it off. When on,
/// a requested local build (`--local`, JUSTRUST_REMOTE=off) must say why,
/// so local builds that should have been hosted can be traced.
pub fn require_local_reason() -> bool {
    !crate::remote_hosted::setting("JUSTRUST_REQUIRE_LOCAL_REASON").is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

/// The recorded reason for a requested local build, or the refusal message.
fn local_request_reason(why: Option<&str>, required: bool) -> Result<String, String> {
    match why.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => Ok(format!("JUSTRUST_REMOTE=off: {w}")),
        None if required => Err(
            "justrust: local build requested without a reason. Use --local=\"<why>\" \
(or JUSTRUST_LOCAL_REASON=<why>), e.g. --local=\"local-only test needs GPU\". \
Required by JUSTRUST_REQUIRE_LOCAL_REASON; omit --local/JUSTRUST_REMOTE=off to build hosted."
                .to_string(),
        ),
        None => Ok("JUSTRUST_REMOTE=off".to_string()),
    }
}

/// Subcommands that may run remotely.
fn routable(sub: &str) -> bool {
    matches!(sub, "check" | "clippy" | "test")
}

/// iOS builds route to hosted only with a managed SDK ID to select there.
fn ios_sdk_selected() -> bool {
    std::env::var("JUSTRUST_DARWIN_SDK")
        .is_ok_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Cross execution is never allowed. Additional platform paths are build-only.
fn extra_zig_target(target: &str) -> bool {
    crate::remote_artifacts::glibc_target(target) || crate::darwin_tools::supported(target)
}

// Only explicit, single-target commands have a portable output path. Never
// infer a target from the environment for artifact return or run wasm tests.
fn portable_wasm(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("build" | "check" | "clippy")
    ) && crate::remote_artifacts::build_target(args) == Some(crate::remote_artifacts::WASM)
        && !custom_target_dir(args)
}

/// Only Linux hosted workers offer portable Darwin compiles. Native test
/// execution and the managed `zigbuild` path are separate operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DarwinRoute {
    Other,
    LinuxCross,
}

fn darwin_worker() -> Option<&'static str> {
    let platform = crate::hosted_worker::platform().ok()?;
    // The Linux worker does not receive client output-directory overrides.
    if platform == "linux"
        && ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|dir| !dir.is_empty()))
    {
        return None;
    }
    Some(platform)
}

fn darwin_route(
    args: &[String],
    backend: Option<&Backend>,
    worker: impl FnOnce() -> Option<&'static str>,
) -> DarwinRoute {
    let target = crate::remote_artifacts::build_target(args);
    if backend != Some(&Backend::Hosted) || !target.is_some_and(crate::darwin_tools::supported) {
        return DarwinRoute::Other;
    }
    match worker() {
        Some("linux") if portable_darwin_command(args) => DarwinRoute::LinuxCross,
        _ => DarwinRoute::Other,
    }
}

fn darwin_compile_only(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("build" | "check" | "clippy")
    ) || crate::remote_artifacts::test_no_run(args)
}

fn has_cargo_config(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--config" || arg.starts_with("--config="))
}

fn portable_darwin_command(args: &[String]) -> bool {
    darwin_compile_only(args) && !custom_target_dir(args) && !has_cargo_config(args)
}

/// An inferred CLI flag would override Cargo's project or user target. Do not
/// guess through included or unreadable configuration, or echo config values.
fn cargo_target_unset(cwd: &Path, cargo_home: Option<&Path>) -> bool {
    cargo_configs_allow(cwd, cargo_home, |config| {
        config.get("build").and_then(|b| b.get("target")).is_none()
            && config
                .get("env")
                .and_then(|e| e.get("CARGO_BUILD_TARGET"))
                .is_none()
    })
}

pub(crate) fn cargo_configs_allow(
    cwd: &Path,
    cargo_home: Option<&Path>,
    mut allows: impl FnMut(&toml::Table) -> bool,
) -> bool {
    let dirs = cwd
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(cargo_home.map(Path::to_owned));
    for dir in dirs {
        // Cargo prefers the extensionless file when both exist.
        for name in ["config", "config.toml"] {
            let text = match std::fs::read_to_string(dir.join(name)) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            };
            let Ok(config) = toml::from_str::<toml::Table>(&text) else {
                return false;
            };
            if config.contains_key("include") || !allows(&config) {
                return false;
            }
            break;
        }
    }
    true
}

/// Only change the hosted copy. Local selection or fallback must still run
/// Cargo's original argv and use its ordinary native output directory.
pub(crate) fn hosted_darwin_default(
    args: &mut Vec<String>,
    backend: Option<&Backend>,
) -> anyhow::Result<Option<&'static str>> {
    if !cfg!(target_os = "macos")
        || std::env::var_os(ON_AGENT).is_some()
        || crate::support::active()
        || crate::hosted_worker::platform()? != "linux"
    {
        return Ok(None);
    }
    infer_darwin_target(
        args,
        backend,
        std::env::consts::ARCH,
        std::env::var_os("CARGO_BUILD_TARGET"),
        || {
            let home = std::env::var_os("CARGO_HOME")
                .filter(|h| !h.is_empty())
                .map(std::path::PathBuf::from)
                .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")));
            std::env::current_dir().is_ok_and(|cwd| cargo_target_unset(&cwd, home.as_deref()))
        },
    )
}

fn infer_darwin_target(
    args: &mut Vec<String>,
    backend: Option<&Backend>,
    arch: &str,
    env_target: Option<OsString>,
    config_allows_default: impl FnOnce() -> bool,
) -> anyhow::Result<Option<&'static str>> {
    if backend != Some(&Backend::Hosted)
        || !darwin_compile_only(args)
        || crate::remote_artifacts::build_target(args).is_some()
        || env_target.is_some_and(|t| !t.is_empty())
    {
        return Ok(None);
    }
    let target = match arch {
        "aarch64" => "aarch64-apple-darwin",
        "x86_64" => "x86_64-apple-darwin",
        _ => anyhow::bail!("unknown macOS client architecture, pass an explicit --target"),
    };
    anyhow::ensure!(
        !has_cargo_config(args)
            && !args
                .iter()
                .take_while(|a| a.as_str() != "--")
                .any(|a| a.starts_with("-C"))
            && config_allows_default(),
        "cannot infer a hosted macOS target with this Cargo configuration. Check build.target, remove --config or -C and pass an explicit --target"
    );
    args.insert(1, format!("--target={target}"));
    Ok(Some(target))
}

pub(crate) fn report_darwin_default(target: Option<&str>) {
    if let Some(target) = target {
        eprintln!(
            "justrust: hosted Linux, inferred --target {target} from this macOS client (pass --target to override)"
        );
    }
}

/// Also used by nested `remote` commands, which bypass the router. Native
/// execution has its own preflight. No environment target is forwarded to Linux.
pub(crate) fn validate_hosted_request(full: &[OsString]) -> anyhow::Result<()> {
    let command: Vec<_> = full
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let darwin = darwin_route(&command, Some(&Backend::Hosted), darwin_worker);
    validate_hosted_target(&command, std::env::var_os("CARGO_BUILD_TARGET"), darwin)
}

fn validate_hosted_target(
    args: &[String],
    env_target: Option<OsString>,
    darwin: DarwinRoute,
) -> anyhow::Result<()> {
    let target = match crate::remote_artifacts::build_target(args) {
        None if env_target.is_some_and(|t| !t.is_empty()) => {
            anyhow::bail!(
                "hosted commands do not forward CARGO_BUILD_TARGET. Pass an explicit --target instead"
            )
        }
        None | Some("x86_64-unknown-linux-gnu") => return Ok(()),
        Some("") => anyhow::bail!("expected one explicit --target"),
        Some(target) => target,
    };
    let sub = args.first().map(String::as_str).unwrap_or_default();
    if darwin == DarwinRoute::LinuxCross
        || portable_wasm(args)
        || (sub == "zigbuild" && extra_zig_target(target))
        || (matches!(sub, "build" | "zigbuild") && crate::remote_artifacts::musl_target(target))
        || (target == crate::cross_tools::WINDOWS_GNU
            && (sub == "build" || crate::remote_artifacts::test_no_run(args)))
        || (sub == "build"
            && (crate::msvc_tools::supported(target)
                || crate::arm64_tools::supported(target)
                || (crate::ios_tools::supported(target) && ios_sdk_selected()))
            && routable_build_on(args, darwin))
    {
        return Ok(());
    }
    if sub == "test"
        && crate::darwin_tools::supported(target)
        && !crate::remote_artifacts::test_no_run(args)
    {
        anyhow::bail!(
            "unsupported hosted target for test execution. Use test --no-run to compile macOS tests, then run them on a compatible Mac"
        );
    }
    if sub == "build" && crate::msvc_tools::supported(target) {
        anyhow::bail!(
            "hosted Windows MSVC cross-builds require --release and a standard output directory"
        );
    }
    anyhow::bail!("unsupported hosted target or operation. Pass one supported --target")
}

/// A `build` whose outputs can be returned efficiently: optimized native
/// builds and explicitly managed cross-release targets. Unmanaged cross builds
/// and debug binaries stay local, except explicit Windows GNU, Wasm and
/// hosted Linux-to-Darwin builds.
fn routable_build_on(args: &[String], darwin: DarwinRoute) -> bool {
    let zig = args.first().map(String::as_str) == Some("zigbuild");
    if !zig && args.first().map(String::as_str) != Some("build") {
        return false;
    }
    if custom_target_dir(args) {
        return false;
    }
    if zig {
        if !crate::remote_artifacts::build_target(args)
            .is_some_and(|t| crate::remote_artifacts::musl_target(t) || extra_zig_target(t))
        {
            return false;
        }
    } else if let Some(target) = crate::remote_artifacts::build_target(args) {
        if crate::msvc_tools::supported(target)
            || crate::arm64_tools::supported(target)
            || (crate::ios_tools::supported(target) && ios_sdk_selected())
        {
            let os: Vec<OsString> = args.iter().map(OsString::from).collect();
            return crate::slots::profile_dir(&os).file_name()
                != Some(std::ffi::OsStr::new("debug"));
        }
        if target == crate::cross_tools::WINDOWS_GNU
            || target == crate::remote_artifacts::WASM
            || darwin == DarwinRoute::LinuxCross
        {
            // Explicit cross artifacts are requested locally even for debug.
            return true;
        }
        let native = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
        if target != native && !crate::remote_artifacts::musl_target(target) {
            return false;
        }
    }
    let os: Vec<OsString> = args.iter().map(OsString::from).collect();
    // Debug binaries come back larger than they are worth on AC power when
    // this machine may compile. On battery, or when local compiles are not
    // the default, the download is the cheaper side.
    crate::slots::profile_dir(&os).file_name() != Some(std::ffi::OsStr::new("debug"))
        || crate::sys::battery_discharging()
        || debug_build_comes_back(crate::nolocal::policy(), hosted_account())
}

/// Signed in with the hosted backend: the account hosted-first applies to.
fn hosted_account() -> bool {
    remote_backend::load() == Some(Backend::Hosted) && crate::remote_hosted::signed_in()
}

/// A debug `build` is worth bringing back when the alternative is refused
/// (`local off`) or is not the default for this account (hosted-first).
fn debug_build_comes_back(policy: crate::nolocal::Policy, hosted_account: bool) -> bool {
    use crate::nolocal::Policy;
    match policy {
        Policy::Off => true,
        Policy::HostedFirst => hosted_account,
        Policy::On => false,
    }
}

const HOSTED_FIRST: &str =
    "hosted-first default; --local=\"<why>\" to build here, `justrust local on` for the router";

/// Hosted-first: a signed-in hosted account's builds skip the router, the
/// failure backoff and the local fallback. An explicit `--auto` still gets
/// the router, an explicit `--local` still builds here.
fn hosted_first(m: Mode, backend: &Backend) -> bool {
    hosted_first_applies(
        crate::nolocal::policy(),
        m,
        *backend == Backend::Hosted && crate::remote_hosted::signed_in(),
    )
}

fn hosted_first_applies(policy: crate::nolocal::Policy, m: Mode, hosted_account: bool) -> bool {
    policy == crate::nolocal::Policy::HostedFirst && m == Mode::Default && hosted_account
}

/// A hosted failure ends the command instead of compiling here: always when
/// remote is required, and for a hosted account unless local compiles are on.
fn refuses_fallback(policy: crate::nolocal::Policy, required: bool, hosted_account: bool) -> bool {
    required || (policy != crate::nolocal::Policy::On && hosted_account)
}

const ON_BATTERY: &str = "on battery: hosted regardless of history or recent failures";

/// On battery a local compile drains the laptop: skip the router, the
/// failure backoff, and the local fallback whenever hosted is usable.
/// An explicit `--auto` (JUSTRUST_REMOTE=auto) still gets the router.
fn on_battery_hosted(m: Mode, backend: &Backend) -> bool {
    m == Mode::Default
        && *backend == Backend::Hosted
        && crate::remote_hosted::signed_in()
        && crate::sys::battery_discharging()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    Local(String),
    Remote(String),
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// The routing decision for `args` (subcommand first) run in `cwd`, from
/// the index entries. `client_wall` gives what the caller waited for a
/// remote entry. Pure, so it can be tested with synthetic history.
fn decide(
    args: &[String],
    build: bool,
    cwd: &str,
    entries: &[IndexEntry],
    client_wall: &dyn Fn(&IndexEntry) -> f64,
    now: f64,
) -> Choice {
    let Some(sub) = args.first() else {
        return Choice::Local("no subcommand".into());
    };
    if !routable(sub) && !build {
        return Choice::Local(local_only(sub, args));
    }
    let same: Vec<&IndexEntry> = entries
        .iter()
        .filter(|e| e.cwd == cwd && e.args == args && e.wall > 0.0)
        // Interrupted runs say nothing about cost.
        .filter(|e| !matches!(e.exit, 130 | 137 | 143))
        .collect();
    let recent = |remote: bool, max_age: f64| -> Vec<&IndexEntry> {
        let mut v: Vec<&IndexEntry> = same
            .iter()
            .copied()
            .filter(|e| e.remote.is_some() == remote && now - e.start <= max_age)
            .collect();
        v.sort_by(|a, b| b.start.total_cmp(&a.start));
        v.truncate(RECENT);
        v
    };
    let local = median(
        recent(false, LOCAL_MAX_AGE)
            .iter()
            .map(|e| e.wall)
            .collect(),
    );
    let remote = median(
        recent(true, REMOTE_MAX_AGE)
            .iter()
            .map(|e| client_wall(e))
            .collect(),
    );
    match (local, remote) {
        (None, None) => Choice::Local(NO_HISTORY.into()),
        (Some(l), None)
            if l > if build {
                EXPLORE_BUILD_SECS
            } else {
                EXPLORE_LOCAL_SECS
            } =>
        {
            Choice::Remote(format!(
                "trying remote: local ~{l:.1}s, no recent remote sample for this command"
            ))
        }
        (Some(l), None) => Choice::Local(format!(
            "local ~{l:.1}s, too short to be worth trying remote"
        )),
        // Remote-only history (local samples aged out): stay remote while
        // it is cheap, else take a fresh local sample.
        (None, Some(r)) if r <= EXPLORE_LOCAL_SECS => {
            Choice::Remote(format!("remote ~{r:.1}s, no recent local sample"))
        }
        (None, Some(r)) => Choice::Local(format!(
            "remote ~{r:.1}s, taking a fresh local sample for this command"
        )),
        (Some(l), Some(r)) if r < l * WIN_FACTOR && l - r >= MIN_GAIN_SECS => Choice::Remote(
            format!("local ~{l:.1}s vs remote ~{r:.1}s for this command"),
        ),
        (Some(l), Some(r)) => Choice::Local(format!(
            "local ~{l:.1}s vs remote ~{r:.1}s for this command"
        )),
    }
}

/// A command with no history in a workspace with no build output yet is a
/// cold build: dependencies dominate it, and the running machine has them
/// in its cache and more cores. Send it there.
fn cold_rule(c: Choice, cold: bool) -> Choice {
    match c {
        Choice::Local(why) if cold && why == NO_HISTORY => Choice::Remote(
            "cold target dir, no history: building where the dependency cache is warm".into(),
        ),
        c => c,
    }
}

const NO_HISTORY: &str = "no history for this command";

fn custom_target_dir(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--target-dir" || arg.starts_with("--target-dir="))
}

/// Only a foreground `build --remote` can redirect verified release products.
/// Ordinary routing, native Macs and support sessions keep their original rules.
pub(crate) fn explicit_darwin_output(full: &[OsString]) -> anyhow::Result<Option<i32>> {
    if !full
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--target-dir" || a.to_str().is_some_and(|v| v.starts_with("--target-dir=")))
        || remote_backend::load() != Some(Backend::Hosted)
    {
        return Ok(None);
    }
    let mut args: Vec<_> = full
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let inferred = hosted_darwin_default(&mut args, Some(&Backend::Hosted))?;
    if !crate::remote_artifacts::build_target(&args).is_some_and(crate::darwin_tools::supported) {
        return Ok(None);
    }
    anyhow::ensure!(
        full.iter().all(|a| a.to_str().is_some()),
        "expected UTF-8 build arguments"
    );
    let output = crate::remote_artifacts::DarwinOutput::take(&mut args)?;
    anyhow::ensure!(
        darwin_route(&args, Some(&Backend::Hosted), darwin_worker) == DarwinRoute::LinuxCross,
        "use hosted Linux without CARGO_TARGET_DIR or CARGO_BUILD_TARGET_DIR"
    );
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    args.insert(end, output.worker_flag());
    report_darwin_default(inferred);
    eprintln!("justrust: remote (hosted Linux, macOS release with client --target-dir)");
    match remote_build::run_remote_with_output("build", &args[1..], true, Some(&output))? {
        Ok(outcome) => Ok(Some(outcome.code)),
        Err(Infra(reason)) => anyhow::bail!("{}", crate::nolocal::without_local_promise(&reason)),
    }
}

fn local_only(sub: &str, args: &[String]) -> String {
    match sub {
        "build" if custom_target_dir(args) && crate::remote_artifacts::build_target(args).is_some_and(crate::darwin_tools::supported) => {
            "macOS --target-dir needs an explicit `justrust build --remote --release` on hosted Linux, or remove --target-dir".into()
        }
        "build" | "zigbuild" if custom_target_dir(args) => {
            "custom --target-dir is not supported by remote artifact return; remove --target-dir to allow hosted builds (even --remote cannot route this configuration)".into()
        }
        "build" | "zigbuild" => {
            "debug and cross `build` run locally (only optimized builds come back cheaply)".into()
        }
        _ => format!("`{sub}` always runs locally"),
    }
}

/// Ask the sync daemon to connect to the machine in the background (never
/// starts a stopped one), so this build's rustc shims can fetch dependency
/// entries from it. Costs a socket write when the daemon runs.
/// `warm` for a local-only build: only when a backend is configured and
/// its machine is known to be up (no network, never starts it), and only
/// for commands that compile.
fn warm_if_up(full: &[OsString]) {
    let compiles = full
        .first()
        .and_then(|s| s.to_str())
        .is_some_and(|s| matches!(s, "check" | "clippy" | "test" | "build" | "run"));
    if compiles
        && let Some(b) = remote_backend::load()
        && b.may_open_link(false)
    {
        warm();
    }
}

fn warm() {
    if !crate::peercache::enabled() {
        return;
    }
    if let Ok(s) = crate::remote_daemon::connect() {
        let mut w = &s;
        let _ = crate::remote_proto::write_frame(&mut w, &crate::remote_proto::Msg::Warm, &[]);
    }
}

/// Local median above which a signed-in hosted user may start the machine.
const HOSTED_START_LOCAL_SECS: f64 = 20.0;

/// Hosted is the default, but a command that recently finished locally in
/// under this many seconds stays local: hosted overhead (sync, queueing,
/// output) is a second or more, so it cannot win by enough.
const HOSTED_MIN_LOCAL_SECS: f64 = 5.0;

/// Hosted default exception: fast, warm local history for this command.
/// Without local history we stay hosted (the local target dir may be stale).
pub fn hosted_stays_local(local: Option<f64>, cold_target: bool) -> Option<String> {
    match local {
        Some(l) if !cold_target && l < HOSTED_MIN_LOCAL_SECS => Some(format!(
            "local ~{l:.1}s for this command, under the {HOSTED_MIN_LOCAL_SECS:.0}s hosted threshold"
        )),
        _ => None,
    }
}

/// Conservative hosted-first fast path: only routes a lightweight `check` to
/// local when we are confident (warm target, bounded dirty-set scan, and
/// recent local history or warm resident worker) that it will beat the remote
/// network RTT floor.
fn conservative_local_fast_path(
    sub: &str,
    args: &[String],
    now: f64,
) -> Option<crate::estimate::LocalFastPrediction> {
    if !crate::estimate::is_lightweight_check(sub, args) {
        return None;
    }
    let cwd_path = std::env::current_dir().ok()?;
    let cold = cold_target(&cwd_path);
    if cold {
        return None;
    }
    let cwd = cwd_path.to_string_lossy().into_owned();
    let entries = load_entries(&cwd);
    let local_med = local_median(args, &cwd, &entries, now)?;
    let last_local = crate::estimate::last_local_finish(args, &cwd, &entries, now, LOCAL_MAX_AGE)?;
    let floor =
        crate::estimate::remote_rtt_floor(&entries, now, REMOTE_MAX_AGE, remote_client_wall);
    let workspace_root = cwd_path
        .ancestors()
        .find(|d| d.join("Cargo.lock").exists())
        .or_else(|| cwd_path.ancestors().find(|d| d.join("Cargo.toml").exists()))
        .unwrap_or(&cwd_path);
    let dirty = crate::estimate::scan_dirty_scope(workspace_root, last_local);
    let resident_warm = crate::estimate::resident_worker_warm(now);
    crate::estimate::predict_local_beats_rtt_floor(&crate::estimate::LocalEstimateInput {
        sub: sub.to_string(),
        args: args.to_vec(),
        cold_target: cold,
        local_median_secs: Some(local_med),
        remote_rtt_floor_secs: floor,
        dirty,
        resident_warm,
    })
}

/// Median local wall for exactly these args in `cwd`, recent samples only.
fn local_median(args: &[String], cwd: &str, entries: &[IndexEntry], now: f64) -> Option<f64> {
    let mut v: Vec<&IndexEntry> = entries
        .iter()
        .filter(|e| e.cwd == cwd && e.args == args && e.wall > 0.0 && e.remote.is_none())
        .filter(|e| !matches!(e.exit, 130 | 137 | 143) && now - e.start <= LOCAL_MAX_AGE)
        .collect();
    v.sort_by(|a, b| b.start.total_cmp(&a.start));
    v.truncate(RECENT);
    median(v.iter().map(|e| e.wall).collect())
}

/// Hosted, machine not up: worth starting it for this build? Only when
/// the local build is predicted slow, or there is no local sample and the
/// workspace has never been built here.
pub fn hosted_start_worth_it(local: Option<f64>, cold_target: bool) -> Option<String> {
    match local {
        Some(l) if l > HOSTED_START_LOCAL_SECS => {
            Some(format!("local ~{l:.0}s, starting the hosted build machine"))
        }
        None if cold_target => {
            Some("cold target dir, no local sample: starting the hosted build machine".into())
        }
        _ => None,
    }
}

/// No `target/` with build output next to the workspace's Cargo.lock.
fn cold_target(cwd: &Path) -> bool {
    if let Some(t) = std::env::var_os("CARGO_TARGET_DIR") {
        return !Path::new(&t).join("debug").exists();
    }
    let Some(root) = cwd
        .ancestors()
        .find(|d| d.join("Cargo.lock").exists())
        .or_else(|| cwd.ancestors().find(|d| d.join("Cargo.toml").exists()))
    else {
        return false;
    };
    !root.join("target/debug").exists()
}

/// Index entries for `cwd` only. Lines for other directories are skipped
/// before parsing, so this stays cheap on a large index.
fn load_entries(cwd: &str) -> Vec<IndexEntry> {
    let Ok(path) = crate::paths::index_file() else {
        return Vec::new();
    };
    let Ok(s) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    entries_for_cwd(&s, cwd)
}

fn entries_for_cwd(s: &str, cwd: &str) -> Vec<IndexEntry> {
    let needle = format!("\"cwd\":{}", serde_json::to_string(cwd).unwrap_or_default());
    let finder = memchr::memmem::Finder::new(needle.as_bytes());
    let mut remaining = s.as_bytes();
    let mut entries = Vec::new();
    while let Some(hit) = finder.find(remaining) {
        let start = memchr::memrchr(b'\n', &remaining[..hit]).map_or(0, |i| i + 1);
        let after = hit + needle.len();
        let end = memchr::memchr(b'\n', &remaining[after..]).map_or(remaining.len(), |i| after + i);
        if let Ok(entry) = serde_json::from_slice(&remaining[start..end]) {
            entries.push(entry);
        }
        remaining = remaining.get(end + 1..).unwrap_or_default();
    }
    entries
}

/// What the client waited for a remote run, from its local summary. Sync
/// time beyond [`SYNC_ALLOWANCE_SECS`] is a one-time cost (the first mirror
/// of a repository, or after a reconnect): the daemon pushes later edits as
/// they are saved, before the build asks, so it is not charged again.
fn remote_client_wall(e: &IndexEntry) -> f64 {
    let remote = crate::paths::runs_dir()
        .ok()
        .and_then(|d| std::fs::read(d.join(&e.id).join("summary.json")).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .map(|v| v["remote"].clone());
    let Some(r) = remote else {
        return e.wall + REMOTE_OVERHEAD_SECS;
    };
    match r["client_wall"].as_f64().filter(|w| *w > 0.0) {
        Some(w) => {
            let sync = r["sync_ms"].as_f64().unwrap_or(0.0) / 1000.0;
            (w - (sync - SYNC_ALLOWANCE_SECS).max(0.0)).max(e.wall)
        }
        None => e.wall + REMOTE_OVERHEAD_SECS,
    }
}

/// Sync on the critical path that is charged to every remote run.
const SYNC_ALLOWANCE_SECS: f64 = 0.2;

fn file_mtime(p: &Path) -> Option<f64> {
    std::fs::metadata(p)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

/// The AWS machine stops itself when idle without telling us, leaving a
/// stale cached IP. Starting it is never acceptable in auto mode, so only
/// trust the IP if something shows the machine alive recently enough: the
/// last status probe (with its idle countdown), the last remote run, or the
/// IP being written.
fn aws_recently_alive(now: f64, last_remote_run: Option<f64>) -> bool {
    let Ok(dir) = crate::remote::dir() else {
        return false;
    };
    let idle_secs = std::fs::read(dir.join("state.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["idle_minutes"].as_f64())
        .filter(|m| *m > 0.0)
        .unwrap_or(DEFAULT_IDLE_MINUTES)
        * 60.0;
    let mut until = 0.0f64;
    if let Some(t) = file_mtime(&dir.join("ip")) {
        until = until.max(t + idle_secs);
    }
    if let Some(t) = last_remote_run {
        until = until.max(t + idle_secs);
    }
    if let Some(p) = std::fs::read(dir.join("probe-v3.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        && p["ok"].as_bool() == Some(true)
        && let Some(at) = p["at"].as_f64()
    {
        let left = p["idle_left_min"].as_f64().unwrap_or(0.0) * 60.0;
        until = until.max(at + left.max(0.0));
    }
    now < until
}

fn fail_file() -> Option<std::path::PathBuf> {
    crate::remote::dir().ok().map(|d| d.join("route-fail"))
}

/// True when the cached SSH probe shows the remote machine runs a different OS
/// or CPU architecture than this host (e.g. macOS arm64 remote vs Linux x86_64
/// client). Cross-OS `check`, `clippy`, and `test` work on the remote host,
/// whereas an un-targeted `build` or `test --no-run` produces remote-native
/// executables (Mach-O on macOS) that cannot execute locally unless `--remote`
/// (`Mode::Force`) or an explicit `--target` was requested.
fn ssh_remote_cross_host(backend: Option<&Backend>) -> bool {
    let Some(Backend::Ssh { host, opts }) = backend else {
        return false;
    };
    // Unknown (unreachable machine): let the remote attempt report it.
    crate::remote::ssh_platform(host, opts)
        .is_some_and(|p| crate::remote::platform_differs(&p, &crate::remote::local_platform()))
}

fn recently_failed(now: f64) -> bool {
    fail_file()
        .and_then(|f| file_mtime(&f))
        .is_some_and(|t| now - t < FAIL_BACKOFF)
}

/// The local-fallback reason during a backoff, naming the failure that
/// started it so recorded runs say why hosted was skipped.
fn backoff_reason() -> String {
    let cause = fail_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|s| {
            s.lines()
                .next()
                .and_then(|l| l.split_once(' '))
                .map(|(_, m)| m.chars().take(160).collect::<String>())
        })
        .filter(|m| !m.is_empty());
    match cause {
        Some(m) => format!("remote failed in the last 10 minutes ({m})"),
        None => "remote failed in the last 10 minutes".into(),
    }
}

fn explain() -> bool {
    matches!(
        std::env::var("JUSTRUST_REMOTE_EXPLAIN").ok().as_deref(),
        Some("1" | "true" | "yes")
    )
}

static LOCAL_REASON: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Why the router kept this process's build local, if it was consulted.
/// Recorded in the run (`meta.json`, `justrust show`) so slow local builds
/// can be traced to the rule that kept them off the remote machine.
pub fn local_reason() -> Option<String> {
    LOCAL_REASON.get().cloned()
}

/// The routed command (`check -p a`), for the local-build report.
static ROUTED_CMD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn say_local(why: &str) {
    if remote_required() && compiles() {
        if crate::nolocal::disabled() {
            eprintln!(
                "{}",
                crate::nolocal::refusal(&format!("local build ({why})"))
            );
        } else {
            eprintln!("justrust: remote required, refusing local build ({why})");
        }
        std::process::exit(1);
    }
    // A prebuild is a guess: never worth the battery.
    if crate::buildd::is_guess() && compiles() && crate::sys::battery_discharging() {
        // Silent: the daemon must not replay this as a build result.
        std::process::exit(crate::buildd::GUESS_DROPPED);
    }
    let _ = LOCAL_REASON.set(why.to_string());
    if explain() {
        eprintln!("justrust: local ({why})");
    }
    if reportable(why) {
        crate::remote_hosted::report_local_build(why, ROUTED_CMD.get().map(String::as_str));
    }
}

/// The routed subcommand compiles Rust (so refusing it locally matters).
/// `cargo metadata`, `fmt`, `tree` and friends never reach rustc.
fn compiles() -> bool {
    let sub = ROUTED_CMD
        .get()
        .and_then(|c| c.split_whitespace().next().map(str::to_string));
    match sub.as_deref() {
        None => true,
        Some(s) => is_compiling_sub(s),
    }
}

fn is_compiling_sub(s: &str) -> bool {
    matches!(
        s,
        "build"
            | "b"
            | "check"
            | "c"
            | "clippy"
            | "test"
            | "t"
            | "bench"
            | "run"
            | "r"
            | "rustc"
            | "rustdoc"
            | "doc"
            | "d"
            | "zigbuild"
            | "install"
            | "fix"
    )
}

/// Local by design (`build`, `run`): not worth telling the operator about.
fn reportable(why: &str) -> bool {
    !why.ends_with("always runs locally")
}

/// Set by the remote agent on the builds it runs: they never route again.
pub const ON_AGENT: &str = "JUSTRUST_ON_REMOTE_AGENT";

fn target_unavailable(mode: Mode, error: anyhow::Error) {
    if mode == Mode::Force {
        eprintln!("justrust: {error}");
        std::process::exit(1);
    }
    say_local(&error.to_string());
}

/// Route one agent-mode build. Returns when the build should run locally;
/// otherwise runs it remotely and exits with its code.
pub fn maybe_remote(full: &[OsString]) {
    let m = mode();
    // The remote agent runs this same binary: never route from there. Older
    // agents only set the run id override, and so does a benchmark that
    // pins run ids; that one routes only when it forces remote explicitly.
    if std::env::var_os(ON_AGENT).is_some() {
        return;
    }
    // A benchmark pins run ids and measures local builds on purpose. On
    // battery those runs drain the laptop (30 CPU-hours in two days), so
    // refuse them instead of compiling; JUSTRUST_BENCH_ON_BATTERY=1 allows.
    // The build daemon's prebuild also has its own run id, but it is a copy
    // of an agent request and must go where that request goes.
    if std::env::var_os("JUSTRUST_RUN_ID_OVERRIDE").is_some()
        && m != Mode::Force
        && !crate::buildd::is_guess()
    {
        if crate::sys::battery_discharging()
            && std::env::var_os("JUSTRUST_BENCH_ON_BATTERY").is_none()
        {
            eprintln!(
                "justrust: on battery, refusing a local benchmark build; plug in or set JUSTRUST_BENCH_ON_BATTERY=1"
            );
            std::process::exit(75);
        }
        return;
    }
    if let Some(a) = full
        .iter()
        .map(|a| a.to_str())
        .collect::<Option<Vec<&str>>>()
    {
        let _ = ROUTED_CMD.set(a.join(" "));
    }
    if m == Mode::Off {
        // Building here was asked for, but this build's dependencies may
        // still come from the machine's cache.
        let why = local_request_reason(
            std::env::var("JUSTRUST_LOCAL_REASON").ok().as_deref(),
            require_local_reason(),
        );
        let why = match why {
            Ok(w) => w,
            Err(msg) => {
                eprintln!("{msg}");
                std::process::exit(2);
            }
        };
        warm_if_up(full);
        return say_local(&why);
    }
    let Some(mut args) = full
        .iter()
        .map(|a| a.to_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()
    else {
        return say_local("non-UTF-8 arguments");
    };
    let backend = remote_backend::load();
    let inferred = match hosted_darwin_default(&mut args, backend.as_ref()) {
        Ok(target) => target,
        Err(e) => return target_unavailable(m, e),
    };
    let Some(sub) = args.first() else { return };
    let is_ssh_backend = matches!(backend, Some(Backend::Ssh { .. }));
    let darwin = darwin_route(&args, backend.as_ref(), darwin_worker);
    if backend == Some(Backend::Hosted)
        && (routable(sub) || matches!(sub.as_str(), "build" | "zigbuild"))
        && let Err(e) =
            validate_hosted_target(&args, std::env::var_os("CARGO_BUILD_TARGET"), darwin)
    {
        return target_unavailable(m, e);
    }
    let forced_cross = m == Mode::Force
        && backend == Some(Backend::Hosted)
        && sub == "build"
        && crate::remote_artifacts::build_target(&args).is_some_and(crate::msvc_tools::supported);
    // Native checks and tests must see the local OS unless explicitly forced.
    let compatible = cfg!(target_os = "linux")
        || is_ssh_backend
        || forced_cross
        || darwin == DarwinRoute::LinuxCross
        || (backend == Some(Backend::Hosted) && portable_wasm(&args));
    if !compatible && m != Mode::Force {
        return say_local("remote machines build for Linux, this host is not Linux");
    }
    let build = routable_build_on(&args, darwin);
    let compile_only = crate::remote_artifacts::test_no_run(&args);
    if (build || compile_only)
        && is_ssh_backend
        && m != Mode::Force
        && crate::remote_artifacts::build_target(&args).is_none()
        && ssh_remote_cross_host(backend.as_ref())
    {
        warm_if_up(full);
        return say_local(
            "ssh remote machine has a different OS/arch; un-targeted build stays local so the binary runs on this host",
        );
    }
    if (build || compile_only) && !compatible {
        warm_if_up(full);
        return say_local("remote artifact return requires a compatible target");
    }
    if !routable(sub) && !build {
        // `run` and debug `build` stay here, but their dependencies may
        // come from the machine's cache.
        warm_if_up(full);
        return say_local(&local_only(sub, &args));
    }
    let Some(backend) = backend else {
        if m == Mode::Force {
            eprintln!(
                "justrust: JUSTRUST_REMOTE=force but no remote machine is configured, building locally"
            );
        }
        return say_local("no remote machine configured");
    };
    let now = crate::paths::now();
    // Optimized builds always go through the router: whether bringing
    // the binary back pays off depends on the project.
    let remote_default = m == Mode::Default
        && ((backend == Backend::Hosted && crate::remote_hosted::signed_in())
            || matches!(backend, Backend::Ssh { .. }))
        && !build;
    let reason = if m == Mode::Force {
        "JUSTRUST_REMOTE=force".to_string()
    } else if on_battery_hosted(m, &backend) {
        ON_BATTERY.to_string()
    } else if hosted_first(m, &backend) {
        if let Some(pred) = conservative_local_fast_path(sub, &args, now) {
            warm_if_up(full);
            return say_local(&pred.reason);
        }
        HOSTED_FIRST.to_string()
    } else if remote_default {
        if recently_failed(now) {
            return say_local(&backoff_reason());
        }
        if let Ok(cwd_path) = std::env::current_dir() {
            let cwd = cwd_path.to_string_lossy().into_owned();
            if !cold_target(&cwd_path)
                && let Some(why) =
                    hosted_stays_local(local_median(&args, &cwd, &load_entries(&cwd), now), false)
            {
                return say_local(&why);
            }
        }
        format!(
            "default for {} builds; --local or JUSTRUST_REMOTE=auto to change",
            backend.kind()
        )
    } else {
        if recently_failed(now) {
            return say_local(&backoff_reason());
        }
        let Ok(cwd_path) = std::env::current_dir() else {
            return;
        };
        let cwd = cwd_path.to_string_lossy().into_owned();
        let up = backend.probably_up();
        if !(up || backend == Backend::Hosted && crate::remote_hosted::signed_in()) {
            return say_local("remote machine not running");
        }
        let entries = load_entries(&cwd);
        if backend == Backend::Aws {
            let last_remote = entries
                .iter()
                .filter(|e| e.remote.is_some())
                .map(|e| e.start + e.wall)
                .reduce(f64::max);
            if !aws_recently_alive(now, last_remote) {
                return say_local("remote machine probably stopped itself (idle)");
            }
        }
        let cold = cold_target(&cwd_path);
        if !up {
            let Some(why) = hosted_start_worth_it(local_median(&args, &cwd, &entries, now), cold)
            else {
                return say_local("remote machine not running");
            };
            why
        } else {
            match cold_rule(
                decide(&args, build, &cwd, &entries, &remote_client_wall, now),
                cold,
            ) {
                Choice::Local(why) => {
                    // Staying local: if this build will compile dependencies,
                    // bring the link up so they can come from the machine's
                    // cache instead (peer cache).
                    if backend != Backend::Hosted
                        && (cold
                            || local_median(&args, &cwd, &entries, now)
                                .is_none_or(|l| l > EXPLORE_LOCAL_SECS))
                    {
                        warm();
                    }
                    return say_local(&why);
                }
                Choice::Remote(why) => why,
            }
        }
    };
    report_darwin_default(inferred);
    eprintln!("justrust: remote ({reason})");
    let start = m == Mode::Force || matches!(backend, Backend::Hosted | Backend::Ssh { .. });
    match remote_build::run_remote(sub, &args[1..], start) {
        Ok(Ok(o)) => {
            // The remote works again: end any backoff now, so concurrent
            // agents stop falling back to local for the rest of the window.
            if !o.cancelled
                && let Some(f) = fail_file()
            {
                let _ = std::fs::remove_file(f);
            }
            std::process::exit(o.code)
        }
        Ok(Err(Infra(msg))) => {
            // No build ran. Even in strict mode a declined prediction is
            // not a verdict: let the foreground request try for itself.
            if crate::buildd::is_guess() {
                std::process::exit(crate::buildd::GUESS_DROPPED);
            }
            let strict = remote_required();
            if strict
                || reason == ON_BATTERY
                || refuses_fallback(
                    crate::nolocal::policy(),
                    strict,
                    backend == Backend::Hosted && crate::remote_hosted::signed_in(),
                )
            {
                let infra = Infra(msg.clone());
                // No local build follows, so the message must not say one does.
                let msg = crate::nolocal::without_local_promise(&msg);
                let fault = if infra.is_billing() {
                    crate::nolocal::Fault::Billing
                } else if infra.is_client_side() {
                    crate::nolocal::Fault::ClientSide
                } else {
                    crate::nolocal::Fault::Service
                };
                if fault == crate::nolocal::Fault::Billing {
                    eprintln!("{msg}");
                } else if strict {
                    eprintln!("justrust: remote required, refusing local fallback: {msg}");
                } else {
                    eprintln!("justrust: hosted build did not run: {msg}");
                }
                eprintln!(
                    "{}",
                    crate::nolocal::triage(fault, crate::nolocal::disabled())
                );
                std::process::exit(1);
            }
            if let Some(f) = fail_file().filter(|_| !Infra(msg.clone()).is_client_side()) {
                let _ = std::fs::write(f, format!("{now} {msg}\n"));
            }
            let billing = Infra(msg.clone()).is_billing();
            if billing {
                eprintln!("{msg}");
            } else {
                eprintln!("justrust: remote unavailable ({msg}), building locally");
            }
            let kind = if billing {
                "billing"
            } else {
                "remote unavailable"
            };
            let _ = LOCAL_REASON.set(format!("{kind}: {msg}"));
            crate::remote_hosted::report_local_build(
                &format!("{kind}: {msg}"),
                ROUTED_CMD.get().map(String::as_str),
            );
        }
        Err(e) => {
            // Output may already have been shown: a local rerun would
            // duplicate it.
            eprintln!("justrust: remote build failed: {e:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux_darwin_route(args: &[String]) -> DarwinRoute {
        darwin_route(args, Some(&Backend::Hosted), || Some("linux"))
    }

    fn routable_build(args: &[String]) -> bool {
        routable_build_on(args, linux_darwin_route(args))
    }

    fn unsupported_hosted_target(args: &[OsString], env_target: Option<OsString>) -> bool {
        let strings: Vec<_> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        validate_hosted_target(&strings, env_target, linux_darwin_route(&strings)).is_err()
    }

    #[test]
    fn custom_target_directory_has_an_actionable_local_reason() {
        for flag in [
            vec!["--target-dir", "/scratch/output"],
            vec!["--target-dir=/scratch/output"],
        ] {
            let args: Vec<String> = [vec!["build", "--profile", "selfdev"], flag]
                .concat()
                .into_iter()
                .map(String::from)
                .collect();
            assert!(!routable_build(&args));
            let expected = local_only("build", &args);
            assert!(expected.contains("--target-dir"));
            assert!(expected.contains("--remote"));
            assert_eq!(
                decide(
                    &args,
                    routable_build(&args),
                    "/scratch/project",
                    &[],
                    &|e| e.wall,
                    0.0
                ),
                Choice::Local(expected)
            );
        }
    }

    #[test]
    fn target_dir_in_binary_names_or_after_separator_is_not_an_override() {
        for args in [
            vec!["build", "--release", "--bin", "target-dir-demo"],
            vec!["build", "--release", "--", "--target-dir=not-a-cargo-flag"],
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            assert!(!custom_target_dir(&args));
            assert!(routable_build(&args));
        }
    }

    #[test]
    fn hosted_first_is_the_default_for_hosted_accounts_only() {
        use crate::nolocal::Policy;
        // Default mode, signed in to hosted: skip the router.
        assert!(hosted_first_applies(
            Policy::HostedFirst,
            Mode::Default,
            true
        ));
        // No hosted account: local stays the free default.
        assert!(!hosted_first_applies(
            Policy::HostedFirst,
            Mode::Default,
            false
        ));
        // Explicit choices are honoured: --auto keeps the router.
        assert!(!hosted_first_applies(Policy::HostedFirst, Mode::Auto, true));
        assert!(!hosted_first_applies(Policy::On, Mode::Default, true));

        // No silent fallback unless local compiles were turned on.
        assert!(refuses_fallback(Policy::HostedFirst, false, true));
        assert!(refuses_fallback(Policy::Off, false, true));
        assert!(!refuses_fallback(Policy::On, false, true));
        assert!(!refuses_fallback(Policy::HostedFirst, false, false));
        assert!(refuses_fallback(Policy::On, true, false));

        // Debug binaries come back when compiling here is not the default.
        assert!(debug_build_comes_back(Policy::Off, false));
        assert!(debug_build_comes_back(Policy::HostedFirst, true));
        assert!(!debug_build_comes_back(Policy::HostedFirst, false));
        assert!(!debug_build_comes_back(Policy::On, true));
    }

    #[test]
    fn local_reason_required_when_configured() {
        assert_eq!(
            local_request_reason(None, false).unwrap(),
            "JUSTRUST_REMOTE=off"
        );
        assert!(local_request_reason(Some("  "), true).is_err());
        assert_eq!(
            local_request_reason(Some("gpu test"), true).unwrap(),
            "JUSTRUST_REMOTE=off: gpu test"
        );
    }

    #[test]
    fn wasm_requires_a_single_explicit_portable_target() {
        let target = "--target=wasm32-unknown-unknown";
        for args in [
            vec!["test"],
            vec!["test", target],
            vec!["test", "--no-run", target],
            vec!["build", "--", target],
            vec!["build", target, target],
            vec!["build", target, "--target-dir=out"],
        ] {
            assert!(
                !portable_wasm(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>()),
                "{args:?}"
            );
        }
        let args = [
            "build".into(),
            "--target".into(),
            crate::remote_artifacts::WASM.into(),
        ];
        assert!(portable_wasm(&args));
        assert!(routable_build(&args));
    }

    #[test]
    fn macos_hosted_defaults_send_compile_only_work_to_linux() {
        for (arch, target) in [
            ("aarch64", "aarch64-apple-darwin"),
            ("x86_64", "x86_64-apple-darwin"),
        ] {
            for cmd in [
                vec!["build", "--locked", "--bin", "jcode"],
                vec!["build", "--release"],
                vec!["check"],
                vec!["clippy", "--", "-Dwarnings", "--target=ignored"],
                vec!["test", "--locked", "--bin", "jcode", "--no-run"],
                vec!["test", "--no-run", "--", "--config", "x", "--target", "y"],
            ] {
                let mut args = a(&cmd);
                let inferred =
                    infer_darwin_target(&mut args, Some(&Backend::Hosted), arch, None, || true)
                        .unwrap();
                assert_eq!(inferred, Some(target), "{cmd:?}");
                assert_eq!(crate::remote_artifacts::build_target(&args), inferred);
                let darwin = linux_darwin_route(&args);
                assert_eq!(darwin, DarwinRoute::LinuxCross);
                validate_hosted_target(&args, None, darwin).unwrap();
                assert_eq!(routable_build_on(&args, darwin), cmd[0] == "build");
                let os: Vec<_> = args.iter().map(OsString::from).collect();
                let profile = if cmd.contains(&"--release") {
                    "release"
                } else {
                    "debug"
                };
                assert_eq!(
                    crate::slots::profile_dir(&os),
                    Path::new(target).join(profile)
                );
                assert_eq!(args.remove(1), format!("--target={target}"));
                assert_eq!(args, cmd);
            }
        }
    }

    #[test]
    fn macos_defaults_never_replace_explicit_targets_or_request_native_tests() {
        let hosted = Some(&Backend::Hosted);
        let ssh = Backend::Ssh {
            host: "unused".into(),
            opts: vec![],
        };
        let unchanged = |cmd: &[&str], backend: Option<&Backend>, env: Option<OsString>| {
            let mut args = a(cmd);
            let inferred = infer_darwin_target(&mut args, backend, "aarch64", env, || {
                panic!("unnecessary config lookup")
            })
            .unwrap();
            assert_eq!(inferred, None);
            assert_eq!(args, cmd);
        };
        for cmd in [
            vec!["test"],
            vec!["test", "--", "--no-run"],
            vec!["run"],
            vec!["zigbuild", "--release"],
            vec!["build", "--target", "x86_64-unknown-linux-gnu"],
            vec!["check", "--target=x86_64-apple-darwin"],
            vec!["build", "--target=wasm32-unknown-unknown"],
            vec!["test", "--no-run", "--target"],
            vec!["build", "--target="],
            vec!["check", "--target=a", "--target=b"],
        ] {
            unchanged(&cmd, hosted, None);
        }
        for backend in [None, Some(&Backend::Aws), Some(&ssh)] {
            unchanged(&["build"], backend, None);
        }
        unchanged(&["build"], hosted, Some("x86_64-unknown-linux-gnu".into()));
        unchanged(
            &["check", "--target=aarch64-apple-darwin"],
            hosted,
            Some("wasm32-unknown-unknown".into()),
        );
    }

    #[test]
    fn macos_defaults_reject_uncertain_architecture_or_cargo_configuration() {
        for (cmd, arch, clear) in [
            (vec!["build"], "unknown", true),
            (vec!["build"], "aarch64", false),
            (
                vec!["check", "--config=build.target='foo'"],
                "aarch64",
                true,
            ),
            (
                vec!["test", "--no-run", "--config", "cfg.toml"],
                "x86_64",
                true,
            ),
            (vec!["clippy", "-C", "other"], "x86_64", true),
        ] {
            let mut args = a(&cmd);
            let error =
                infer_darwin_target(&mut args, Some(&Backend::Hosted), arch, None, || clear)
                    .unwrap_err();
            assert!(error.to_string().contains("explicit --target"));
            assert_eq!(args, cmd);
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join(".cargo");
        let home = root.path().join("cargo-home");
        let cwd = root.path().join("member/subdir");
        for dir in [&project, &home, &cwd] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let config = project.join("config.toml");
        for text in [
            "[build]\ntarget = 'x86_64-unknown-linux-gnu'",
            "build.target = ['aarch64-apple-darwin']",
            "env.CARGO_BUILD_TARGET = 'custom'",
            "include = ['other.toml']",
            "not valid TOML",
        ] {
            std::fs::write(&config, text).unwrap();
            assert!(!cargo_target_unset(&cwd, Some(&home)), "{text}");
        }
        std::fs::write(&config, "[target.some-triple]\nlinker = 'cc'").unwrap();
        assert!(cargo_target_unset(&cwd, Some(&home)));
        std::fs::write(home.join("config"), "build.target = 'custom'").unwrap();
        assert!(!cargo_target_unset(&cwd, Some(&home)));
    }

    #[test]
    fn linux_hosted_darwin_is_portable_for_compile_only_commands() {
        for target in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
            let flag = format!("--target={target}");
            for args in [
                vec!["check", "--target", target],
                vec!["clippy", &flag, "--", "-Dwarnings"],
                vec!["build", &flag],
                vec!["build", "--release", "--target", target],
                vec!["test", "--no-run", &flag],
                vec!["test", &flag, "--no-run", "--", "--config=ignored"],
            ] {
                let strings = a(&args);
                let os: Vec<_> = args.iter().map(OsString::from).collect();
                assert_eq!(
                    linux_darwin_route(&strings),
                    DarwinRoute::LinuxCross,
                    "{args:?}"
                );
                assert!(!unsupported_hosted_target(&os, None), "{args:?}");
                assert_eq!(routable_build(&strings), args[0] == "build", "{args:?}");
                assert!(
                    is_remote(&run(&args, &[e(&args, 20.0, false, 10.0)])),
                    "{args:?}"
                );
            }
        }
    }

    #[test]
    fn darwin_requires_one_explicit_target_and_no_redirection_or_execution() {
        let arm = "--target=aarch64-apple-darwin";
        for args in [
            vec!["check", arm, arm],
            vec!["build", arm, "--target", "x86_64-apple-darwin"],
            vec!["clippy", arm, "--target=x86_64-unknown-linux-gnu"],
            vec!["build", arm, "--target"],
            vec!["build", "--release", arm, "--config", "custom.toml"],
            vec!["check", arm, "--config=build.target='custom.json'"],
            vec!["test", "--no-run", arm, "--target-dir", "out"],
            vec!["build", arm, "--target-dir=out"],
            vec!["test", arm],
            vec!["test", arm, "--", "--no-run"],
            vec!["run", arm],
            vec!["check", "--target=i686-apple-darwin"],
        ] {
            let os: Vec<_> = args.iter().map(OsString::from).collect();
            assert_eq!(
                linux_darwin_route(&a(&args)),
                DarwinRoute::Other,
                "{args:?}"
            );
            assert!(unsupported_hosted_target(&os, None), "{args:?}");
            assert!(!routable_build(&a(&args)), "{args:?}");
        }
        for sub in ["check", "clippy", "build", "test"] {
            assert!(unsupported_hosted_target(
                &[sub.into()],
                Some("aarch64-apple-darwin".into())
            ));
        }
        assert_eq!(
            linux_darwin_route(&a(&["check", "--", arm])),
            DarwinRoute::Other
        );
    }

    #[test]
    fn darwin_cross_builds_only_use_the_linux_hosted_worker() {
        let args = a(&["build", "--release", "--target=x86_64-apple-darwin"]);
        let ssh = Backend::Ssh {
            host: "host".into(),
            opts: vec![],
        };
        for backend in [None, Some(&Backend::Aws), Some(&ssh)] {
            let route = darwin_route(&args, backend, || Some("linux"));
            assert_eq!(route, DarwinRoute::Other);
            assert!(!routable_build_on(&args, route));
        }
        for worker in [None, Some("windows"), Some("macos")] {
            let route = darwin_route(&args, Some(&Backend::Hosted), || worker);
            assert_eq!(route, DarwinRoute::Other);
            assert!(!routable_build_on(&args, route));
        }
        let zig = a(&["zigbuild", "--release", "--target=x86_64-apple-darwin"]);
        assert_eq!(linux_darwin_route(&zig), DarwinRoute::Other);
        assert!(routable_build(&zig));
    }

    #[test]
    fn hosted_cross_targets_are_preflighted_before_submission() {
        let native = "x86_64-unknown-linux-gnu";
        assert!(!unsupported_hosted_target(&["check".into()], None));
        assert!(!unsupported_hosted_target(
            &["check".into(), "--target".into(), native.into()],
            None
        ));
        for sub in ["check", "clippy", "test", "build"] {
            assert_eq!(
                sub == "test",
                unsupported_hosted_target(
                    &[sub.into(), "--target=wasm32-unknown-unknown".into()],
                    None
                )
            );
        }
        assert!(unsupported_hosted_target(
            &["check".into()],
            Some("wasm32-unknown-unknown".into())
        ));
        assert!(!unsupported_hosted_target(
            &[
                "test".into(),
                "--".into(),
                "--target=wasm32-unknown-unknown".into()
            ],
            None
        ));
    }

    #[test]
    fn hosted_routes_reject_environment_only_or_multiple_targets() {
        for target in [
            "x86_64-pc-windows-msvc",
            "aarch64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "aarch64-apple-darwin",
            "wasm32-unknown-unknown",
            "x86_64-unknown-linux-gnu",
        ] {
            for sub in ["check", "test", "build", "zigbuild"] {
                let args = [sub.into(), "--release".into()];
                assert!(
                    unsupported_hosted_target(&args, Some(target.into())),
                    "{sub} {target}"
                );
                let flag = format!("--target={target}");
                assert!(unsupported_hosted_target(
                    &[sub.into(), flag.clone().into(), flag.into()],
                    None
                ));
            }
        }
        assert!(unsupported_hosted_target(
            &["test".into(), "--target".into(), "--".into()],
            None
        ));
        assert!(!unsupported_hosted_target(
            &["check".into(), "--target=aarch64-apple-darwin".into()],
            Some("x86_64-pc-windows-msvc".into())
        ));
    }

    #[test]
    fn windows_gnu_is_explicit_build_or_compile_only_never_runtime() {
        let target = "--target=x86_64-pc-windows-gnu";
        for args in [
            vec!["build", target],
            vec!["build", "--release", target],
            vec!["test", "--no-run", target],
        ] {
            let os = args.iter().map(OsString::from).collect::<Vec<_>>();
            assert!(!unsupported_hosted_target(&os, None), "{args:?}");
        }
        assert!(routable_build(&["build".into(), target.into()]));
        for args in [
            vec!["test", target],
            vec!["test", target, "--", "--no-run"],
            vec!["check", target],
            vec!["clippy", target],
            vec!["build", "--target=x86_64-pc-windows-msvc"],
        ] {
            let os = args.iter().map(OsString::from).collect::<Vec<_>>();
            assert!(unsupported_hosted_target(&os, None), "{args:?}");
        }
        assert!(unsupported_hosted_target(
            &["build".into()],
            Some(crate::cross_tools::WINDOWS_GNU.into())
        ));
        assert!(!routable_build(&[
            "build".into(),
            target.into(),
            target.into()
        ]));
    }

    #[test]
    fn required_remote_forces_routing_but_preserves_explicit_local_conflict() {
        for mode in [Mode::Default, Mode::Auto, Mode::Force] {
            assert_eq!(required_mode(mode, true), Mode::Force);
            assert_eq!(required_mode(mode, false), mode);
        }
        assert_eq!(required_mode(Mode::Off, true), Mode::Off);
    }

    #[test]
    fn release_build_accepts_native_and_managed_targets() {
        let native = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
        let args = |target: &str| {
            vec![
                "build".into(),
                "--release".into(),
                format!("--target={target}"),
            ]
        };
        assert!(routable_build(&args(&native)));
        assert!(!routable_build(&[
            "build".into(),
            format!("--target={native}")
        ]));
        assert!(routable_build(&args("x86_64-unknown-linux-musl")));
        assert!(routable_build(&args("wasm32-unknown-unknown")));
        assert!(!routable_build(&args("../custom.json")));
        let mut multiple = args(&native);
        multiple.push(format!("--target={native}"));
        assert!(!routable_build(&multiple));
        assert!(!routable_build(&[
            "build".into(),
            "--release".into(),
            "--target".into()
        ]));
    }

    #[test]
    fn zigbuild_routes_only_explicit_optimized_release_targets() {
        for target in [
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            crate::remote_artifacts::GLIBC_217_TARGET,
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
        ] {
            let args = vec![
                "zigbuild".into(),
                "--release".into(),
                format!("--target={target}"),
            ];
            assert!(routable_build(&args));
            let os: Vec<_> = args.iter().map(OsString::from).collect();
            assert!(!unsupported_hosted_target(&os, None));
            let mut multiple = args.clone();
            multiple.push(format!("--target={target}"));
            assert!(!routable_build(&multiple));
            let mut redirected = args;
            redirected.push("--target-dir=/tmp/other".into());
            assert!(!routable_build(&redirected));
            assert!(!routable_build(&[
                "zigbuild".into(),
                format!("--target={target}")
            ]));
        }
        for target in [
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu.2.18",
            "x86_64-unknown-linux-gnu.2.17.0",
            "x86_64-unknown-linux-gnu.2.17/../../escape",
            "aarch64-unknown-linux-gnu.2.17",
            "aarch64-apple-ios",
            "aarch64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
            "custom.json",
            "",
        ] {
            assert!(!routable_build(&[
                "zigbuild".into(),
                "--release".into(),
                format!("--target={target}")
            ]));
        }
        assert!(!routable_build(&["zigbuild".into(), "--release".into()]));
        assert!(!routable_build(&[
            "zigbuild".into(),
            "--release".into(),
            "--".into(),
            "--target=x86_64-unknown-linux-musl".into()
        ]));
    }

    #[test]
    fn managed_cross_release_is_build_only() {
        for target in [
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
            "aarch64-unknown-linux-gnu",
        ] {
            // On an aarch64 host this target is native, not a cross build.
            if target == format!("{}-unknown-linux-gnu", std::env::consts::ARCH) {
                continue;
            }
            let build = vec![
                "build".into(),
                "--release".into(),
                format!("--target={target}"),
            ];
            assert!(routable_build(&build));
            assert!(!routable_build(&[
                "build".into(),
                format!("--target={target}"),
            ]));
            assert!(!unsupported_hosted_target(
                &build.iter().map(OsString::from).collect::<Vec<_>>(),
                None
            ));
            for sub in ["test", "check", "run"] {
                let args = [
                    OsString::from(sub),
                    OsString::from(format!("--target={target}")),
                ];
                assert!(unsupported_hosted_target(&args, None));
            }
        }
    }

    const NOW: f64 = 1_000_000.0;
    const CWD: &str = "/w";

    fn e(args: &[&str], wall: f64, remote: bool, age: f64) -> IndexEntry {
        IndexEntry {
            id: format!("{wall}-{age}"),
            start: NOW - age,
            cwd: CWD.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            exit: 0,
            wall,
            cpu_secs: 0.0,
            compile: 0.0,
            test_run: 0.0,
            units_compiled: 0,
            top_unit: None,
            compile_failed: false,
            agent_session: None,
            failure: None,
            remote: remote.then(|| "m".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn cwd_scan_preserves_policy_inputs_in_file_order() {
        let mut other = e(&["test"], 1.0, true, 0.0);
        other.cwd = "/other".into();
        let rows = [
            e(&["test"], 22.0, false, 50.0),
            other,
            e(&["check"], 3.0, true, 0.0),
            e(&["test"], 1.0, true, 100.0),
        ];
        let lines = rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>();
        let text = format!(
            "{}\r\n{{\"cwd\":\"/w\",broken\n{}\n{}\n{}",
            lines[0], lines[1], lines[2], lines[3]
        );
        let entries = entries_for_cwd(&text, CWD);
        let expected = [&rows[0], &rows[2], &rows[3]].map(Clone::clone);
        assert_eq!(
            serde_json::to_value(&entries).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(run(&["test"], &entries), run(&["test"], &expected));
        assert_eq!(local_median(&a(&["test"]), CWD, &entries, NOW), Some(22.0));
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.remote.is_some())
                .map(|e| e.start + e.wall)
                .reduce(f64::max),
            Some(NOW + 3.0)
        );
        assert!(entries_for_cwd(&text, "/missing").is_empty());
    }

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn run(args: &[&str], entries: &[IndexEntry]) -> Choice {
        // Remote client wall = index wall + fixed overhead.
        let args = a(args);
        decide(
            &args,
            routable_build(&args),
            CWD,
            entries,
            &|e| e.wall + REMOTE_OVERHEAD_SECS,
            NOW,
        )
    }

    fn is_remote(c: &Choice) -> bool {
        matches!(c, Choice::Remote(_))
    }

    #[test]
    fn cold_workspace_goes_remote_only_without_history() {
        let c = cold_rule(run(&["check"], &[]), true);
        assert!(is_remote(&c), "{c:?}");
        assert!(!is_remote(&cold_rule(run(&["check"], &[]), false)));
        // History wins over the cold heuristic.
        let h = vec![e(&["check"], 0.4, false, 50.0)];
        assert!(!is_remote(&cold_rule(run(&["check"], &h), true)));
        // `build` stays local even when cold.
        assert!(!is_remote(&cold_rule(run(&["build"], &[]), true)));
    }

    #[test]
    fn hosted_threshold_rule() {
        assert!(hosted_stays_local(Some(1.2), false).is_some());
        assert!(hosted_stays_local(Some(4.9), false).is_some());
        assert!(hosted_stays_local(Some(5.0), false).is_none());
        assert!(hosted_stays_local(Some(1.2), true).is_none());
        assert!(hosted_stays_local(None, false).is_none());
    }

    #[test]
    fn hosted_start_rule() {
        assert!(hosted_start_worth_it(Some(25.0), false).is_some());
        assert!(hosted_start_worth_it(Some(10.0), true).is_none());
        assert!(hosted_start_worth_it(None, true).is_some());
        assert!(hosted_start_worth_it(None, false).is_none());
    }

    #[test]
    fn modes() {
        assert_eq!(mode_from(None), Mode::Default);
        assert_eq!(mode_from(Some("")), Mode::Default);
        assert_eq!(mode_from(Some("auto")), Mode::Auto);
        assert_eq!(mode_from(Some("router")), Mode::Auto);
        assert_eq!(mode_from(Some("0")), Mode::Off);
        assert_eq!(mode_from(Some("OFF")), Mode::Off);
        assert_eq!(mode_from(Some("1")), Mode::Force);
        assert_eq!(mode_from(Some("force")), Mode::Force);
    }

    #[test]
    fn build_and_run_stay_local() {
        let h = vec![
            e(&["build"], 60.0, false, 10.0),
            e(&["run"], 60.0, false, 10.0),
        ];
        assert!(!is_remote(&run(&["build"], &h)));
        assert!(!is_remote(&run(&["run"], &h)));
    }

    #[test]
    fn optimized_builds_route_on_history() {
        let rel = |w: f64, remote: bool| e(&["build", "--release"], w, remote, 10.0);
        // Slow local release build, no remote sample: explore.
        assert!(is_remote(&run(
            &["build", "--release"],
            &[rel(20.0, false)]
        )));
        // Between the check and build thresholds: stay local.
        assert!(!is_remote(&run(
            &["build", "--release"],
            &[rel(4.0, false)]
        )));
        // Remote measured slower: local.
        let h = vec![rel(20.0, false), rel(25.0, true)];
        assert!(!is_remote(&run(&["build", "--release"], &h)));
        // Remote clearly faster: remote.
        let h = vec![rel(25.0, false), rel(12.0, true)];
        assert!(is_remote(&run(&["build", "--release"], &h)));
        // Custom optimized profiles and explicit wasm builds count, native debug builds do not.
        let p = vec![e(&["build", "--profile", "dist"], 30.0, false, 10.0)];
        assert!(is_remote(&run(&["build", "--profile", "dist"], &p)));
        let x = vec![e(
            &["build", "--release", "--target", "wasm32-unknown-unknown"],
            30.0,
            false,
            10.0,
        )];
        assert!(is_remote(&run(
            &["build", "--release", "--target", "wasm32-unknown-unknown"],
            &x
        )));
        let d = vec![e(&["build", "--profile", "dev"], 30.0, false, 10.0)];
        assert!(!is_remote(&run(&["build", "--profile", "dev"], &d)));
        // `run --release` stays local (the binary must run here after a
        // local cargo freshness check that would rebuild it).
        let r = vec![e(&["run", "--release"], 30.0, false, 10.0)];
        assert!(!is_remote(&run(&["run", "--release"], &r)));
    }

    #[test]
    fn no_history_is_local() {
        assert!(!is_remote(&run(&["check"], &[])));
    }

    #[test]
    fn explores_slow_command_without_remote_sample() {
        let h = vec![
            e(&["test"], 9.0, false, 100.0),
            e(&["test"], 10.0, false, 50.0),
        ];
        assert!(is_remote(&run(&["test"], &h)));
        // Fast command: not worth exploring.
        let h = vec![e(&["check"], 0.4, false, 50.0)];
        assert!(!is_remote(&run(&["check"], &h)));
    }

    #[test]
    fn remote_wins_when_clearly_faster() {
        let h = vec![
            e(&["test", "-p", "x"], 9.0, false, 300.0),
            e(&["test", "-p", "x"], 9.4, false, 200.0),
            e(&["test", "-p", "x"], 1.7, true, 100.0),
        ];
        match run(&["test", "-p", "x"], &h) {
            Choice::Remote(why) => assert!(why.contains("local ~9.2s vs remote ~2.3s"), "{why}"),
            c => panic!("{c:?}"),
        }
    }

    #[test]
    fn local_wins_on_one_line_edits() {
        // About equal: the remote fixed cost tips it to local.
        let h = vec![
            e(&["check"], 1.0, false, 300.0),
            e(&["check"], 1.1, false, 200.0),
            e(&["check"], 0.6, true, 100.0),
        ];
        assert!(!is_remote(&run(&["check"], &h)));
    }

    #[test]
    fn other_args_and_dirs_do_not_count() {
        let mut other_dir = e(&["test"], 1.0, true, 10.0);
        other_dir.cwd = "/elsewhere".into();
        let h = vec![
            e(&["test"], 9.0, false, 100.0),
            e(&["test", "-p", "y"], 1.0, true, 10.0),
            other_dir,
        ];
        // Still exploring: no remote sample for exactly this command here.
        match run(&["test"], &h) {
            Choice::Remote(why) => assert!(why.contains("trying remote"), "{why}"),
            c => panic!("{c:?}"),
        }
    }

    #[test]
    fn stale_remote_samples_are_re_explored() {
        let h = vec![
            e(&["test"], 9.0, false, 100.0),
            // Lost long ago: expired, so remote gets another try.
            e(&["test"], 20.0, true, REMOTE_MAX_AGE + 10.0),
        ];
        assert!(is_remote(&run(&["test"], &h)));
        // Lost recently: stay local.
        let h = vec![
            e(&["test"], 9.0, false, 100.0),
            e(&["test"], 20.0, true, 50.0),
        ];
        assert!(!is_remote(&run(&["test"], &h)));
    }

    #[test]
    fn median_resists_outliers_and_uses_recent_samples() {
        let mut h: Vec<IndexEntry> = (0..5)
            .map(|i| e(&["check"], 8.0, false, 100.0 + i as f64))
            .collect();
        h.push(e(&["check"], 120.0, false, 50.0)); // contended outlier
        // Old samples beyond the last RECENT are ignored.
        h.extend((0..10).map(|i| e(&["check"], 0.3, false, 10_000.0 + i as f64)));
        h.push(e(&["check"], 1.0, true, 20.0));
        match run(&["check"], &h) {
            Choice::Remote(why) => assert!(why.contains("local ~8.0s"), "{why}"),
            c => panic!("{c:?}"),
        }
    }

    #[test]
    fn interrupted_runs_are_ignored() {
        let mut x = e(&["test"], 50.0, false, 10.0);
        x.exit = 130;
        assert!(!is_remote(&run(&["test"], &[x])));
    }

    #[test]
    fn remote_only_history() {
        let h = vec![e(&["test"], 1.0, true, 10.0)];
        assert!(is_remote(&run(&["test"], &h)));
        let h = vec![e(&["test"], 30.0, true, 10.0)];
        assert!(!is_remote(&run(&["test"], &h)));
    }

    #[test]
    fn macos_builds_never_use_the_native_test_worker() {
        let target = crate::remote_windows::MACOS_TARGET;
        for args in [
            a(&["build", "--release", "--target", target]),
            a(&["build", "--target", target]),
        ] {
            let route = darwin_route(&args, Some(&Backend::Hosted), || Some("macos"));
            assert_eq!(route, DarwinRoute::Other);
            assert!(!routable_build_on(&args, route));
            assert!(routable_build(&args));
        }
    }
}
