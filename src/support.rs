//! Customer-authorized hosted testing. No control-plane lookup on behalf of
//! an unenrolled directory. Operator input is a pause bit or a one-use retry
//! of an invocation already present in the foreground customer's process.
mod api;
mod approval;
mod build;
mod frozen;
#[cfg(test)]
mod tests;

use self::api::Client;
use self::approval::{Approval, Project};
use self::build::{Invocation, Outcome};
use self::frozen::Frozen;
use crate::{remote_backend, remote_hosted, route};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// For one hour let support turn hosted testing on or pause it in this
    /// directory. Eligible JustRust commands sync this project to your hosted
    /// Linux worker, use normal quota and report the run ID and verdict.
    Start {
        /// Output target to use when omitted. Never enables native Mac workers.
        #[arg(long)]
        target: Target,
    },
    /// Preview the tracked files, size and digest for a watch. Offline, no upload.
    Preview,
    /// Run the specified command on a frozen tracked snapshot. Stay open after
    /// failure for up to an hour for support to retry it on your hosted Linux
    /// worker. Each attempt uses normal quota. No other builds are affected.
    #[command(
        after_help = "Example: justrust support watch --target aarch64-apple-darwin --retries 2 -- build --release"
    )]
    Watch {
        #[arg(long)]
        target: Target,
        /// Maximum additional attempts. Stop early on success, Ctrl+C or 'support stop'.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=5))]
        retries: u8,
        /// Approved build, check, clippy or test command after --. Adds --locked.
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<String>,
    },
    /// Approve one locked compile-only attempt of a retained Linux build and
    /// wait for one-use retries. No checkout needed. Uses normal hosted quota.
    Replay {
        id: String,
        #[arg(long,value_parser=clap::value_parser!(u8).range(1..=5))]
        retries: u8,
    },
    /// Show the approval for this directory, time remaining and retry count.
    Status,
    /// Remove this directory's approval immediately, even when offline.
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub(crate) enum Target {
    #[serde(rename = "aarch64-apple-darwin")]
    #[value(name = "aarch64-apple-darwin")]
    Apple,
    #[serde(rename = "x86_64-apple-darwin")]
    #[value(name = "x86_64-apple-darwin")]
    Intel,
    #[serde(rename = "x86_64-unknown-linux-gnu")]
    #[value(name = "x86_64-unknown-linux-gnu")]
    Linux,
    #[serde(rename = "wasm32-unknown-unknown")]
    #[value(name = "wasm32-unknown-unknown")]
    Wasm,
}

impl Target {
    fn name(self) -> &'static str {
        match self {
            Self::Apple => "aarch64-apple-darwin",
            Self::Intel => "x86_64-apple-darwin",
            Self::Linux => "x86_64-unknown-linux-gnu",
            Self::Wasm => crate::remote_artifacts::WASM,
        }
    }
}

fn now() -> u64 {
    crate::paths::now() as u64
}

// Per-process pin in the foreground CLI and its private, non-watching sync
// daemon. No key, authorization data or case ID is passed to a build script.
struct Binding {
    scope: String,
    approval: Option<(Project, Approval)>,
}
static BOUND: OnceLock<Binding> = OnceLock::new();

pub(crate) fn pin() -> Option<&'static str> {
    BOUND.get().map(|b| b.scope.as_str())
}

pub(crate) fn active() -> bool {
    BOUND.get().is_some()
}

pub(crate) fn watching() -> bool {
    BOUND
        .get()
        .and_then(|b| b.approval.as_ref())
        .is_some_and(|(_, a)| a.retries > 0)
}

pub(crate) fn verify_credentials(c: &remote_hosted::Creds) -> Result<()> {
    if let Some(required) = pin() {
        ensure!(
            c.dashboard_cache_scope().as_deref() == Some(required),
            "support login or endpoint changed"
        );
    }
    Ok(())
}

fn hosted() -> Result<()> {
    ensure!(
        [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_TARGET"
        ]
        .iter()
        .all(|k| std::env::var_os(k).is_none_or(|v| v.is_empty())),
        "unset CARGO_TARGET_DIR, CARGO_BUILD_TARGET_DIR and CARGO_BUILD_TARGET for support"
    );
    ensure!(
        remote_backend::load() == Some(remote_backend::Backend::Hosted)
            && crate::hosted_worker::platform()? == "linux"
            && route::mode() != route::Mode::Off,
        "support requires the hosted backend, use 'justrust remote use hosted' and remove local overrides"
    );
    Ok(())
}

pub(crate) fn verify_transport() -> Result<()> {
    if let Some(b) = BOUND.get() {
        hosted()?;
        remote_hosted::creds()?; // verifies the exact pin
        if let Some((project, approval)) = &b.approval {
            ensure!(
                project.read()?.as_ref() == Some(approval),
                "support stopped or expired"
            );
        }
    }
    Ok(())
}

