//! An explicit compile-only job. Ordinary builds never return an unfinished
//! link in place of an executable. Only the selected binary's last rustc
//! invocation differs from a normal cross compile. No user path is sent to ld.
mod bundle;
mod image;
pub(crate) use bundle::read;
pub(crate) use image::linked;
#[cfg(target_os = "linux")]
mod capture;
#[cfg(test)]
mod tests;
#[cfg(target_os = "linux")]
pub(crate) use capture::capture;
#[cfg(test)]
pub(crate) use tests::sample_package;

use anyhow::{Context, Result, bail, ensure};
use bundle::Input;
use clap::{Args, Subcommand};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

pub(crate) const ARG: &str = "__macos-link";
pub(crate) const FILE: &str = "macos.jrlink";
pub(crate) const MAX_BYTES: u64 = bundle::LIMIT as u64;
pub(crate) const CAPTURE: &str = "JUSTRUST_MACOS_LINK_JOB";
const PROFILE_NAME: &str = "jr-macos-link-v1";

pub(crate) fn capturing(args: &[std::ffi::OsString]) -> bool {
    cfg!(target_os = "linux")
        && crate::record::subcommand(args).as_deref() == Some("rustc")
        && args
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a.to_str().and_then(|a| a.strip_prefix("--profile=")) == Some(PROFILE_NAME))
        && std::env::var_os(CAPTURE).is_some()
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Compile once on hosted Linux. Use the selected Mac only for missing SDK imports or requested native actions.
    Build(crate::darwin_native::Build),
    /// Compile tests on hosted Linux and execute just the selected harnesses on the Mac.
    Test(crate::darwin_native::Test),
    /// Sign, verify, assess or execute a trusted existing macOS binary by SHA-256.
    Native(crate::darwin_native::Native),
    /// Run native Apple Silicon Metal, Secure Enclave or Seatbelt checks.
    Probe(crate::darwin_native::Probe),
    /// Preview or build a trusted, digest-approved Xcode project, optionally running XCTest.
    Xcode(crate::darwin_native::Xcode),
    /// Compile one binary on hosted Linux, returning a non-executable link package.
    Prepare(Prepare),
    /// Check the package and show the requested SDK imports without linking.
    Inspect { bundle: PathBuf },
    /// Link a TRUSTED package on your own Mac. Never runs the resulting code.
    Finish {
        bundle: PathBuf,
        /// Destination for the executable. Must not already exist.
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Args)]
pub(crate) struct Prepare {
    #[arg(long, default_value = "aarch64-apple-darwin")]
    pub(crate) target: String,
    #[arg(long)]
    bin: String,
    #[arg(skip)]
    linux_first: bool,
    #[arg(short, long)]
    package: Option<String>,
    #[arg(short = 'F', long)]
    features: Vec<String>,
    #[arg(long)]
    no_default_features: bool,
    #[arg(long)]
    locked: bool,
}

impl Prepare {
    pub(crate) fn hybrid_args(&self) -> Result<Vec<String>> {
        let mut args = self.args()?;
        args.push(LINUX_FIRST.into());
        Ok(args)
    }

    fn args(&self) -> Result<Vec<String>> {
        bundle::arch(&self.target)?;
        ensure!(
            !self.bin.is_empty()
                && self
                    .bin
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "expected a single binary name"
        );
        let mut args = vec![
            format!("--target={}", self.target),
            format!("--bin={}", self.bin),
        ];
        if let Some(p) = &self.package {
            args.push(format!("--package={p}"));
        }
        for f in &self.features {
            args.push(format!("--features={f}"));
        }
        if self.no_default_features {
            args.push("--no-default-features".into());
        }
        if self.locked {
            args.push("--locked".into());
        }
        Ok(args)
    }
}

