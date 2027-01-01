//! justrust: Rust compile as a service for coding agents.
//!
//! One binary, three entry points chosen by the name it is run as:
//! - `cargo` (via `justrust install`): records the build, then behaves like cargo.
//! - `rustc` (the shim cargo uses during a recorded run): times each unit.
//! - `justrust`: the CLI below. `justrust check|test|build|clippy|run` is the
//!   interface agents should use. It takes the same arguments as cargo.
//!
//! Linux, macOS, and Windows. Elsewhere `src/main.rs` runs cargo unchanged.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

mod account;
mod agent_output;
mod agents;
mod arm64_tools;
mod buildd;
mod buildscript;
mod cross_tools;
#[cfg(target_os = "linux")]
mod darwin_cc;
#[cfg(target_os = "linux")]
mod darwin_cross;
mod darwin_native;
mod darwin_tools;
mod dashboard;
mod depcache;
mod depcache_gc;
mod depcache_prebuilt;
mod depcache_remote;
mod depcache_why;
mod e2e;
mod early;
mod estimate;
mod export;
mod failure;
mod findings;
mod gaps;
mod hints;
mod history;
mod hosted_worker;
mod incr_gc;
mod install;
mod ios_tools;
mod linker;
mod live;
mod localcache;
mod log_journal;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod mac_warm;
mod macos_link;
mod managed_macos;
mod mcp;
// The governor exists on build hosts, which are Linux. Elsewhere the shim
// gets a stub that never waits, so none of it is dead code there.
#[cfg(target_os = "linux")]
mod memgov;
#[cfg(not(target_os = "linux"))]
#[path = "memgov_stub.rs"]
mod memgov;
mod msvc_tools;
mod nolocal;
mod paths;
mod peercache;
mod platform_config;
// Runs inside the remote agent, which is Unix only.
mod miri;
#[cfg_attr(not(unix), allow(dead_code))]
mod prebuilt_proxy;
mod procfs;
mod profile;
mod record;
mod records_queue;
mod release_tools;
mod remote;
#[cfg(unix)]
mod remote_agent;
mod remote_windows;
mod resident_trace;
mod reuse;
mod stock_verify;
mod test_reuse;
mod theoretical;
mod tla;
mod verify;
mod verus;
// Build-host eviction runs on Unix hosts only.
#[cfg_attr(not(unix), allow(dead_code))]
mod remote_evict;
/// The remote agent runs on the (Linux) build machines only.
#[cfg(windows)]
mod remote_agent {
    pub const CLIENT_CARGO_HOME: &str = "JUSTRUST_CLIENT_CARGO_HOME";
    pub fn main(_prefix: Option<String>) -> ! {
        eprintln!("justrust: the remote build agent runs on Linux machines only");
        std::process::exit(2);
    }
}
mod remote_artifacts;
mod remote_backend;
mod remote_build;
mod remote_daemon;
mod remote_hosted;
mod remote_macos;
mod remote_status_watch;
// Parts are used only by the remote agent, which is not built on Windows.
mod feedback;
#[cfg_attr(windows, allow(dead_code))]
mod remote_checkpoint;
mod remote_native;
#[cfg_attr(windows, allow(dead_code))]
mod remote_proto;
mod remote_resume;
#[cfg(unix)]
mod remote_session;
#[cfg(windows)]
mod remote_session {
    pub const SOURCE_ID: &str = "JUSTRUST_SESSION_SOURCE_ID";
    pub fn enabled() -> bool {
        false
    }
    pub fn command(
        _: &crate::remote_backend::Target,
        _: &str,
    ) -> anyhow::Result<std::process::Command> {
        anyhow::bail!("durable hosted sessions currently require Unix")
    }
}
mod remote_sync;
mod remote_tunnel;
mod replay;
// Windows has no watcher backend yet (see the module docs).
#[cfg_attr(windows, allow(dead_code))]
mod remote_watch;
mod route;
mod runs;
#[cfg(unix)]
mod rustup;
mod savings;
mod sched;
mod shadow;
mod shim;
mod slots;
mod split;
mod split_apply;
mod split_index;
mod status;
mod summary;
mod support;
mod sys;
mod telemetry;
mod test_bundle;
#[cfg(all(test, unix))]
mod test_fork;
mod test_pool;
mod test_runner;
mod toolchain;
mod toolchain_policy;
mod update;

use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::path::PathBuf;

const AFTER_HELP: &str = "\
Agents: use `justrust check`, `justrust test`, `justrust build`, `justrust clippy`,
and `justrust run` instead of the matching cargo commands. They take exactly the
same arguments as cargo, record a timing profile, and print compact output:
errors and failing tests in full, the first few warnings, no progress noise,
then a one-line verdict. The full output is always saved: `justrust log`.

Where builds run: signed in to hosted builds (API key or subscription),
they run on hosted machines and a hosted failure is not replaced by a local
compile: the output says what to check, how to report it
(`justrust feedback --kind infra-urgent`), and when to go local. Choose per
command with `--local`, `--remote`, or `--auto` (the router: remote only
when predicted faster), or set JUSTRUST_REMOTE=off|force|auto.
`justrust local on` allows local compiles and automatic fallback again.
Give a reason for going local with `--local=\"why\"` (or
JUSTRUST_LOCAL_REASON). A requested local build without a reason is refused
unless JUSTRUST_REQUIRE_LOCAL_REASON=0 (env or ~/.config/jcode env file).

The --target option selects the output, not the build machine. JustRust
chooses the hosted worker automatically.

Examples:
  justrust build --remote --target aarch64-apple-darwin --release
  justrust check -p my-crate
  justrust test -p my-crate --lib some_module::
  justrust test -p my-crate -- --nocapture
  justrust log --grep warning      full output of the last run
  justrust show                    where the time went in the last run

Human terminal UI (explicit opt-in, never used by build/status commands):
  justrust interactive dashboard";

#[derive(Parser)]
#[command(name = "justrust", version, about, after_help = AFTER_HELP)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Arguments passed through to cargo unchanged.
#[derive(clap::Args)]
struct Passthrough {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<OsString>,
}

