//! Explicit managed macOS jobs. No Cargo passthrough, platform selection,
//! local execution, SSH, or use of the customer's remote-host configuration.

mod api;
mod artifact;
pub(crate) use artifact::{check_destination, publish};
pub(crate) mod snapshot;
#[cfg(test)]
mod tests;

use anyhow::{Result, anyhow, ensure};
use base64::prelude::*;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use api::{Action, Client};

const TARGET: &str = "aarch64-apple-darwin";
const MAX_ARTIFACT: usize = 3 << 20;

#[derive(Subcommand)]
pub(super) enum Command {
    /// Check the tracked working tree with --locked on a managed Mac.
    Check(Selection),
    /// Run tests with --locked on a managed Mac.
    Test(Selection),
    /// Build one release binary with --locked on a managed Mac.
    Build {
        #[command(flatten)]
        selection: Selection,
        /// Cargo binary target name.
        #[arg(long, value_name = "NAME")]
        bin: String,
        /// New local file for the verified executable. Never run or overwrite it.
        #[arg(
            long,
            value_name = "PATH",
            required_unless_present = "detach",
            conflicts_with = "detach"
        )]
        out: Option<PathBuf>,
    },
    /// Read an existing job on this account without advancing it.
    Status { id: String },
    /// Request cancellation of an existing job on this account.
    Cancel { id: String },
    /// Resume polling a job, or fetch an already completed build.
    Wait {
        id: String,
        /// New local file for a successful build's verified executable.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
    },
}