pub(crate) fn valid_job(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub(crate) fn job_dir(id: &str) -> Result<PathBuf> {
    ensure!(valid_job(id), "invalid macOS link run ID");
    Ok(crate::paths::runs_dir()?.join(id))
}

pub(crate) fn validate(data: &[u8], target: &str, job: &str) -> Result<()> {
    let plan = bundle::decode(data, Some(target), None)?;
    ensure!(plan.job == job, "macOS link bundle from another run");
    Ok(())
}

/// Local only. The digest covers both service endpoints and the account.
/// Never forward it to Cargo, the worker, or the customer's Mac.
#[derive(PartialEq, Eq)]
pub(crate) struct PrepareScope(String);

impl PrepareScope {
    pub(crate) fn digest(&self) -> &str {
        &self.0
    }

    pub(crate) fn current() -> Result<Self> {
        ensure!(
            crate::remote_backend::load() == Some(crate::remote_backend::Backend::Hosted)
                && crate::remote_windows::selected_platform()? == "linux"
                && crate::route::mode() != crate::route::Mode::Off,
            "macos-link requires the hosted Linux backend. Select a finishing Mac separately with --mac when supported"
        );
        Self::for_host(&crate::remote_hosted::creds()?, "linux")
    }

    pub(crate) fn for_host(creds: &crate::remote_hosted::Creds, platform: &str) -> Result<Self> {
        ensure!(platform == "linux", "expected hosted Linux admission");
        Ok(Self(
            creds
                .dashboard_cache_scope()
                .context(crate::remote_hosted::SIGNED_OUT)?,
        ))
    }

    pub(crate) fn verify(&self) -> Result<()> {
        ensure!(
            *self == Self::current()?,
            "hosted account or service changed during macOS link preparation, retry the build"
        );
        Ok(())
    }
}

pub(crate) fn run(command: Command) -> Result<()> {
    match command {
        Command::Build(p) => return crate::darwin_native::build(p),
        Command::Test(p) => return crate::darwin_native::test(p),
        Command::Native(p) => return crate::darwin_native::native(p),
        Command::Probe(p) => return crate::darwin_native::probe(p),
        Command::Xcode(p) => return crate::darwin_native::xcode(p),
        Command::Prepare(p) => {
            let outcome = crate::remote_build::run_remote(ARG, &p.args()?, true)?
                .map_err(|e| anyhow::anyhow!("hosted macOS link preparation failed: {}", e.0))?;
            if outcome.code != 0 {
                std::process::exit(outcome.code);
            }
            let path = job_dir(&outcome.run_id)?.join(FILE);
            ensure!(path.is_file(), "missing macOS link package");
            eprintln!(
                "justrust: compiled for {}. Final SDK link still required on a trusted Mac. Package:",
                p.target
            );
            println!("{}", path.display());
        }
        Command::Inspect { bundle } => {
            let plan = bundle::decode(&bundle::read(&bundle)?, None, None)?;
            println!(
                "{} macOS {} (run {}), not linked",
                plan.target, plan.minimum, plan.job
            );
            for item in plan.inputs {
                match item {
                    Input::Framework(name) => println!("framework: {name}"),
                    Input::Library(name) => println!("library: {name}"),
                    _ => (),
                }
            }
        }
        Command::Finish { bundle, out } => finish(&bundle, &out)?,
    }
    Ok(())
}

pub(crate) const LINUX_FIRST: &str = "--linux-first";

fn request(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Prepare> {
    use clap::Parser;
    #[derive(Parser)]
    struct Request {
        #[command(flatten)]
        prepare: Prepare,
        #[arg(long)]
        linux_first: bool,
    }
    let mut r = Request::try_parse_from(args)?;
    r.prepare.linux_first = r.linux_first;
    Ok(r.prepare)
}

pub(crate) fn verify_run(
    summary: &crate::summary::Summary,
    job: &str,
    cwd: &str,
    args: &[String],
) -> Result<()> {
    ensure!(
        args.first().is_some_and(|a| a == ARG),
        "not a macOS link request"
    );
    let request = request(args.iter().map(Into::into))?;
    // The agent pins an immutable executable snapshot. __artifacts is a
    // separate process with a different executable path. Validate the shape
    // of that one argument but never open, trust or return the recorded path.
    let (_, [linker, _, _]) = summary
        .args
        .split_last_chunk::<3>()
        .context("missing link arguments")?;
    let linker = linker
        .strip_prefix("-Clinker=")
        .context("missing capture linker")?;
    ensure!(
        summary.id == job
            && summary.cwd == cwd
            && summary.exit == 0
            && summary.subcommand == "rustc"
            && linker.starts_with('/')
            && summary.args == compile_args(&request, job, linker)?,
        "link request does not match a successful macOS preparation"
    );
    Ok(())
}

/// The agent supplies the job identity. A fresh link argument makes Cargo
/// regenerate this run's package without rebuilding its dependencies.
fn compile_args(p: &Prepare, id: &str, linker: &str) -> Result<Vec<String>> {
    let mut args = vec!["rustc".to_string()];
    args.extend(p.args()?);
    args.extend([
        format!("--profile={PROFILE_NAME}"),
        format!("--config=profile.{PROFILE_NAME}.inherits=\"release\""),
        format!("--config=profile.{PROFILE_NAME}.debug=false"),
        format!("--config=profile.{PROFILE_NAME}.strip=\"none\""),
        "--".into(),
        format!("-Clinker={linker}"),
        "-Clinker-flavor=ld64.lld".into(),
        if p.linux_first {
            format!("-Clink-arg=--jr-linux-first={id}")
        } else {
            format!("-Clink-arg=--jr-job={id}")
        },
    ]);
    Ok(args)
}

#[cfg(target_os = "linux")]
pub(crate) fn compile() -> Result<()> {
    let p = request(std::env::args_os().skip(1))?;
    let id = std::env::var("JUSTRUST_RUN_ID_OVERRIDE").context("missing link run")?;
    ensure!(
        valid_job(&id) && std::env::var_os(crate::route::ON_AGENT).is_some(),
        "macOS link preparation requires a build agent"
    );
    let exe = std::env::current_exe()?;
    let args = compile_args(&p, &id, exe.to_str().context("invalid agent path")?)?;
    // SAFETY: only the dedicated single-threaded agent child reaches this
    // entry point, before normal CLI initialization or telemetry starts.
    unsafe { std::env::set_var(CAPTURE, id) };
    crate::record::run(
        args.into_iter().map(Into::into).collect(),
        crate::record::Options {
            agent: true,
            ..Default::default()
        },
    );
}

fn xcrun(dir: &Path) -> Process {
    let mut cmd = Process::new("/usr/bin/xcrun");
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TMPDIR", dir)
        .stdin(Stdio::null())
        .args(["--sdk", "macosx"]);
    cmd
}

fn sdk_value(dir: &Path, flag: &str) -> Result<String> {
    let output = xcrun(dir)
        .arg(flag)
        .output()
        .context("finding the local macOS SDK")?;
    ensure!(
        output.status.success(),
        "xcrun {flag} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn finish(input: &Path, out: &Path) -> Result<()> {
    ensure!(
        cfg!(target_os = "macos"),
        "macos-link finish needs your Mac with Xcode Command Line Tools"
    );
    ensure!(
        !crate::nolocal::disabled(),
        "local builds disabled, refusing local SDK link"
    );
    ensure!(!out.try_exists()?, "refusing to replace {}", out.display());
    let out = std::path::absolute(out)?;
    let parent = out.parent().context("invalid output path")?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let temp = builder.prefix(".jr-link-").tempdir_in(parent)?;
    let dir = temp.path();
    let plan = bundle::decode(&bundle::read(input)?, None, Some(dir))?;
    let sdk = sdk_value(dir, "--show-sdk-path")?;
    let version = sdk_value(dir, "--show-sdk-version")?;
    ensure!(
        Path::new(&sdk).is_absolute() && Path::new(&sdk).is_dir() && bundle::version(&version),
        "invalid local macOS SDK"
    );
    let mut linker = xcrun(dir);
    linker.arg("ld");
    link(&mut linker, &plan, &sdk, &version)?;
    let result = dir.join("output");
    crate::remote_artifacts::check_darwin(&bundle::read(&result)?, &plan.target)?;
    fs::hard_link(result, &out)
        .context("publishing executable without overwriting existing files")?;
    println!(
        "linked {} for {} (not run or distribution-signed)",
        out.display(),
        plan.target
    );
    Ok(())
}

fn link(linker: &mut Process, plan: &bundle::Plan, sdk: &str, version: &str) -> Result<()> {
    let (arch, _) = bundle::arch(&plan.target)?;
    linker.args([
        "-arch",
        arch,
        "-platform_version",
        "macos",
        &plan.minimum,
        version,
        "-syslibroot",
        sdk,
        "-o",
        "output",
    ]);
    if plan.dead_strip {
        linker.arg("-dead_strip");
    }
    for (index, input) in plan.inputs.iter().enumerate() {
        match input {
            Input::Object(_) => linker.arg(format!("{index}.o")),
            Input::Archive(_) => linker.arg(format!("{index}.a")),
            Input::Framework(name) => linker.args(["-framework", name]),
            Input::Library(name) => linker.arg(format!("-l{name}")),
        };
    }
    let status = linker.status()?;
    if !status.success() {
        bail!("macOS final link failed: {status}");
    }
    Ok(())
}