pub(crate) fn bind_daemon() -> Result<()> {
    let scope = Client::current()?.scope;
    ensure!(
        BOUND
            .set(Binding {
                scope,
                approval: None
            })
            .is_ok(),
        "already bound"
    );
    verify_transport()
}

fn bind(project: &Project, a: &Approval) -> Result<()> {
    ensure!(
        BOUND
            .set(Binding {
                scope: a.scope.clone(),
                approval: Some((project.clone(), a.clone()))
            })
            .is_ok(),
        "already bound"
    );
    verify_transport()
}

fn show(a: &Approval) {
    let mode = if a.retries > 0 {
        "foreground watch"
    } else {
        "directory routing"
    };
    eprintln!(
        "justrust support: {mode}, hosted Linux -> {}, {}s remaining. Stop: justrust support stop",
        a.target.name(),
        a.expires_at.saturating_sub(now())
    );
    eprintln!("Support ID: {}", a.id);
}

fn start(project: &Project, client: &Client, target: Target, retries: u8) -> Result<Approval> {
    ensure!(
        project.read()?.is_none(),
        "this directory is already enrolled, use 'justrust support status' or 'justrust support stop'"
    );
    let a = client.start(target, retries)?;
    if let Err(e) = project.save(&a) {
        let _ = client.stop(&a);
        return Err(e);
    }
    show(&a);
    eprintln!(
        "Normal hosted quota applies. Support receives the run ID, command kind, client version, exit code and result category, not a copy of your files or logs."
    );
    Ok(a)
}

fn stop(project: &Project, expected: Option<&Approval>) -> Result<()> {
    if let Some(a) = project.remove(expected)? {
        eprintln!("justrust support: stopped locally. An already submitted build may finish.");
        if Client::current().and_then(|c| c.stop(&a)).is_err() {
            eprintln!(
                "justrust support: service confirmation unavailable. The remote approval expires automatically and cannot start a build by itself."
            );
        }
    } else if expected.is_none() {
        eprintln!("justrust support: no active approval here");
    }
    Ok(())
}

