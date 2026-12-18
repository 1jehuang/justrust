//! Explicit Linux-first builds. A Mac sees only the last-link package or the
//! selected executables, never a Cargo workspace. Xcode is a different job and
//! requires review of a bounded source snapshot. No operation falls back.
#[cfg(test)]
mod tests;
mod transport;

use crate::{
    macos_link::{self, PrepareScope},
    managed_macos::{check_destination, publish},
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use transport::{Job, execute};

const ARM: &str = "aarch64-apple-darwin";
const INTEL: &str = "x86_64-apple-darwin";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Destination {
    Hosted,
    Local,
    Ssh(String),
}

impl Destination {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "hosted" => Ok(Self::Hosted),
            "local" => Ok(Self::Local),
            _ => {
                let dest = value
                    .strip_prefix("ssh:")
                    .context("expected hosted, local or ssh:[user@]host")?;
                let valid = |s: &str| {
                    (1..=253).contains(&s.len())
                        && !s.starts_with(['-', '.'])
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                };
                let (user, host) = dest
                    .split_once('@')
                    .map_or((None, dest), |(u, h)| (Some(u), h));
                ensure!(
                    valid(host)
                        && user.is_none_or(|u| valid(u)
                            && !u.eq_ignore_ascii_case("root")
                            && u != "0")
                        && !host
                            .trim_end_matches('.')
                            .to_ascii_lowercase()
                            .ends_with(".jcode.sh"),
                    "expected a non-root, customer-owned ssh:[user@]host, not SSH options, a URI or a hosted relay"
                );
                Ok(Self::Ssh(dest.to_owned()))
            }
        }
    }
}

#[derive(Args)]
struct Route {
    /// Finishing Mac only: hosted (default), local (this Mac) or ssh:[user@]host.
    #[arg(long)]
    mac: Option<String>,
}

impl Route {
    fn destination(&self) -> Result<Destination> {
        ensure!(
            !crate::support::active() && std::env::var_os(crate::route::ON_AGENT).is_none(),
            "Mac finishing is unavailable in support sessions and nested builds"
        );
        let value = self
            .mac
            .as_deref()
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("JUSTRUST_MACOS_FINISH"))
            .unwrap_or_else(|| "hosted".into());
        let dest = Destination::parse(value.to_str().context("non-UTF-8 finishing destination")?)?;
        ensure!(
            dest != Destination::Local || cfg!(target_os = "macos"),
            "--mac local requires this machine to be a Mac"
        );
        Ok(dest)
    }
}

#[derive(Args, Default, Serialize)]
struct Actions {
    /// Apply and strictly verify a new ad hoc signature (not for distribution).
    #[arg(long)]
    ad_hoc: bool,
    /// Strictly verify the existing signature with codesign.
    #[arg(long)]
    verify: bool,
    /// Require spctl --assess --type execute to accept this image before running or publishing.
    #[arg(long)]
    gatekeeper: bool,
    /// Execute this trusted application with no arguments in an empty directory.
    #[arg(long)]
    run: bool,
}

impl Actions {
    fn needed(&self) -> bool {
        self.ad_hoc || self.verify || self.gatekeeper || self.run
    }
}

#[derive(Args)]
pub(crate) struct Build {
    #[command(flatten)]
    prepare: macos_link::Prepare,
    #[command(flatten)]
    route: Route,
    #[command(flatten)]
    actions: Actions,
    /// New file for the verified executable. No overwrites.
    #[arg(long)]
    out: PathBuf,
}

#[derive(Args)]
pub(crate) struct Native {
    #[command(flatten)]
    route: Route,
    #[command(flatten)]
    actions: Actions,
    #[arg(long, default_value=ARM)]
    target: String,
    #[arg(long)]
    input: PathBuf,
    /// SHA-256 of the exact trusted image, not an object package.
    #[arg(long)]
    sha256: String,
    /// Sign with the Developer ID configured on your own Mac. No remote credentials.
    #[arg(long, value_name="IDENTIFIER", conflicts_with_all=["ad_hoc", "run"])]
    developer_id: Option<String>,
    /// New executable destination, required for signing.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct Test {
    #[command(flatten)]
    route: Route,
    #[arg(long, default_value=ARM)]
    target: String,
    #[arg(short, long)]
    package: Option<String>,
    #[arg(long)]
    lib: bool,
    #[arg(long)]
    bin: Option<String>,
    #[arg(long)]
    test: Option<String>,
    #[arg(short = 'F', long)]
    features: Vec<String>,
    #[arg(long)]
    no_default_features: bool,
    #[arg(long)]
    locked: bool,
    #[arg(long)]
    release: bool,
    /// Optional libtest name substring, not additional command arguments.
    #[arg(long)]
    filter: Option<String>,
}