#[derive(Args)]
pub(super) struct Selection {
    /// Select one Cargo package by name.
    #[arg(short, long, value_name = "NAME")]
    package: Option<String>,
    /// Enable up to 32 distinct feature names (comma separated or repeated).
    #[arg(long, value_delimiter = ',', value_name = "A,B")]
    features: Vec<String>,
    /// List included paths, size and SHA-256 offline. Do not submit a job.
    #[arg(long, conflicts_with = "detach")]
    dry_run: bool,
    /// Submit and return the job ID without waiting. Use `macos wait` later.
    #[arg(long)]
    detach: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Operation {
    Check,
    Test,
    Build,
}

#[derive(Serialize)]
struct Submission<'a> {
    schema: u8,
    id: &'a str,
    operation: Operation,
    package: Option<&'a str>,
    bin: Option<&'a str>,
    features: &'a [String],
    source_sha256: &'a str,
    source_base64: String,
    policy_sha256: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    sha256: String,
    size: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    schema: u8,
    id: String,
    operation: Operation,
    source_sha256: String,
    state: String,
    // All fields must be present, even when null.
    #[serde(deserialize_with = "Option::deserialize")]
    exit_code: Option<u8>,
    #[serde(deserialize_with = "Option::deserialize")]
    log: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    artifact: Option<Artifact>,
    #[serde(deserialize_with = "Option::deserialize")]
    message: Option<String>,
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn unsafe_character(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn fresh_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| anyhow!("secure randomness unavailable"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Selection {
    fn validate(&self, bin: Option<&str>) -> Result<()> {
        ensure!(
            self.package.as_deref().is_none_or(valid_name)
                && bin.is_none_or(valid_name)
                && self.features.iter().all(|s| valid_name(s)),
            "package, binary and feature names must match [A-Za-z0-9_][A-Za-z0-9_-]{{0,63}}"
        );
        ensure!(
            self.features.len() <= 32
                && self.features.iter().collect::<HashSet<_>>().len() == self.features.len(),
            "provide at most 32 unique feature names"
        );
        Ok(())
    }
}

impl Job {
    fn validate(&self, id: &str, expected: Option<(Operation, &str)>) -> Result<()> {
        ensure!(
            self.schema == 1
                && self.id == id
                && lower_hex(&self.source_sha256, 64)
                && expected
                    .is_none_or(|(op, sha)| self.operation == op && self.source_sha256 == sha),
            "managed Mac job identity or source digest mismatch"
        );
        let valid = match self.state.as_str() {
            "queued" | "provisioning" | "running" | "cleaning" => {
                self.exit_code.is_none() && self.log.is_none() && self.artifact.is_none()
            }
            "succeeded" => {
                self.exit_code == Some(0)
                    && self.artifact.is_some() == (self.operation == Operation::Build)
            }
            "failed" => self.exit_code.is_some_and(|n| n != 0) && self.artifact.is_none(),
            "cancelled" => self.exit_code == Some(130) && self.artifact.is_none(),
            _ => false,
        };
        ensure!(
            valid
                && self.log.as_ref().is_none_or(|s| s.len() <= 65536)
                && self.message.as_ref().is_none_or(|s| s.len() <= 4096)
                && self.artifact.as_ref().is_none_or(|a| {
                    lower_hex(&a.sha256, 64) && (1..=MAX_ARTIFACT).contains(&a.size)
                }),
            "invalid managed Mac job result"
        );
        Ok(())
    }

    fn report(&self, api: &Client, out: Option<&Path>) -> Result<i32> {
        eprintln!("justrust: macos job {} {}", self.id, self.state);
        if let Some(message) = &self.message {
            eprintln!("justrust: {}", api.safe_text(message));
        }
        if let Some(log) = &self.log {
            std::io::stdout()
                .lock()
                .write_all(api.safe_text(log).as_bytes())?;
        }
        if let Some(artifact) = &self.artifact {
            if let Some(path) = out {
                let download = api.download(&self.id)?;
                artifact::install(download, &self.id, artifact, path)?;
                eprintln!(
                    "justrust: saved verified {TARGET} executable ({} bytes, sha256 {})",
                    artifact.size, artifact.sha256
                );
            } else {
                eprintln!(
                    "justrust: download with `justrust macos wait {} --out PATH`",
                    self.id
                );
            }
        }
        Ok(i32::from(self.exit_code.unwrap_or(0)))
    }
}

pub(super) fn run(cmd: Command) -> Result<i32> {
    match cmd {
        Command::Check(selection) => submit(Operation::Check, selection, None, None),
        Command::Test(selection) => submit(Operation::Test, selection, None, None),
        Command::Build {
            selection,
            bin,
            out,
        } => submit(Operation::Build, selection, Some(&bin), out.as_deref()),
        Command::Wait { id, out } => recover(&id, Action::Poll, out.as_deref()),
        Command::Status { id } => recover(&id, Action::Status, None),
        Command::Cancel { id } => recover(&id, Action::Cancel, None),
    }
}

fn submit(
    operation: Operation,
    selection: Selection,
    bin: Option<&str>,
    out: Option<&Path>,
) -> Result<i32> {
    selection.validate(bin)?;
    if let Some(out) = out {
        artifact::check_destination(out)?;
    }
    let root = Path::new(".");
    if selection.dry_run {
        let secret = crate::remote_hosted::setting("JCODE_API_KEY");
        let snapshot = snapshot::capture(root, secret.as_deref())?;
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
        return Ok(0);
    }

    let api = Client::from_env()?;
    // Authenticate and verify the managed job policy before reading source.
    let policy = api.preflight()?;
    let source = snapshot::capture(root, Some(api.key()))?;
    let id = fresh_id()?;
    let request = Submission {
        schema: 1,
        id: &id,
        operation,
        package: selection.package.as_deref(),
        bin,
        features: &selection.features,
        source_sha256: &source.sha256,
        source_base64: BASE64_STANDARD.encode(&source.gzip),
        policy_sha256: &policy,
    };
    eprintln!("justrust: macos job {id}");
    eprintln!(
        "justrust: submitting {} files (sha256 {}) for one hosted build under account policy {policy}",
        source.paths.len(),
        source.sha256
    );
    let output = if operation == Operation::Build {
        " --out PATH"
    } else {
        ""
    };
    eprintln!(
        "justrust: recover with `justrust macos wait {id}{output}` or cancel with `justrust macos cancel {id}`"
    );
    let job = api.submit(&request)?;
    job.validate(&id, Some((operation, &source.sha256)))?;
    if selection.detach {
        job.report(&api, None)
    } else {
        wait(&api, job, out)
    }
}

fn recover(id: &str, action: Action, out: Option<&Path>) -> Result<i32> {
    ensure!(lower_hex(id, 32), "job ID must be 32 lowercase hex digits");
    if let Some(out) = out {
        artifact::check_destination(out)?;
    }
    let api = Client::from_env()?;
    let job = api.job(id, action)?;
    job.validate(id, None)?;
    if matches!(action, Action::Poll) {
        ensure!(
            out.is_none() || job.operation == Operation::Build,
            "--out requires a build job"
        );
        wait(&api, job, out)
    } else {
        job.report(&api, None)
    }
}

fn wait(api: &Client, mut job: Job, out: Option<&Path>) -> Result<i32> {
    let mut changed = true;
    while job.exit_code.is_none() {
        if changed {
            job.report(api, None)?;
        }
        api.pause(Duration::from_secs(2))?;
        let next = api.job(&job.id, Action::Poll)?;
        next.validate(&job.id, Some((job.operation, &job.source_sha256)))?;
        changed = job.state != next.state;
        job = next;
    }
    job.report(api, out)
}