pub(crate) fn run(cmd: Command) -> Result<i32> {
    match cmd {
        Command::Preview => {
            let files = Frozen::capture(&std::env::current_dir()?, None)?;
            for path in &files.paths {
                println!("{path}");
            }
            println!(
                "{} tracked files, {} bytes, SHA-256 {}",
                files.paths.len(),
                files.bytes,
                files.sha256
            );
            println!("Watch only. Review files for secrets before starting. No upload.");
        }
        Command::Status | Command::Stop => {
            let Some(project) = Project::current(false)? else {
                eprintln!("justrust support: no active approval here");
                return Ok(0);
            };
            if matches!(cmd, Command::Stop) {
                stop(&project, None)?;
            } else if let Some(a) = project.read()? {
                show(&a);
                if let Some(s) = Client::current()?.status(&a, None)? {
                    eprintln!(
                        "{}, retries claimed {}/{}, pending {}",
                        if s.enabled { "enabled" } else { "paused" },
                        s.claimed,
                        a.retries,
                        s.requested - s.claimed
                    );
                } else {
                    project.remove(Some(&a))?;
                    eprintln!("justrust support: closed");
                }
            } else {
                eprintln!("justrust support: no active approval here");
            }
        }
        Command::Replay { id, retries } => {
            ensure!(
                foreground(),
                "support requires a direct foreground invocation"
            );
            hosted()?;
            let replay = crate::replay::Replay::load(&id)?;
            ensure!(
                replay.linux(),
                "support replay requires a hosted Linux build"
            );
            let cmd = Invocation::replay(replay.command()?)?;
            replay.bind()?;
            let client = Client::current()?;
            let project = Project::for_replay()?;
            eprintln!(
                "Watching private build {id}, locked compile only. At most {} hosted attempts. No access to other builds.",
                retries + 1
            );
            let a = start(&project, &client, cmd.target(), retries)?;
            return run_watch(&project, &client, &a, &cmd, || replay.materialize());
        }
        Command::Start { .. } | Command::Watch { .. } => {
            crate::platform_config::apply_defaults()?;
            ensure!(
                foreground(),
                "support requires a direct foreground invocation"
            );
            hosted()?;
            let client = Client::current()?;
            let project = Project::current(true)?.context("missing project")?;
            match cmd {
                Command::Start { target } => {
                    start(&project, &client, target, 0)?;
                    eprintln!(
                        "Only direct JustRust builds in this directory participate. Standard hosted sync includes non-ignored untracked files. Use --local=<reason> for an explicit local request."
                    );
                }
                Command::Watch {
                    target,
                    retries,
                    command,
                } => {
                    let cmd = Invocation::new(command, target, true)?;
                    let files = Frozen::capture(&project.root, Some(client.key()))?;
                    eprintln!(
                        "Watching {} tracked files, {} bytes, SHA-256 {}. At most {} hosted attempts. Output files stay in the disposable copy.",
                        files.paths.len(),
                        files.bytes,
                        files.sha256,
                        retries + 1
                    );
                    let a = start(&project, &client, target, retries)?;
                    return run_watch(&project, &client, &a, &cmd, || {
                        let dir = files.materialize()?;
                        let cwd = dir.path().to_owned();
                        Ok((dir, cwd))
                    });
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(0)
}

pub(crate) fn foreground() -> bool {
    [
        route::ON_AGENT,
        "JUSTRUST_RUN_DIR",
        "JUSTRUST_RUN_ID_OVERRIDE",
    ]
    .iter()
    .all(|k| std::env::var_os(k).is_none())
        && !crate::buildd::is_guess()
}

pub(crate) fn route(args: &[OsString]) -> Result<Option<i32>> {
    if !matches!(
        args.first().and_then(|s| s.to_str()),
        Some("build" | "check" | "test" | "clippy")
    ) || !foreground()
        || route::mode() == route::Mode::Off
    {
        return Ok(None);
    }
    let Some(project) = Project::current(false)? else {
        return Ok(None);
    };
    let Some(a) = project.read()? else {
        return Ok(None);
    };
    if a.retries != 0 {
        return Ok(None);
    } // a watch never takes over other commands
    let args = args
        .iter()
        .map(|a| {
            a.to_str()
                .map(str::to_owned)
                .context("support requires UTF-8 arguments")
        })
        .collect::<Result<Vec<_>>>()?;
    if crate::remote_artifacts::build_target(&args)
        .is_some_and(|t| !t.is_empty() && t != a.target.name())
    {
        return Ok(None); // explicitly requested a different target
    }
    let client = Client::current()?;
    let Some(state) = client.status(&a, None)? else {
        project.remove(Some(&a))?;
        bail!("session closed, normal routing restored for the next invocation");
    };
    ensure!(
        state.enabled,
        "session paused, use 'justrust support stop' to resume normal routing"
    );
    let cmd = Invocation::new(args, a.target, false)?;
    bind(&project, &a)?;
    show(&a);
    let result = cmd.execute();
    if let Err(e) = client.report(&a, None, cmd.label(), &result) {
        eprintln!("justrust support: could not report verdict: {e}");
    }
    Ok(Some(result.exit))
}

fn run_watch(
    project: &Project,
    client: &Client,
    a: &Approval,
    cmd: &Invocation,
    restore: impl Fn() -> Result<(tempfile::TempDir, std::path::PathBuf)>,
) -> Result<i32> {
    let result =
        crate::remote_build::with_watch_interrupts(|| watch(project, client, a, cmd, restore));
    if let Err(e) = stop(project, Some(a)) {
        eprintln!("justrust support: cleanup failed: {e}");
    }
    result
}

fn watch(
    project: &Project,
    client: &Client,
    a: &Approval,
    cmd: &Invocation,
    restore: impl Fn() -> Result<(tempfile::TempDir, std::path::PathBuf)>,
) -> Result<i32> {
    let deadline = Instant::now() + Duration::from_secs(3600);
    bind(project, a)?;
    let mut attempt = 0;
    loop {
        let (input, cwd) = restore()?;
        let state = client.status(a, None)?.context("watch closed")?;
        if let Some(code) = crate::remote_build::interrupt_code() {
            return Ok(code);
        }
        ensure!(
            state.enabled && state.claimed == attempt && Instant::now() < deadline,
            "watch paused or expired"
        );
        verify_transport()?;
        eprintln!(
            "justrust support: attempt {}/{} ({} on hosted Linux)",
            attempt + 1,
            a.retries + 1,
            cmd.label()
        );
        // This foreground CLI owns its cwd. No Cargo, hooks or local compiler
        // is run to discover roots. Only the disposable tree is mirrored.
        std::env::set_current_dir(cwd)?;
        let result = cmd.execute();
        std::env::set_current_dir(&project.root)?;
        input.close()?;
        if let Err(e) = client.report(a, Some(attempt), cmd.label(), &result) {
            eprintln!("justrust support: verdict not acknowledged, ending watch: {e}");
            return Ok(result.exit);
        }
        if result.exit == 0 || result.category == "cancelled" || attempt == a.retries {
            return Ok(result.exit);
        }
        eprintln!(
            "justrust support: waiting for a retry of this snapshot. Press Ctrl+C to end the watch."
        );
        loop {
            for _ in 0..20 {
                if let Some(code) = crate::remote_build::interrupt_code() {
                    return Ok(code);
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            if let Some(code) = crate::remote_build::interrupt_code() {
                return Ok(code);
            }
            if Instant::now() >= deadline || project.read()?.as_ref() != Some(a) {
                return Ok(result.exit);
            }
            verify_transport()?;
            let Some(s) = client.status(a, Some(attempt))? else {
                return Ok(result.exit);
            };
            if let Some(next) = s.claim {
                attempt = next;
                break;
            }
        }
    }
}