#[derive(Clone, Copy, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Check {
    All,
    Metal,
    Enclave,
    Sandbox,
}

#[derive(Args)]
pub(crate) struct Probe {
    #[command(flatten)]
    route: Route,
    #[arg(value_enum, default_value = "all")]
    check: Check,
}

#[derive(Args)]
pub(crate) struct Xcode {
    #[command(flatten)]
    route: Route,
    /// One tracked .xcodeproj in the current directory.
    #[arg(long)]
    project: String,
    #[arg(long)]
    scheme: String,
    /// Run the scheme's XCTest action instead of just building.
    #[arg(long)]
    test: bool,
    /// Preview the exact list and digest offline. Upload nothing.
    #[arg(long, conflicts_with = "sha256")]
    dry_run: bool,
    /// Required approved gzip digest printed by --dry-run.
    #[arg(long, required_unless_present = "dry_run")]
    sha256: Option<String>,
    /// Return a thin executable with this name from Release products.
    #[arg(long, requires = "out")]
    product: Option<String>,
    #[arg(long, requires = "product")]
    out: Option<PathBuf>,
    #[arg(long, default_value=ARM)]
    target: String,
}

fn hash(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn target_cpu(target: &str) -> Result<&'static str> {
    match target {
        ARM => Ok("arm64"),
        INTEL => Ok("x86_64"),
        _ => bail!("expected an Apple Silicon or Intel macOS target"),
    }
}

fn label(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with(['-', '.', ' '])
        && !name.ends_with(' ')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "_-. ".contains(c))
}

fn save(out: &Path, target: &str, data: &[u8]) -> Result<()> {
    crate::remote_artifacts::check_darwin(data, target)?;
    publish(data, out)?;
    println!("{}  {}", hash(data), out.display());
    Ok(())
}

pub(crate) fn build(p: Build) -> Result<()> {
    let dest = p.route.destination()?;
    check_destination(&p.out)?;
    let scope = PrepareScope::current()?;
    let target = &p.prepare.target;
    let args = p.prepare.hybrid_args()?;
    let result = crate::remote_build::run_remote(macos_link::ARG, &args, true)?
        .map_err(|e| anyhow::anyhow!("hosted Linux compilation failed: {}", e.0))?;
    ensure!(
        result.code == 0 && !result.cancelled,
        "Linux build failed ({}), no Mac requested",
        result.code
    );
    scope.verify()?;
    let data = macos_link::read(&macos_link::job_dir(&result.run_id)?.join(macos_link::FILE))?;
    let app = macos_link::linked(&data, target, &result.run_id)?;
    if let Some(bytes) = app
        && !p.actions.needed()
    {
        eprintln!("justrust: compiled and linked on hosted Linux, no Mac used");
        return save(&p.out, target, bytes);
    }
    let link = app.is_none();
    let returning = link || p.actions.ad_hoc;
    eprintln!(
        "justrust: compiled on hosted Linux, sending only {} to the selected Mac",
        if link {
            "the final SDK link package"
        } else {
            "the linked image"
        }
    );
    let image = execute(
        &dest,
        Some(&scope),
        target,
        Job::Image {
            link,
            actions: &p.actions,
            developer_id: None,
        },
        &[app.unwrap_or(&data)],
        returning,
    )?;
    scope.verify()?;
    save(
        &p.out,
        target,
        if returning {
            &image
        } else {
            app.context("missing linked executable")?
        },
    )
}

