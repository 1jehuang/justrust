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
    fn validate(&self, data: &[u8]) -> Result<()> {
        let target = build_target(&self.args).context("missing link target")?;
        if self
            .args
            .iter()
            .any(|a| a == crate::macos_link::LINUX_FIRST)
        {
            crate::macos_link::linked(data, target, &self.job)?;
            Ok(())
        } else {
            validate(data, target, &self.job)
        }
    }
}

pub(super) fn serve(request: &str, out: impl Write) -> Result<()> {
    let req: Request = serde_json::from_str(request)?;
    let dir = job_dir(&req.job)?;
    let summary_path = dir.join("summary.json");
    ensure!(
        dir.symlink_metadata()?.is_dir() && summary_path.symlink_metadata()?.is_file(),
        "invalid link run directory or summary"
    );
    let summary = serde_json::from_slice(&fs::read(summary_path)?)?;
    verify_run(&summary, &req.job, &req.cwd, &req.args)?;
    let path = dir.join(FILE);
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_BYTES,
        "invalid link package"
    );
    let data = crate::macos_link::read(&path)?;
    req.validate(&data)?;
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
    req.validate(&data)?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "invalid local link run directory"
    );
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&data)?;
    Ok(file)
}

pub(crate) fn fetch_macos_link(
    args: &[String],
    job: &str,
    cwd: String,
    scope: &crate::macos_link::PrepareScope,
) -> Result<()> {
    use crate::remote_backend::Backend;
    scope.verify()?;
    let dir = job_dir(job)?;
    let target = Backend::Hosted.ensure_ready()?;
    scope.verify()?;
    let req = Request {
        job: job.into(),
        cwd,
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
    let file = response?;
    scope.verify()?;
    file.persist_noclobber(dir.join(FILE))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request {
            job: "run-123".into(),
            cwd: "/work".into(),
            args: vec![
                crate::macos_link::ARG.into(),
                "--target=aarch64-apple-darwin".into(),
                "--bin=app".into(),
            ],
        }
    }

    #[test]
    fn private_package_is_not_published_until_transport_success() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dir = dir.path();
        let req = request();
        let data = crate::macos_link::sample_package(&req.job);
        let mut wire = Vec::new();
        send(&data, &mut wire)?;
        let received = receive(&wire[..], dir, &req)?;
        let path = dir.join(FILE);
        assert!(!path.exists());
        received.persist_noclobber(&path)?;
        assert_eq!(fs::read(&path)?, data);
        #[cfg(unix)]
        assert_eq!(crate::sys::mode(&path.metadata()?, &path) & 0o777, 0o600);
        fs::write(&path, b"existing")?;
        assert!(
            receive(&wire[..], dir, &req)?
                .persist_noclobber(&path)
                .is_err()
        );
        assert_eq!(fs::read(path)?, b"existing");
        Ok(())
    }

    #[test]
    fn transfer_rejects_wrong_run_sizes_corruption_and_truncation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut req = request();
        let mut data = crate::macos_link::sample_package(&req.job);
        let mut wire = Vec::new();
        send(&data, &mut wire)?;
        for len in [0, 7, 8, wire.len() - 1] {
            assert!(receive(&wire[..len], dir.path(), &req).is_err());
        }
        for size in [
            0,
            data.len() as u64 - 1,
            data.len() as u64 + 1,
            MAX_BYTES + 1,
            u64::MAX,
        ] {
            let mut bad = wire.clone();
            bad[..8].copy_from_slice(&size.to_le_bytes());
            assert!(receive(&bad[..], dir.path(), &req).is_err());
        }
        data[25] ^= 1;
        let mut damaged = Vec::new();
        send(&data, &mut damaged)?;
        assert!(receive(&damaged[..], dir.path(), &req).is_err());
        req.job = "run-456".into();
        assert!(receive(&wire[..], dir.path(), &req).is_err());
        req.job = "../other".into();
        assert!(serve(&serde_json::to_string(&req)?, Vec::new()).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        #[cfg(unix)]
        {
            let link = dir.path().join("redirect");
            std::os::unix::fs::symlink(dir.path(), &link)?;
            assert!(receive(&wire[..], &link, &request()).is_err());
        }
        Ok(())
    }
}
