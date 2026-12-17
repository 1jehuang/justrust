//! Exactly one data file on the normal authenticated artifact channel. No
//! executable mode, remote paths, cache bases, or fallback to a profile scan.
use super::{artifact_command_response, build_target, start_request};
use crate::macos_link::{FILE, MAX_BYTES, job_dir, validate, verify_run};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

// Older agents expecting an ordinary JSON artifact request must fail closed.
pub(super) const PREFIX: &str = "JR-MACOS-LINK/1\n";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    job: String,
    cwd: String,
    args: Vec<String>,
}

impl Request {
    fn target(&self) -> Result<&str> {
        build_target(&self.args).context("missing link target")
    }
}

pub(super) fn serve(request: &str, out: impl Write) -> Result<()> {
    let req: Request = serde_json::from_str(request)?;
    let dir = job_dir(&req.job)?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "invalid link run directory"
    );
    let summary = serde_json::from_slice(&fs::read(dir.join("summary.json"))?)?;
    verify_run(&summary, &req.job, &req.cwd, &req.args)?;
    let path = dir.join(FILE);
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_BYTES,
        "invalid link package"
    );
    let data = crate::macos_link::read(&path)?;
    validate(&data, req.target()?, &req.job)?;
    send(&data, out)
}

fn send(data: &[u8], mut out: impl Write) -> Result<()> {
    out.write_all(&(data.len() as u64).to_le_bytes())?;
    zstd::stream::copy_encode(data, out, 3)?;
    Ok(())
}

fn receive(mut input: impl Read, dir: &Path, req: &Request) -> Result<tempfile::NamedTempFile> {
    let mut size = [0; 8];
    input.read_exact(&mut size)?;
    let size = u64::from_le_bytes(size);
    ensure!(
        (44..=MAX_BYTES).contains(&size),
        "invalid macOS package size"
    );
    let mut decoder = zstd::Decoder::new(input.take(MAX_BYTES + (4 << 20)))?;
    decoder.window_log_max(25)?;
    let mut data = Vec::new();
    decoder.take(size + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == size, "wrong macOS package length");
    validate(&data, req.target()?, &req.job)?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "invalid local link run directory"
    );
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&data)?;
    Ok(file)
}

pub(crate) fn fetch_macos_link(args: &[String], job: &str) -> Result<()> {
    use crate::remote_backend::Backend;
    ensure!(
        crate::remote_backend::load() == Some(Backend::Hosted)
            && crate::remote_windows::selected_platform()? == "linux",
        "hosted Linux backend changed"
    );
    let dir = job_dir(job)?;
    let target = Backend::Hosted.ensure_ready()?;
    let req = Request {
        job: job.into(),
        cwd: format!(
            "{}{}",
            crate::remote_daemon::active_prefix(),
            std::env::current_dir()?.display()
        ),
        args: args.to_vec(),
    };
    let mut child = start_request(&target, PREFIX, &req)?;
    let (response, status, err) =
        artifact_command_response(&mut child, |r| receive(r, &dir, &req))?;
    ensure!(
        status.success(),
        "link package transfer failed ({status}): {}",
        String::from_utf8_lossy(&err).trim()
    );
    response?.persist_noclobber(dir.join(FILE))?;
    Ok(())
}