pub(crate) fn native(p: Native) -> Result<()> {
    let dest = p.route.destination()?;
    target_cpu(&p.target)?;
    let signing = p.actions.ad_hoc || p.developer_id.is_some();
    ensure!(
        signing || p.actions.needed(),
        "request a signing, verification, assessment or execution action"
    );
    ensure!(
        p.out.is_some() == signing,
        "use --out only and always when signing"
    );
    if let Some(id) = &p.developer_id {
        ensure!(
            dest != Destination::Hosted,
            "Developer ID signing requires your own Mac and its configured signing identity"
        );
        ensure!(
            label(id) && id.is_ascii() && !id.contains([' ', '_']),
            "invalid signing identifier"
        );
    }
    if let Some(out) = p.out.as_deref() {
        check_destination(out)?;
    }
    ensure!(
        p.input.symlink_metadata()?.is_file(),
        "expected a regular file"
    );
    let data = macos_link::read(&p.input)?;
    ensure!(hash(&data) == p.sha256, "executable SHA-256 mismatch");
    crate::remote_artifacts::check_darwin(&data, &p.target)?;
    let result = execute(
        &dest,
        None,
        &p.target,
        Job::Image {
            link: false,
            actions: &p.actions,
            developer_id: p.developer_id.as_deref(),
        },
        &[&data],
        signing,
    )?;
    if let Some(out) = &p.out {
        save(out, &p.target, &result)?;
    }
    Ok(())
}

pub(crate) fn test(p: Test) -> Result<()> {
    let dest = p.route.destination()?;
    target_cpu(&p.target)?;
    let mut args = vec![format!("--target={}", p.target), "--no-run".into()];
    for (flag, name) in [("package", p.package), ("bin", p.bin), ("test", p.test)] {
        if let Some(name) = name {
            ensure!(label(&name), "expected one {flag} name");
            args.push(format!("--{flag}={name}"));
        }
    }
    for (flag, on) in [
        ("lib", p.lib),
        ("locked", p.locked),
        ("release", p.release),
        ("no-default-features", p.no_default_features),
    ] {
        if on {
            args.push(format!("--{flag}"));
        }
    }
    args.extend(p.features.iter().map(|f| format!("--features={f}")));
    if let Some(filter) = &p.filter {
        ensure!(
            (1..=256).contains(&filter.len())
                && !filter.starts_with('-')
                && !filter.chars().any(char::is_control),
            "expected a test name, not options"
        );
    }
    let scope = PrepareScope::current()?;
    let tests = crate::remote_build::mac_tests(&args, &scope)?;
    let inputs: Vec<_> = tests.iter().map(Vec::as_slice).collect();
    execute(
        &dest,
        Some(&scope),
        &p.target,
        Job::Tests {
            filter: p.filter.as_deref(),
        },
        &inputs,
        false,
    )?;
    Ok(())
}

pub(crate) fn probe(p: Probe) -> Result<()> {
    let dest = p.route.destination()?;
    execute(
        &dest,
        None,
        ARM,
        Job::Probe { check: p.check },
        &[
            include_bytes!("darwin_native/probe.sh"),
            include_bytes!("darwin_native/probe.m"),
        ],
        false,
    )?;
    Ok(())
}

pub(crate) fn xcode(p: Xcode) -> Result<()> {
    target_cpu(&p.target)?;
    ensure!(
        label(&p.scheme) && p.product.as_deref().is_none_or(label),
        "expected one Xcode scheme and optional product basename"
    );
    if let Some(out) = &p.out {
        check_destination(out)?;
    }
    let secret = crate::remote_hosted::setting("JCODE_API_KEY");
    let snapshot =
        crate::managed_macos::snapshot::xcode(Path::new("."), &p.project, secret.as_deref())?;
    if p.dry_run {
        for path in &snapshot.paths {
            println!("{path}");
        }
        println!(
            "{} files, {} bytes JSON, {} bytes gzip, sha256 {}",
            snapshot.paths.len(),
            snapshot.expanded,
            snapshot.gzip.len(),
            snapshot.sha256
        );
        return Ok(());
    }
    ensure!(
        p.sha256.as_deref() == Some(&snapshot.sha256),
        "Xcode snapshot SHA-256 mismatch, review --dry-run again"
    );
    let dest = p.route.destination()?;
    let image = execute(
        &dest,
        None,
        &p.target,
        Job::Xcode {
            project: &p.project,
            scheme: &p.scheme,
            product: p.product.as_deref(),
            test: p.test,
        },
        &[&snapshot.gzip],
        p.out.is_some(),
    )?;
    if let Some(out) = &p.out {
        save(out, &p.target, &image)?;
    }
    Ok(())
}