#[derive(Subcommand)]
enum Command {
    /// Human-operated terminal interfaces. Never entered by other commands.
    Interactive {
        #[command(subcommand)]
        command: InteractiveCommand,
    },
    /// Pack or execute portable, trusted test executable bundles.
    TestBundle {
        #[command(subcommand)]
        cmd: test_bundle::BundleCmd,
    },
    /// Build on hosted Linux first. Use a trusted Mac for SDK links, signing, tests or Xcode.
    MacosLink {
        #[command(subcommand)]
        cmd: macos_link::Command,
    },
    /// Run an account-authorized job on a managed Apple Silicon Mac (one hosted build).
    Macos {
        #[command(subcommand)]
        cmd: managed_macos::Command,
    },
    /// Authorize temporary hosted build testing in this project, or stop it.
    Support {
        #[command(subcommand)]
        cmd: support::Command,
    },
    /// Recompile an account-private hosted snapshot by build ID (normal quota, no local fallback).
    Replay(replay::Opts),
    /// `cargo check` with compact agent output and a timing profile.
    #[command(disable_help_flag = true)]
    Check(Passthrough),
    /// `cargo test` with compact agent output and a timing profile.
    #[command(disable_help_flag = true)]
    Test(Passthrough),
    /// `cargo build` with compact agent output and a timing profile.
    #[command(disable_help_flag = true)]
    Build(Passthrough),
    /// `cargo zigbuild` with recording and hosted static musl release support.
    #[command(disable_help_flag = true)]
    Zigbuild(Passthrough),
    /// `cargo clippy` with compact agent output and a timing profile.
    #[command(disable_help_flag = true)]
    Clippy(Passthrough),
    /// `cargo run` with compact agent output and a timing profile.
    #[command(disable_help_flag = true)]
    Run(Passthrough),
    /// Formal verification with Kani (`cargo kani`) and compact verdict output.
    #[command(disable_help_flag = true)]
    Verify(Passthrough),
    /// Run any cargo command, recording it with normal cargo output.
    #[command(disable_help_flag = true)]
    Cargo(Passthrough),
    /// Print the full saved output of a run (default: the latest).
    Log {
        /// Run id or prefix, or "last".
        id: Option<String>,
        /// Only lines containing this text.
        #[arg(long)]
        grep: Option<String>,
        /// Only the last N lines.
        #[arg(long)]
        tail: Option<usize>,
    },
    /// List recorded runs.
    Runs {
        /// Number of runs to show.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Only runs started in or below the current directory.
        #[arg(long)]
        here: bool,
        #[arg(long)]
        json: bool,
        /// Only failed runs.
        #[arg(long)]
        failed: bool,
        /// Only failures that are not the code's fault (toolchain, infra,
        /// unclassified): the ones justrust should fix.
        #[arg(long, conflicts_with = "failed")]
        ours: bool,
    },
    /// Sum known skipped task time across retained recordings (not wall-clock savings).
    Savings {
        /// Restrict to the last N days. By default, use all retained history.
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        here: bool,
        #[arg(long)]
        json: bool,
    },
    /// What is compiling right now, how far along, and the estimated time left.
    Status {
        #[arg(long)]
        json: bool,
        /// One line of Waybar custom-module JSON.
        #[arg(long)]
        waybar: bool,
        /// Print again every N seconds (for Waybar's continuous `exec`).
        #[arg(long, value_name = "SECS")]
        watch: Option<f64>,
    },
    /// Show where the time went in a recorded run (default: the latest).
    Show {
        /// Run id or prefix, or "last".
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Where end-to-end build wait went across recorded runs: routing,
    /// hosted admission, source sync, cargo phases, artifacts, reporting.
    Profile {
        /// Only runs from the last N days (fractions allowed).
        #[arg(long)]
        days: Option<f64>,
        /// Only runs under the current directory.
        #[arg(long)]
        here: bool,
        /// Only runs built remotely.
        #[arg(long, conflicts_with = "local")]
        remote: bool,
        /// Only runs built locally.
        #[arg(long)]
        local: bool,
        /// Skip runs whose waterfall is reconstructed from older records.
        #[arg(long)]
        measured: bool,
        /// Split into categories, e.g. `--by command,profile,scope`:
        /// check/test/build, dev/release, and no-op/incremental/some-deps/cold.
        #[arg(long, value_enum, value_delimiter = ',')]
        by: Vec<profile::Dim>,
        #[arg(long)]
        json: bool,
    },
    /// Validate native execution graph receipts without claiming full-pipeline coverage.
    Graph {
        /// A receipt JSON file or directory written by jr-cargo.
        path: PathBuf,
        /// An explicit native owner manifest defining expected scheduler captures.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// An explicit compiler-launch authority manifest, including child receipts.
        #[arg(long, conflicts_with = "manifest")]
        compiler_manifest: Option<PathBuf>,
        /// Opt in to bounded 512 MiB captures with up to one million read/binding events.
        #[arg(long, conflicts_with_all = ["manifest", "compiler_manifest"])]
        large_capture: bool,
        /// Derive bounded first-cache call provenance, not an execution dependency graph.
        #[arg(long, conflicts_with_all = ["manifest", "compiler_manifest"])]
        cache_call_provenance: bool,
        /// Validate explicit nonincremental dispatch-result availability, not execution DAG edges.
        #[arg(long, conflicts_with_all = ["manifest", "compiler_manifest"])]
        dispatch_result_provenance: bool,
        /// Validate opt-in native query execution CPU ownership, never full work/span.
        #[arg(long, conflicts_with_all = ["manifest", "compiler_manifest"])]
        query_cpu_ownership: bool,
        /// Export only validated native fork/join tasks with retained exclusive CPU weights.
        #[arg(long, conflicts_with_all = ["manifest", "compiler_manifest"])]
        observed_task_dag: bool,
        /// Validate opt-in native query and fork/join flow, never full execution span.
        #[arg(long, conflicts_with_all = ["manifest", "compiler_manifest"])]
        execution_flow_dag: bool,
        /// Validate native latch readiness with explicit unknown visibility gaps, never full span.
        #[arg(long, conflicts_with_all = ["manifest", "compiler_manifest"])]
        latch_readiness_dag: bool,
        #[arg(long)]
        json: bool,
    },
    /// List this workspace's per-agent build slots, or remove the free ones.
    Slots {
        /// Remove every slot that is not in use.
        #[arg(long)]
        clean: bool,
        /// Run the slot GC now (idle age and exclusive-size budget).
        #[arg(long)]
        gc: bool,
        /// Re-measure slot sizes instead of using the last GC's numbers.
        #[arg(long)]
        du: bool,
        /// Internal: background GC of the slots under this dir.
        #[arg(long, hide = true)]
        gc_root: Option<PathBuf>,
    },
    /// Collect stale incremental compilation state: crate directories no
    /// build has used for days, or that a newer crate id replaced.
    IncrGc {
        /// Incremental directories (`.../incremental`). Default: this
        /// workspace's target dir and slots, and the hosted shared stores.
        roots: Vec<PathBuf>,
        /// Report what would be removed and delete nothing.
        #[arg(long)]
        dry_run: bool,
        /// Internal: detached run after a build.
        #[arg(long, hide = true)]
        background: bool,
    },
    /// Show the shared dependency cache: size, entries, hit rate.
    Cache {
        /// Evict least recently used entries down to the size cap
        /// (`JUSTRUST_DEPCACHE_MAX`, default a quarter of free disk, 30G to 150G).
        #[arg(long)]
        prune: bool,
        /// Remove every entry not used in the last 10 minutes.
        #[arg(long)]
        clear: bool,
        /// Background collection after a run (internal).
        #[arg(long, hide = true)]
        auto: bool,
        /// Upload queued entries to the remote cache now (runs in the
        /// background after builds on its own).
        #[arg(long)]
        sync: bool,
        /// Copy every dependency entry of the local cache into a prebuilt
        /// store directory (`<dir>/v1/...`, served read-only to
        /// `JUSTRUST_PREBUILT`). For the prebuild fleet.
        #[arg(long, value_name = "DIR")]
        publish: Option<PathBuf>,
        /// Why dependency units missed over the last DAYS days: reasons,
        /// then the costliest packages with the key part that moved.
        #[arg(long, value_name = "DAYS", num_args = 0..=1, default_missing_value = "7")]
        misses: Option<f64>,
    },
    /// Early type errors from a resident rust-analyzer (opt-in with
    /// JUSTRUST_EARLY=1): start, stop, or status of this workspace's daemon.
    Early {
        /// start | stop | status
        #[arg(default_value = "status")]
        action: String,
    },
    /// Resident build daemon (opt-in with JUSTRUST_BUILDD=1): status,
    /// start, stop, or `prebuild -- check -p x` to start a build early.
    Daemon {
        /// status | start | stop | prebuild
        #[arg(default_value = "status")]
        action: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Pinned Rust toolchain (justrust.toml `[toolchain] channel`):
    /// status, install, pin, unpin, remove.
    Toolchain {
        #[command(subcommand)]
        cmd: Option<ToolchainCmd>,
    },
    /// Install a `cargo` proxy so every build is recorded automatically.
    Install {
        /// Directory for the proxy. Must come before the real cargo on PATH.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Remove the `cargo` proxy.
    Uninstall {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Modules `JUSTRUST_SHADOW=1` can route to a shadow leaf crate, ranked
    /// by recorded edits in this workspace.
    Shadow {
        #[arg(long, default_value_t = 30.0)]
        days: f64,
        #[arg(long, default_value_t = 15)]
        top: usize,
    },
    /// Compile work that incremental compilation did not reuse, from the
    /// compiler's reuse ledger: what a finer-grained design would skip.
    Reuse {
        /// Only runs from the last N days.
        #[arg(long, default_value_t = 7.0)]
        days: f64,
        /// Only runs under the current directory.
        #[arg(long)]
        here: bool,
        /// Rows per table.
        #[arg(long, default_value_t = 12)]
        top: usize,
        #[arg(long)]
        json: bool,
    },
    /// Which code to move into its own crate to stop rebuild cascades,
    /// from recorded runs in this workspace and its module graph.
    Split {
        /// Only runs from the last N days.
        #[arg(long, default_value_t = 30.0)]
        days: f64,
        /// Number of recommendations.
        #[arg(long, default_value_t = 8)]
        top: usize,
        /// Replay these recorded run ids instead of this workspace's history
        /// (for checking estimates against runs made in a scratch worktree).
        #[arg(long, hide = true, num_args = 1..)]
        runs: Vec<String>,
        /// Do the split: move <crate>::<module> into a new crate in this
        /// working tree. Requires a clean git tree (the pre-split commit),
        /// verifies with cargo, and commits the result; on failure restores
        /// the tree.
        #[arg(long, value_name = "CRATE::MODULE")]
        apply: Option<String>,
        /// Name of the new crate (default: <crate>-<module>).
        #[arg(long, requires = "apply")]
        name: Option<String>,
        /// With --apply: print the plan and change nothing.
        #[arg(long, requires = "apply")]
        dry_run: bool,
        /// Recompute the per-file split hints builds show (normally run in
        /// the background after builds that edited files).
        #[arg(long, hide = true, conflicts_with = "apply")]
        refresh_hints: bool,
    },
    /// Sign in to Jcode for hosted remote builds (device flow in the
    /// browser). Works without a TTY: prints the URL to relay to the user.
    Login {
        /// Print the URL and exit. Later justrust commands finish the
        /// sign-in once it is approved.
        #[arg(long)]
        no_wait: bool,
    },
    /// Remove the Jcode API key (keeps other settings in the file).
    Logout,
    /// Where compiles may run. Default `hosted-first`: signed-in builds go to
    /// hosted machines with no automatic local fallback, `--local="<why>"`
    /// builds here on request. `on` allows the router and local fallback,
    /// `off` refuses every local compile. `status` shows it.
    Local {
        /// hosted-first, on, off, or status
        #[arg(default_value = "status")]
        action: String,
        /// Why (recorded with `off`)
        #[arg(long)]
        reason: Option<String>,
    },
    /// MCP server on stdio for the Jcode account: status, sign-in, API keys,
    /// billing links. `claude mcp add justrust -- justrust mcp`.
    Mcp,
    /// Tell installed coding agents (Claude Code, Codex, Gemini CLI, Jcode)
    /// to use justrust: adds a short managed block to their global
    /// instruction file. Safe to rerun.
    Agents {
        /// Take the block out again.
        #[arg(long)]
        remove: bool,
        /// Show what would change.
        #[arg(long)]
        dry_run: bool,
        /// Only report changes.
        #[arg(long, hide = true)]
        quiet: bool,
    },
    /// Subscribe for hosted builds (7 days or 500 trial builds with a card, then
    /// $20/month for 2,000 builds), or
    /// switch an existing plan: to the next tier, or to `--plan N`.
    Upgrade {
        /// Plan in USD per month (multiples of $10, $20 to $1,000). Default:
        /// $20 for a new subscription, the next tier up for subscribers.
        #[arg(long)]
        plan: Option<u32>,
        /// Print the checkout URL and exit. Remote builds resume by
        /// themselves once paid.
        #[arg(long)]
        no_wait: bool,
    },
    /// Experimental: the remote compile machine (create, start, stop, status, ssh).
    Remote {
        #[command(subcommand)]
        cmd: RemoteCmd,
    },
    /// Account-private run and benchmark records, uploaded automatically
    /// (list, show, or put a JSON file).
    Records {
        /// list (default), show KIND ID, or put KIND ID FILE.
        args: Vec<String>,
    },
    /// Retired: builds upload to `justrust records` automatically.
    #[command(hide = true)]
    Export {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _args: Vec<String>,
    },
    /// Analyze cargo invocations recorded in Jcode session history.
    History {
        /// Session directory. Defaults to ~/.jcode/sessions.
        #[arg(long)]
        sessions: Option<PathBuf>,
        /// Only include sessions whose working directory contains this string.
        #[arg(long)]
        repo: Option<String>,
        /// Ignore calls longer than this many seconds (hung processes).
        #[arg(long, default_value_t = 1800.0)]
        max_wall: f64,
        /// Write every extracted call as JSON lines to this file.
        #[arg(long)]
        dump: Option<PathBuf>,
        /// Number of command patterns to list.
        #[arg(long, default_value_t = 15)]
        top: usize,
    },
    /// Update justrust now, or show/change automatic updates
    /// (`status`, `on`, `off`). Release binaries update themselves daily.
    Update {
        /// now (default) | status | on | off
        #[arg(default_value = "now")]
        action: String,
        /// Update even while a build runs, or replace a source build.
        #[arg(long)]
        force: bool,
    },
    /// Send an explicit message to maintainers (max 4096 UTF-8 bytes).
    /// `--kind infra-urgent` reports a hosted failure that blocks work and
    /// emails the maintainer. Do not include secrets or private paths.
    /// Respects telemetry opt-out.
    Feedback {
        /// Message to send. Quote it as one argument.
        message: String,
        /// What it is about.
        #[arg(long, value_enum, default_value = "general")]
        kind: feedback::Kind,
    },
    /// Plan local release signing. Pass --execute explicitly to sign on the target OS.
    SignRelease {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Persist user platform defaults without storing credentials.
    Setup {
        #[command(subcommand)]
        command: platform_config::Command,
    },
    /// Anonymous usage stats: status (default), on, off.
    /// Also off with JUSTRUST_NO_TELEMETRY=1 or DO_NOT_TRACK=1.
    Telemetry {
        /// status | on | off
        #[arg(default_value = "status")]
        action: String,
    },
}

#[derive(Subcommand)]
enum InteractiveCommand {
    /// Open your builds, results, logs and account usage in a terminal dashboard.
    Dashboard,
}

#[derive(Subcommand)]
enum ToolchainCmd {
    /// Manage an opt-in active and last-good compiler pair.
    Slots {
        #[command(subcommand)]
        cmd: toolchain::slots::Command,
    },
    /// Import a lawfully supplied macOS SDK into this build host's managed store.
    ImportDarwinSdk {
        source: PathBuf,
        /// Confirm that you have rights to use this SDK on this host.
        #[arg(long)]
        licensed: bool,
    },
    /// Which toolchain builds here use, and what is installed (default).
    Status,
    /// Download a toolchain (default: the one pinned here) from
    /// static.rust-lang.org into ~/.justrust/toolchains.
    Install {
        /// nightly-YYYY-MM-DD, beta-YYYY-MM-DD, X.Y.Z, or `nightly` (latest
        /// complete).
        spec: Option<String>,
    },
    /// Pin this project (writes justrust.toml) and install it.
    Pin {
        /// nightly-YYYY-MM-DD, X.Y.Z, or `nightly` (latest complete).
        spec: String,
        #[arg(long)]
        no_install: bool,
    },
    /// Remove the pin: builds here use the system toolchain again.
    Unpin,
    /// Delete an installed toolchain.
    Remove { spec: String },
    /// Install a jr-cargo build (justrust's cargo fork) into a toolchain:
    /// builds with that toolchain then run it instead of stock cargo
    /// (`JUSTRUST_CARGO_FORK=0` turns it off). Must be built from the
    /// cargo commit the toolchain ships.
    CargoFork {
        /// Path to the built binary, e.g. ~/justrust/toolchain/cargo/target/release/cargo.
        binary: PathBuf,
        /// Toolchain (default: the one pinned here, or the only installed one).
        #[arg(long)]
        toolchain: Option<String>,
    },
    /// Download the wild linker (pinned release, checksum verified). Local
    /// crates (test binaries, bins) then link with it, falling back to the
    /// configured linker if wild fails. `JUSTRUST_LINKER=off` disables it.
    Wild,
    /// Install a jr-rustc build (justrust's rustc fork) as toolchain
    /// `jr-<commit>`. With no pin, builds then use the newest installed jr
    /// toolchain (`JUSTRUST_TOOLCHAIN=system` to opt out). Proc-macro caching
    /// requires enforced inputs, or experimental `JUSTRUST_CACHE_PROC_MACROS=1`.
    JrInstall {
        /// Sysroot with bin/{rustc,rustdoc,clippy-driver,cargo-clippy,rustfmt,cargo-fmt}.
        #[arg(default_value = "~/justrust/toolchain/rustc/build/host/stage2")]
        sysroot: String,
        /// Installed toolchain to take Cargo binaries from; formatters must come from the owned sysroot.
        #[arg(long, default_value = "nightly-2026-10-08")]
        cargo_from: String,
        /// Stage for explicit pins only, without changing the default compiler.
        #[arg(long)]
        no_default: bool,
    },
}

#[derive(Subcommand)]
enum RemoteCmd {
    /// Manage compiler slots on hosted using this exact immutable client.
    ToolchainSlots {
        #[command(subcommand)]
        cmd: toolchain::slots::Command,
    },
    /// Create the machine, or start it if it is stopped.
    Up {
        /// AWS region (default us-west-2).
        #[arg(long)]
        region: Option<String>,
        /// EC2 instance type (default c7i.8xlarge, 32 vCPUs).
        #[arg(long = "type")]
        instance_type: Option<String>,
        /// On-demand instead of spot.
        #[arg(long)]
        on_demand: bool,
        /// Minutes without load or a login before it stops itself (default 30).
        #[arg(long)]
        idle_minutes: Option<u32>,
    },
    /// Stop the machine (the disk and its caches are kept).
    Down,
    /// Terminate the machine and delete its disk.
    Destroy {
        #[arg(long)]
        yes: bool,
    },
    /// State, cost, round trip, load, and toolchain of the machine.
    Status {
        #[arg(long)]
        json: bool,
        /// One line of Waybar custom-module JSON.
        #[arg(long)]
        waybar: bool,
        /// Watch changes immediately; N seconds between machine-metric samples.
        #[arg(long, value_name = "SECS")]
        watch: Option<f64>,
    },
    /// Open a shell on the machine, or run a command there.
    Ssh {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Inspect authenticated target-GC receipts ON THIS MACHINE (no SSH or
    /// source scan). Run on the host through `remote ssh` for hosted maintenance.
    #[cfg(unix)]
    Gc {
        /// Delete only eligible registered targets needed by disk watermarks.
        #[arg(long)]
        apply: bool,
        /// Exact canonical prefix used by the authenticated agent (normally empty).
        #[arg(long, default_value = "")]
        prefix: String,
    },
    /// `justrust check` on the machine (syncs the source first).
    #[command(disable_help_flag = true)]
    Check(RemoteArgs),
    /// `justrust test` on the machine.
    #[command(disable_help_flag = true)]
    Test(RemoteArgs),
    /// `justrust build` on the machine.
    #[command(disable_help_flag = true)]
    Build(RemoteArgs),
    /// `justrust clippy` on the machine.
    #[command(disable_help_flag = true)]
    Clippy(RemoteArgs),
    /// Choose where remote builds run: hosted (Jcode account, see
    /// `justrust login`), aws (legacy: the machine `remote up` creates in
    /// your AWS account), ssh (`justrust remote use ssh <[user@]host>`), or off.
    Use {
        kind: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Shell assignments for scripts (`eval "$(justrust remote env)"`):
    /// JR_REMOTE_KIND, JR_REMOTE_DEST, JR_REMOTE_SSH (ssh with the shared
    /// connection's options, also usable as `rsync -e`). Starts the machine
    /// if needed.
    Env {
        /// Renew the authenticated hosted lease even when SSH is already connected.
        /// For bounded, active remote work, not an idle-machine pin.
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(clap::Args)]
struct RemoteArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

impl RemoteArgs {
    // Resolve the backend only after a pending login has had a chance to
    // finish. Nested commands bypass the ordinary local/remote router.
    fn run(self, sub: &str) -> anyhow::Result<()> {
        let mut command = self.args;
        command.insert(0, sub.to_owned());
        let inferred = route::hosted_darwin_default(&mut command, remote_backend::load().as_ref())?;
        let full: Vec<_> = command.iter().map(OsString::from).collect();
        if !hosted_worker::bind_request(sub, &full[1..])?
            && remote_backend::load() == Some(remote_backend::Backend::Hosted)
        {
            route::validate_hosted_request(&full)?;
        }
        route::report_darwin_default(inferred);
        remote_build::run(sub, command.split_off(1))
    }
}

/// `justrust <check|test|build|clippy|run|cargo> ARGS...` -> the subcommand
/// and ARGS exactly as given, `--help` included (cargo's help, as before).
fn passthrough_split(argv: &[OsString]) -> Option<(&'static str, Vec<OsString>)> {
    let sub = argv.get(1)?.to_str()?;
    let sub = [
        "check", "test", "build", "zigbuild", "clippy", "run", "cargo",
    ]
    .into_iter()
    .find(|s| *s == sub)?;
    Some((sub, argv[2..].to_vec()))
}

/// A help request isn't a build. Pass only a known subcommand and the help
/// flag to real Cargo, before login, reuse, SDK provisioning or source sync.
fn check_cargo_args(sub: &str, args: &[OsString]) -> anyhow::Result<()> {
    hosted_worker::reject_overrides(args)?;
    if let Some(help) = args
        .iter()
        .take_while(|a| *a != "--")
        .find(|a| *a == "-h" || *a == "--help")
    {
        let mut cargo = std::process::Command::new(paths::real_cargo()?);
        return Err(sys::exec(cargo.arg(sub).arg(help)).into());
    }
    Ok(())
}

fn remote_cargo_sub(argv: &[OsString]) -> Option<&str> {
    match (argv.get(1)?.to_str()?, argv.get(2)?.to_str()?) {
        ("remote", sub @ ("check" | "test" | "build" | "clippy")) => Some(sub),
        _ => None,
    }
}

/// Nested commands take verbatim Cargo args, including a leading `--`.
/// Give clap its own delimiter so it never consumes Cargo's separator.
fn remote_cli_args(mut argv: Vec<OsString>) -> anyhow::Result<Vec<OsString>> {
    if remote_cargo_sub(&argv).is_some() {
        argv.insert(3, "--".into());
    } else if argv.get(1).is_some_and(|a| a == "remote") {
        match argv.get(2).and_then(|a| a.to_str()) {
            Some("up") => hosted_worker::reject_overrides(&argv[3..])?,
            Some("use") if argv.get(3).is_some_and(|s| s == "hosted") => {
                hosted_worker::reject_overrides(&argv[4..])?;
            }
            _ => {}
        }
    }
    Ok(argv)
}

/// `--local` / `--remote` / `--auto` before any `--`: aliases for
/// JUSTRUST_REMOTE=off|force|auto (the router). `--local=<why>` also
/// records why (JUSTRUST_LOCAL_REASON), see `route::require_local_reason`.
fn take_route_flags(args: Vec<OsString>) -> (Vec<OsString>, Option<&'static str>, Option<String>) {
    let mut mode = None;
    let mut why = None;
    let mut out = Vec::with_capacity(args.len());
    let mut passed = false;
    for a in args {
        passed |= a == "--";
        match a.to_str() {
            Some("--local") if !passed => mode = Some("off"),
            Some(s) if !passed && s.starts_with("--local=") => {
                mode = Some("off");
                why = Some(s["--local=".len()..].to_string());
            }
            Some("--remote") if !passed => mode = Some("force"),
            Some("--auto") if !passed => mode = Some("auto"),
            _ => out.push(a),
        }
    }
    (out, mode, why)
}

/// Whether a build reached through the `cargo` shim goes through local vs
/// hosted routing. Agent sessions (`JCODE_SESSION_ID`) and Jcode's explicit
/// dev wrapper (`JCODE_IN_DEV_CARGO`) route by default, while
/// interactive shells keep plain recorded cargo: an editor's background
/// `cargo check` on every save must not spend the account's hosted builds
/// under the hosted-first default. `justrust local off` routes those too. `JUSTRUST_CARGO_ROUTE=0`
/// opts out, `=1` opts a non-agent shell in. A cargo nested inside a
/// recorded run (build scripts, tests) never routes again.
fn cargo_shim_routes(agent: bool, dev_wrapper: bool, nested: bool, setting: Option<&str>) -> bool {
    if nested {
        return false;
    }
    match setting {
        Some("0" | "off" | "false" | "no") => false,
        Some("1" | "on" | "true" | "yes") => true,
        _ => agent || dev_wrapper,
    }
}

/// The resident build daemon comes first: the build it runs is this same
/// binary with the request's environment, so it routes exactly as the
/// request would here (hosted by default when signed in) and its answer is
/// the routed build's answer. That lets hosted builds share an identical
/// run in flight and claim a prebuild started when the sources were edited.
/// Without a daemon the build is routed here, then shadowed, as before.
fn route_then_accelerate(
    full: &[OsString],
    route: impl FnOnce(&[OsString]),
    daemon: impl FnOnce(&[OsString]) -> Option<i32>,
    shadow: impl FnOnce(&[OsString]),
) -> Option<i32> {
    if let Some(code) = daemon(full) {
        return Some(code);
    }
    route(full);
    shadow(full);
    None
}

fn agent(sub: &str, args: Vec<OsString>) -> ! {
    let (args, route_mode, local_why) = take_route_flags(args);
    let (args, rerun) = test_reuse::take_rerun_flag(args);
    if let Some(m) = route_mode {
        // SAFETY: single-threaded here, before any build starts.
        unsafe { std::env::set_var("JUSTRUST_REMOTE", m) };
    }
    if let Some(w) = local_why {
        // SAFETY: as above.
        unsafe { std::env::set_var("JUSTRUST_LOCAL_REASON", w) };
    }
    let mut full = vec![OsString::from(sub)];
    full.extend(args);
    #[cfg(target_os = "macos")]
    mac_warm::request(&full);
    // Only a direct foreground request can participate. Resolve the approval
    // before reusing an old test verdict or asking a speculative daemon.
    if route_mode != Some("auto") {
        match support::route(&full) {
            Ok(Some(code)) => std::process::exit(code),
            Ok(None) => {}
            Err(e) => {
                eprintln!("justrust: hosted support: {e:#} (no local fallback)");
                std::process::exit(2);
            }
        }
    }
    // A remote request that requires a native runtime cannot use a local
    // test result, a Linux prediction or a different transport on failure.
    if route::requested_mode() == route::Mode::Force {
        match hosted_worker::bind_request(sub, &full[1..]) {
            Ok(false) => {}
            Ok(true) => {
                let result = full[1..]
                    .iter()
                    .map(|arg| {
                        arg.to_str()
                            .map(str::to_owned)
                            .ok_or_else(|| anyhow::anyhow!("native arguments must be UTF-8"))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
                    .and_then(|args| remote_build::run(sub, args));
                if let Err(e) = result {
                    eprintln!("justrust: {e:#}");
                }
                std::process::exit(2);
            }
            Err(e) => {
                eprintln!("justrust: {e:#}");
                std::process::exit(2);
            }
        }
    }
    // A caller-selected Darwin destination is local to this invocation. It
    // must not become a daemon prediction, a support retry or a worker path.
    if route_mode == Some("force") && sub == "build" && std::env::var_os(route::ON_AGENT).is_none()
    {
        match route::explicit_darwin_output(&full) {
            Ok(Some(code)) => std::process::exit(code),
            Ok(None) => {}
            Err(e) => {
                eprintln!("justrust: hosted macOS build: {e:#} (no local fallback)");
                std::process::exit(1);
            }
        }
    }
    // Don't reuse a verdict from another backend for a target that cannot
    // be tested here. A matched native request already exited above.
    if sub == "test"
        && route::mode() == route::Mode::Force
        && std::env::var_os(route::ON_AGENT).is_none()
        && remote_backend::load() == Some(remote_backend::Backend::Hosted)
        && let Err(e) = route::validate_hosted_request(&full)
    {
        eprintln!("justrust: {e}");
        std::process::exit(1);
    }
    // An identical passing test run needs no sync, build or run at all.
    if !rerun && let Some(code) = test_reuse::try_reuse(&full) {
        std::process::exit(code);
    }
    // The daemon's build routes itself (hosted or local) like this one.
    if let Some(code) = route_then_accelerate(
        &full,
        route::maybe_remote,
        buildd::maybe_run,
        shadow::maybe_route,
    ) {
        std::process::exit(code);
    }
    let max_warnings = std::env::var("JUSTRUST_MAX_WARNINGS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(agent_output::DEFAULT_MAX_WARNINGS);
    record::run(
        full,
        record::Options {
            agent: true,
            max_warnings,
        },
    )
}

pub fn main() -> anyhow::Result<()> {
    e2e::init();
    let argv0 = std::env::args_os().next().unwrap_or_default();
    let name = sys::program_name(&argv0);
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("-flavor"))
        && std::env::var_os(macos_link::CAPTURE).is_some()
    {
        return macos_link::capture();
    }
    // `justrust __build-script <real> ...`: the build-script run wrapper.
    let mut rest = std::env::args_os().skip(1);
    if rest.next().as_deref() == Some(std::ffi::OsStr::new("__build-script"))
        && let Some(real) = rest.next()
    {
        buildscript::main(PathBuf::from(real), rest.collect());
    }
    // `justrust __test-runner <binary> ...`: cargo's runner during `test`.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(test_runner::SUBCOMMAND))
    {
        test_runner::main(std::env::args_os().skip(2));
    }
    // Remote build plumbing: the local sync daemon and the agent it starts
    // on the remote machine. Internal, not part of the CLI.
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|a| a.to_str())
    {
        Some("__daemon") => remote_daemon::main(),
        Some(early::DAEMON_ARG) => early::daemon_main(
            std::env::args_os()
                .nth(2)
                .map(PathBuf::from)
                .unwrap_or_default(),
        ),
        Some(buildd::DAEMON_ARG) => buildd::daemon_main(),
        #[cfg(target_os = "macos")]
        Some(mac_warm::ARG) => {
            mac_warm::watch();
            return Ok(());
        }
        Some(telemetry::BG_ARG) => telemetry::background_main(),
        Some(remote_hosted::EVENT_SENDER_ARG) => remote_hosted::event_sender_main(),
        Some(records_queue::ARG) => records_queue::sender_main(),
        Some(remote_tunnel::ARG) => remote_tunnel::main(),
        Some("__native") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            match remote_native::cli(&args) {
                Ok(code) => std::process::exit(code),
                Err(error) => {
                    eprintln!("justrust native: {error:#}");
                    std::process::exit(255);
                }
            }
        }
        Some("__agent") => {
            let prefix = match std::env::args().nth(2).as_deref() {
                Some("--prefix") => std::env::args().nth(3),
                other => other.map(str::to_owned),
            };
            remote_agent::main(prefix)
        }
        Some(stock_verify::ARG) => stock_verify::main(std::env::args().nth(2)),
        #[cfg(unix)]
        Some(remote_session::ARG) => remote_session::main(),
        Some(remote_artifacts::ARG) => remote_artifacts::serve_main(),
        #[cfg(target_os = "linux")]
        Some(macos_link::ARG) => return macos_link::compile(),
        Some(localcache::FINISH_ARG) => localcache::finish_main(
            std::env::args_os()
                .nth(2)
                .map(PathBuf::from)
                .unwrap_or_default(),
        ),
        _ => {}
    }
    if linker::invoked_as_ld(&argv0) {
        linker::ld_main();
    }
    if shim::invoked_as_shim(&argv0) {
        shim::main();
    }
    // Read-only status RPC, before telemetry, updates or account polling. Use
    // the build resolver, never a command or executable path from a receipt.
    if name != "cargo"
        && std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__probe-toolchain"))
    {
        let spec = toolchain::Spec::parse(&std::env::args().nth(2).unwrap_or_default())?;
        println!("{}", toolchain::probe_location(&spec)?);
        return Ok(());
    }
    // Managed jobs have their own admission path. In particular --dry-run
    // must not poll login, update, send telemetry or apply host defaults.
    if name != "cargo"
        && std::env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "macos" || arg == "support")
    {
        return dispatch(Cli::parse().command);
    }
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("setup")) {
        platform_config::apply_defaults()?;
    }
    telemetry::install_panic_hook();
    if name == "cargo" {
        #[cfg(target_os = "macos")]
        mac_warm::request(&[]);
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        // Agents reach justrust through the `cargo` shim too (wrapper
        // scripts such as jcode's dev_cargo.sh). Give their builds the same
        // local-vs-hosted routing as `justrust check|test|build`, so hosted
        // machines do the heavy compiles instead of the laptop battery.
        if cargo_shim_routes(
            std::env::var_os("JCODE_SESSION_ID").is_some() || nolocal::disabled(),
            std::env::var_os("JCODE_IN_DEV_CARGO").is_some(),
            std::env::var_os("JUSTRUST_RUN_DIR").is_some(),
            std::env::var("JUSTRUST_CARGO_ROUTE").ok().as_deref(),
        ) {
            if let Some(sub @ ("check" | "build" | "test" | "clippy" | "run" | "zigbuild")) =
                args.first().and_then(|s| s.to_str())
            {
                check_cargo_args(sub, &args[1..])?;
            }
            route::maybe_remote(&args);
        }
        record::main(args);
    }
    update::notices();

    // Cargo passthrough subcommands take argv verbatim: clap swallows a
    // leading `--` (`justrust test -- --skip x` reached cargo as
    // `test --skip x` and failed).
    let argv: Vec<OsString> = std::env::args_os().collect();
    if let Some((sub, rest)) = passthrough_split(&argv) {
        if sub != "cargo" {
            check_cargo_args(sub, &rest)?;
        }
        account::poll_pending();
        if sub == "cargo" {
            #[cfg(target_os = "macos")]
            mac_warm::request(&[]);
            record::main(rest);
        }
        agent(sub, rest);
    }

    if let Some(sub) = remote_cargo_sub(&argv) {
        #[cfg(target_os = "macos")]
        mac_warm::request(&[]);
        check_cargo_args(sub, &argv[3..])?;
    }
    let cli = Cli::parse_from(remote_cli_args(argv)?);
    // A customer's link-only machine needs neither an account nor a network
    // connection. Do not poll a pending login or start telemetry/updates.
    if matches!(
        cli.command,
        Command::MacosLink {
            cmd: macos_link::Command::Inspect { .. }
                | macos_link::Command::Finish { .. }
                | macos_link::Command::Xcode(_)
                | macos_link::Command::Probe(_)
                | macos_link::Command::Native(_)
        }
    ) {
        return dispatch(cli.command);
    }
    if !matches!(
        cli.command,
        Command::Login { .. }
            | Command::Logout
            | Command::Mcp
            | Command::Feedback { .. }
            | Command::Interactive { .. }
    ) {
        account::poll_pending();
    }
    let is_feedback = matches!(cli.command, Command::Feedback { .. });
    let name = command_name(&cli.command);
    let started = std::time::Instant::now();
    let result = dispatch(cli.command);
    if let Some(name) = name {
        telemetry::record(
            "command",
            serde_json::json!({
                "name": name,
                "ok": result.is_ok(),
                "secs": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
            }),
        );
    }
    if !is_feedback {
        telemetry::maybe_spawn_background();
    }
    result
}

/// The subcommand's name for telemetry (no arguments). `None` for the
/// build commands (recorded as runs) and for `telemetry` itself.
fn command_name(c: &Command) -> Option<&'static str> {
    Some(match c {
        Command::Check(_)
        | Command::Test(_)
        | Command::Build(_)
        | Command::Zigbuild(_)
        | Command::Clippy(_)
        | Command::Run(_)
        | Command::Cargo(_)
        | Command::Macos { .. }
        | Command::Support { .. }
        | Command::Replay(_)
        | Command::Feedback { .. }
        | Command::Telemetry { .. } => return None,
        Command::SignRelease { .. } => "sign-release",
        Command::Setup { .. } => "setup",
        Command::TestBundle { .. } => "test-bundle",
        Command::MacosLink { .. } => "macos-link",
        Command::Log { .. } => "log",
        Command::Interactive { .. } => "interactive",
        Command::Runs { .. } => "runs",
        Command::Reuse { .. } => "reuse",
        Command::Savings { .. } => "savings",
        Command::Status { watch: Some(_), .. } => return None,
        Command::Status { .. } => "status",
        Command::Show { .. } => "show",
        Command::Profile { .. } => "profile",
        Command::Slots {
            gc_root: Some(_), ..
        } => return None,
        Command::Slots { .. } => "slots",
        Command::IncrGc {
            background: true, ..
        } => return None,
        Command::IncrGc { .. } => "incr-gc",
        Command::Cache { auto: true, .. } => return None,
        Command::Cache { .. } => "cache",
        Command::Early { .. } => "early",
        Command::Daemon { .. } => "daemon",
        Command::Toolchain { .. } => "toolchain",
        Command::Install { .. } => "install",
        Command::Uninstall { .. } => "uninstall",
        Command::Shadow { .. } => "shadow",
        Command::Split {
            refresh_hints: true,
            ..
        } => return None,
        Command::Split { apply: Some(_), .. } => "split_apply",
        Command::Split { .. } => "split",
        Command::Login { .. } => "login",
        Command::Graph { .. } => "graph",
        Command::Logout => "logout",
        Command::Local { .. } => "local",
        Command::Mcp => "mcp",
        Command::Agents { .. } => "agents",
        Command::Upgrade { .. } => "upgrade",
        Command::Remote { .. } => "remote",
        Command::Export { .. } => "export",
        Command::Records { .. } => "records",
        Command::History { .. } => "history",
        Command::Update { .. } => "update",
        Command::Verify(_) => "verify",
    })
}

fn dispatch(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Interactive {
            command: InteractiveCommand::Dashboard,
        } => dashboard::run()?,
        Command::TestBundle { cmd } => test_bundle::main(cmd),
        Command::MacosLink { cmd } => macos_link::run(cmd)?,
        Command::Macos { cmd } => std::process::exit(managed_macos::run(cmd)?),
        Command::Support { cmd } => std::process::exit(support::run(cmd)?),
        Command::Replay(opts) => std::process::exit(replay::run(opts)?),
        Command::Check(p) => agent("check", p.args),
        Command::Test(p) => agent("test", p.args),
        Command::Build(p) => agent("build", p.args),
        Command::Zigbuild(p) => agent("zigbuild", p.args),
        Command::Clippy(p) => agent("clippy", p.args),
        Command::Run(p) => agent("run", p.args),
        Command::Verify(p) => {
            let code = verify::run(p.args)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Command::Graph {
            path,
            manifest,
            compiler_manifest,
            large_capture,
            cache_call_provenance,
            dispatch_result_provenance,
            query_cpu_ownership,
            observed_task_dag,
            execution_flow_dag,
            latch_readiness_dag,
            json,
        } => {
            if let Some(manifest) = compiler_manifest {
                justrust_graph::compiler_command(&path, &manifest, json)?;
            } else {
                justrust_graph::command_with_latch_readiness_dag(
                    &path,
                    json,
                    manifest.as_deref(),
                    large_capture,
                    cache_call_provenance,
                    dispatch_result_provenance,
                    query_cpu_ownership,
                    observed_task_dag,
                    execution_flow_dag,
                    latch_readiness_dag,
                )?;
            }
        }
        Command::Cargo(p) => record::main(p.args),
        Command::Log { id, grep, tail } => runs::log(id.as_deref(), grep.as_deref(), tail)?,
        Command::Runs {
            limit,
            here,
            json,
            failed,
            ours,
        } => runs::list(
            limit,
            here,
            json,
            if ours {
                runs::FailFilter::Ours
            } else if failed {
                runs::FailFilter::Failed
            } else {
                runs::FailFilter::All
            },
        )?,
        Command::Savings { days, here, json } => savings::command(days, here, json)?,
        Command::Show { id, json } => runs::show(id.as_deref(), json)?,
        Command::Profile {
            days,
            here,
            remote,
            local,
            measured,
            by,
            json,
        } => profile::command(days, here, remote, local, measured, &by, json)?,
        Command::Status {
            json,
            waybar,
            watch,
        } => status::command(json, waybar, watch)?,
        Command::Shadow { days, top } => shadow::candidates_command(days, top)?,
        Command::Reuse {
            days,
            here,
            top,
            json,
        } => reuse::command(days, here, top, json)?,
        Command::Split {
            days,
            top,
            runs,
            apply,
            name,
            dry_run,
            refresh_hints,
        } => match apply {
            Some(target) => split_apply::command(&target, name.as_deref(), dry_run)?,
            None if refresh_hints => split::refresh_hints(days)?,
            None => split::command(days, top, &runs)?,
        },
        Command::Slots {
            clean,
            gc,
            du,
            gc_root,
        } => slots::command(clean, gc, du, gc_root)?,
        Command::IncrGc {
            roots,
            dry_run,
            background,
        } => incr_gc::command(roots, dry_run, background)?,
        Command::Cache {
            prune,
            clear,
            auto,
            sync,
            publish,
            misses,
        } => match misses {
            Some(days) => depcache_gc::misses(days),
            None => depcache_gc::command(prune, clear, auto, sync, publish)?,
        },
        Command::SignRelease { args } => platform_config::sign_release(args)?,
        Command::Setup { command } => platform_config::command(command)?,
        Command::Early { action } => early::command(&action)?,
        Command::Daemon { action, args } => buildd::command(&action, args)?,
        Command::Toolchain { cmd } => match cmd.unwrap_or(ToolchainCmd::Status) {
            ToolchainCmd::ImportDarwinSdk { source, licensed } => {
                anyhow::ensure!(
                    licensed,
                    "SDK import requires --licensed confirmation from the SDK owner"
                );
                println!("{}", darwin_tools::provision(&source)?);
            }
            ToolchainCmd::Slots { cmd } => toolchain::slots::run(cmd)?,
            ToolchainCmd::Status => toolchain::status()?,
            ToolchainCmd::Install { spec } => toolchain::install_command(spec)?,
            ToolchainCmd::Pin { spec, no_install } => toolchain::pin_command(&spec, no_install)?,
            ToolchainCmd::Unpin => toolchain::unpin_command()?,
            ToolchainCmd::Remove { spec } => toolchain::remove_command(&spec)?,
            ToolchainCmd::JrInstall {
                sysroot,
                cargo_from,
                no_default,
            } => {
                use anyhow::Context as _;
                let sysroot = match sysroot.strip_prefix("~/") {
                    Some(rest) => dirs::home_dir().context("no home")?.join(rest),
                    None => PathBuf::from(sysroot),
                };
                let from = toolchain::installed(&toolchain::Spec::parse(&cargo_from)?)?
                    .with_context(|| format!("{cargo_from} is not installed (`justrust toolchain install {cargo_from}`)"))?;
                let tc = toolchain::jr_install(&sysroot, &from, !no_default)?;
                println!("installed {} at {}", tc.id, tc.dir.display());
            }
            ToolchainCmd::CargoFork { binary, toolchain } => {
                toolchain::cargo_fork_command(&binary, toolchain)?
            }
            ToolchainCmd::Wild => linker::install_command()?,
        },
        Command::Install { dir } => install::install(dir)?,
        Command::Uninstall { dir } => install::uninstall(dir)?,
        Command::Login { no_wait } => account::login(no_wait)?,
        Command::Logout => account::logout()?,
        Command::Local { action, reason } => {
            nolocal::command(&action, reason)?;
            // Do not revive an old permission even if the user enables
            // local builds again before the watcher next wakes up.
            #[cfg(target_os = "macos")]
            if matches!(action.as_str(), "off" | "disable") {
                mac_warm::revoke();
            }
        }
        Command::Mcp => mcp::serve()?,
        Command::Agents {
            remove,
            dry_run,
            quiet,
        } => agents::command(remove, dry_run, quiet)?,
        Command::Upgrade { plan, no_wait } => account::upgrade(plan, no_wait)?,
        Command::Remote { cmd } => match cmd {
            RemoteCmd::Up {
                region,
                instance_type,
                on_demand,
                idle_minutes,
            } => remote::up(remote::UpOptions {
                region,
                instance_type,
                on_demand,
                idle_minutes,
            })?,
            RemoteCmd::Down => remote::down()?,
            RemoteCmd::Destroy { yes } => {
                if !yes {
                    anyhow::bail!("this terminates the machine and deletes its disk. Pass --yes");
                }
                remote::destroy()?
            }
            RemoteCmd::Status {
                json,
                waybar,
                watch,
            } => remote::status(json, waybar, watch)?,
            #[cfg(unix)]
            RemoteCmd::Gc { apply, prefix } => remote_evict::command(apply, &prefix)?,
            RemoteCmd::Ssh { cmd } => remote::ssh(cmd)?,
            RemoteCmd::ToolchainSlots { cmd } => toolchain::slots::remote(cmd)?,
            RemoteCmd::Check(a) => a.run("check")?,
            RemoteCmd::Test(a) => a.run("test")?,
            RemoteCmd::Build(a) => a.run("build")?,
            RemoteCmd::Clippy(a) => a.run("clippy")?,
            RemoteCmd::Use { kind, args } => remote_backend::use_command(&kind, &args)?,
            RemoteCmd::Env { refresh } => remote_backend::env_command(refresh)?,
        },
        Command::Records { args } => remote_hosted::records_command(&args)?,
        Command::Export { .. } => export::command()?,
        Command::History {
            sessions,
            repo,
            max_wall,
            dump,
            top,
        } => {
            let dir = match sessions {
                Some(d) => d,
                None => dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("no home directory"))?
                    .join(".jcode/sessions"),
            };
            let calls = history::extract(&dir)?;
            if let Some(path) = dump {
                history::dump(&calls, &path)?;
            }
            let report = history::Report::build(&calls, repo.as_deref(), max_wall, top);
            print!("{report}");
        }
        Command::Update { action, force } => update::command(&action, force)?,
        Command::Feedback { message, kind } => feedback::command(&message, kind)?,
        Command::Telemetry { action } => telemetry::command(&action)?,
    }
    Ok(())
}

#[cfg(test)]
mod passthrough_tests {
    use super::*;

    #[test]
    fn remote_cargo_keeps_separators_and_inner_platform_arguments() {
        for args in [
            vec![],
            vec!["--", "--host-platform=not-a-worker", "--no-run"],
            vec!["-p", "crate", "--", "--", "--skip", "test"],
            vec!["--help"],
        ] {
            let argv = ["justrust", "remote", "test"]
                .into_iter()
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect();
            let cli = Cli::try_parse_from(remote_cli_args(argv).unwrap()).unwrap();
            let Command::Remote {
                cmd: RemoteCmd::Test(parsed),
            } = cli.command
            else {
                panic!("expected remote test")
            };
            assert_eq!(parsed.args, args);
        }
    }

    #[test]
    fn local_flag_carries_reason() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let (rest, m, w) = take_route_flags(a(&["-p", "x", "--local=offline", "--", "--local"]));
        assert_eq!(m, Some("off"));
        assert_eq!(w.as_deref(), Some("offline"));
        assert_eq!(rest, a(&["-p", "x", "--", "--local"]));
        let (_, m, w) = take_route_flags(a(&["--local"]));
        assert_eq!((m, w), (Some("off"), None));
    }

    #[test]
    fn graph_large_capture_is_explicit_and_excludes_manifests() {
        for (args, expected) in [
            (vec!["justrust", "graph", "capture.json"], false),
            (
                vec!["justrust", "graph", "capture-dir", "--large-capture"],
                true,
            ),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Command::Graph { large_capture, .. } if large_capture == expected)
            );
        }
        for manifest in ["--manifest", "--compiler-manifest"] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--large-capture",
                    manifest,
                    "owner.json"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn graph_cache_call_provenance_is_explicit_and_manifest_exclusive() {
        for (extra, expected, large) in [
            (vec![], false, false),
            (vec!["--cache-call-provenance"], true, false),
            (
                vec!["--cache-call-provenance", "--large-capture"],
                true,
                true,
            ),
        ] {
            let mut args = vec!["justrust", "graph", "captures"];
            args.extend(extra);
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.command, Command::Graph {
                cache_call_provenance, large_capture, ..
            } if cache_call_provenance == expected && large_capture == large));
        }
        for manifest in ["--manifest", "--compiler-manifest"] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--cache-call-provenance",
                    manifest,
                    "owner.json",
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn graph_dispatch_result_provenance_is_explicit_and_manifest_exclusive() {
        for (extra, enabled, cache, large) in [
            (vec![], false, false, false),
            (vec!["--dispatch-result-provenance"], true, false, false),
            (
                vec![
                    "--dispatch-result-provenance",
                    "--cache-call-provenance",
                    "--large-capture",
                ],
                true,
                true,
                true,
            ),
        ] {
            let mut args = vec!["justrust", "graph", "captures"];
            args.extend(extra);
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.command, Command::Graph {
                dispatch_result_provenance, cache_call_provenance, large_capture, ..
            } if dispatch_result_provenance == enabled && cache_call_provenance == cache && large_capture == large));
        }
        for manifest in ["--manifest", "--compiler-manifest"] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--dispatch-result-provenance",
                    manifest,
                    "owner.json",
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn graph_query_cpu_ownership_is_explicit_and_manifest_exclusive() {
        for (extra, enabled) in [
            (vec![], false),
            (vec!["--query-cpu-ownership"], true),
            (
                vec![
                    "--query-cpu-ownership",
                    "--dispatch-result-provenance",
                    "--cache-call-provenance",
                    "--large-capture",
                ],
                true,
            ),
        ] {
            let mut args = vec!["justrust", "graph", "captures"];
            args.extend(extra);
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Command::Graph { query_cpu_ownership, .. } if query_cpu_ownership == enabled)
            );
        }
        for manifest in ["--manifest", "--compiler-manifest"] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--query-cpu-ownership",
                    manifest,
                    "owner.json"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn graph_observed_task_dag_is_explicit_and_does_not_enable_other_flags() {
        for enabled in [false, true] {
            let mut args = vec!["justrust", "graph", "captures"];
            if enabled {
                args.push("--observed-task-dag");
            }
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Command::Graph { observed_task_dag, query_cpu_ownership: false, dispatch_result_provenance: false, cache_call_provenance: false, .. } if observed_task_dag == enabled)
            );
        }
        assert!(
            Cli::try_parse_from([
                "justrust",
                "graph",
                "captures",
                "--observed-task-dag",
                "--query-cpu-ownership",
                "--dispatch-result-provenance",
                "--cache-call-provenance",
                "--large-capture"
            ])
            .is_ok()
        );
        for manifest in ["--manifest", "--compiler-manifest"] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--observed-task-dag",
                    manifest,
                    "owner.json"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn graph_execution_flow_is_explicit_independent_and_manifest_exclusive() {
        for enabled in [false, true] {
            let mut args = vec!["justrust", "graph", "captures"];
            if enabled {
                args.push("--execution-flow-dag");
            }
            assert!(
                matches!(Cli::try_parse_from(args).unwrap().command, Command::Graph { execution_flow_dag, query_cpu_ownership:false, observed_task_dag:false, cache_call_provenance:false, dispatch_result_provenance:false, .. } if execution_flow_dag == enabled)
            );
        }
        for flag in [
            "--query-cpu-ownership",
            "--observed-task-dag",
            "--cache-call-provenance",
            "--dispatch-result-provenance",
            "--large-capture",
        ] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--execution-flow-dag",
                    flag
                ])
                .is_ok()
            );
        }
        for manifest in ["--manifest", "--compiler-manifest"] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--execution-flow-dag",
                    manifest,
                    "owner.json"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn graph_latch_readiness_is_explicit_independent_and_manifest_exclusive() {
        for enabled in [false, true] {
            let mut args = vec!["justrust", "graph", "captures"];
            if enabled {
                args.push("--latch-readiness-dag");
            }
            assert!(matches!(Cli::try_parse_from(args).unwrap().command,
                Command::Graph { latch_readiness_dag, execution_flow_dag:false,
                    query_cpu_ownership:false, observed_task_dag:false,
                    cache_call_provenance:false, dispatch_result_provenance:false, .. }
                    if latch_readiness_dag == enabled));
        }
        for flag in [
            "--execution-flow-dag",
            "--query-cpu-ownership",
            "--observed-task-dag",
            "--cache-call-provenance",
            "--dispatch-result-provenance",
            "--large-capture",
        ] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--latch-readiness-dag",
                    flag
                ])
                .is_ok()
            );
        }
        for manifest in ["--manifest", "--compiler-manifest"] {
            assert!(
                Cli::try_parse_from([
                    "justrust",
                    "graph",
                    "captures",
                    "--latch-readiness-dag",
                    manifest,
                    "owner.json"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn jr_install_defaults_to_vendored_stage2() {
        let cli = Cli::try_parse_from(["justrust", "toolchain", "jr-install"]).unwrap();
        let Command::Toolchain {
            cmd: Some(ToolchainCmd::JrInstall { sysroot, .. }),
        } = cli.command
        else {
            panic!("expected jr-install command");
        };
        assert_eq!(sysroot, "~/justrust/toolchain/rustc/build/host/stage2");
    }

    #[test]
    fn jr_install_help_requires_owned_formatters() {
        let error = Cli::try_parse_from(["justrust", "toolchain", "jr-install", "--help"])
            .err()
            .expect("help must return the display-help result");
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        let help = error.to_string();
        assert!(help.contains("rustfmt,cargo-fmt"));
        assert!(help.contains("formatters must come from the owned sysroot"));
        assert!(!help.contains("take cargo and rustfmt from"));
    }

    #[test]
    fn jr_install_preserves_explicit_sysroot() {
        let cli = Cli::try_parse_from([
            "justrust",
            "toolchain",
            "jr-install",
            "/custom/rustc/stage2",
        ])
        .unwrap();
        let Command::Toolchain {
            cmd: Some(ToolchainCmd::JrInstall { sysroot, .. }),
        } = cli.command
        else {
            panic!("expected jr-install command");
        };
        assert_eq!(sysroot, "/custom/rustc/stage2");
    }

    fn split(args: &[&str]) -> Option<(&'static str, Vec<String>)> {
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        passthrough_split(&argv)
            .map(|(s, r)| (s, r.into_iter().map(|a| a.into_string().unwrap()).collect()))
    }

    #[test]
    fn cargo_shim_routes_agent_and_selfdev_builds() {
        assert!(cargo_shim_routes(true, false, false, None));
        // Self-dev builds launched by the daemon do not have a session ID.
        assert!(cargo_shim_routes(false, true, false, None));
        // Unrelated editor and interactive Cargo commands retain their behavior.
        assert!(!cargo_shim_routes(false, false, false, None));
        assert!(cargo_shim_routes(false, false, false, Some("1")));
        assert!(!cargo_shim_routes(true, false, false, Some("off")));
        assert!(!cargo_shim_routes(false, true, false, Some("off")));
        // Nested Cargo must never recursively submit another hosted build.
        assert!(!cargo_shim_routes(true, false, true, None));
        assert!(!cargo_shim_routes(false, true, true, None));
        assert!(!cargo_shim_routes(true, true, true, Some("1")));
    }

    #[test]
    fn daemon_answer_skips_routing_here_because_its_build_routes_itself() {
        let calls = std::cell::RefCell::new(Vec::new());
        let args = [OsString::from("check")];
        let code = route_then_accelerate(
            &args,
            |full| {
                assert_eq!(full, args);
                calls.borrow_mut().push("route");
            },
            |_| {
                calls.borrow_mut().push("daemon");
                Some(23)
            },
            |_| calls.borrow_mut().push("shadow"),
        );
        assert_eq!(code, Some(23));
        assert_eq!(*calls.borrow(), ["daemon"]);
    }

    #[test]
    fn without_a_daemon_the_build_routes_then_shadows_with_its_arguments() {
        let calls = std::cell::RefCell::new(Vec::new());
        let args: Vec<OsString> = ["test", "--lib", "--", "fps_counter"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let code = route_then_accelerate(
            &args,
            |full| {
                assert_eq!(full, args);
                calls.borrow_mut().push("route");
            },
            |full| {
                assert_eq!(full, args);
                calls.borrow_mut().push("daemon");
                None
            },
            |full| {
                assert_eq!(full, args);
                calls.borrow_mut().push("shadow");
            },
        );
        assert_eq!(code, None);
        assert_eq!(*calls.borrow(), ["daemon", "route", "shadow"]);
    }

    #[test]
    fn leading_double_dash_reaches_cargo() {
        let (sub, rest) = split(&["justrust", "test", "--", "--skip", "x"]).unwrap();
        assert_eq!(sub, "test");
        assert_eq!(rest, ["--", "--skip", "x"]);
        let (_, rest) = split(&["justrust", "test", "--lib", "--", "--nocapture"]).unwrap();
        assert_eq!(rest, ["--lib", "--", "--nocapture"]);
    }

    #[test]
    fn other_subcommands_go_to_clap() {
        assert!(split(&["justrust", "show"]).is_none());
        assert!(split(&["justrust"]).is_none());
        assert_eq!(
            split(&["justrust", "check", "--help"]).unwrap().1,
            ["--help"]
        );
    }
}
