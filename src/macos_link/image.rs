//! A Linux-first result is either a normal JRLINK package or a sealed, already
//! linked executable. The latter must never be mistaken for a manual package,
//! passed to ld, or published as executable before checking run and platform.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"JRMACHO\x01";

#[cfg(target_os = "linux")]
pub(super) fn save(job: &str, target: &str, app: &std::path::Path) -> Result<()> {
    use std::io::Write;
    let bytes = super::read(app)?;
    crate::remote_artifacts::check_darwin(&bytes, target)?;
    let mut file = crate::sys::create_private(&super::job_dir(job)?.join(super::FILE))?;
    let mut digest = Sha256::new();
    let len = u8::try_from(job.len())?;
    ensure!(
        bytes.len() + job.len() + 41 <= super::bundle::LIMIT,
        "linked image too large"
    );
    for part in [&MAGIC[..], &[len], job.as_bytes(), &bytes] {
        digest.update(part);
        file.write_all(part)?;
    }
    file.write_all(&digest.finalize())?;
    Ok(())
}

pub(crate) fn linked<'a>(data: &'a [u8], target: &str, job: &str) -> Result<Option<&'a [u8]>> {
    if !data.starts_with(MAGIC) {
        super::validate(data, target, job)?;
        return Ok(None);
    }
    ensure!(
        (42..=super::bundle::LIMIT).contains(&data.len()),
        "invalid macOS result length"
    );
    let (body, digest) = data.split_at(data.len() - 32);
    ensure!(
        &Sha256::digest(body)[..] == digest,
        "macOS result digest mismatch"
    );
    let (id, app) = body[9..]
        .split_at_checked(usize::from(body[8]))
        .context("truncated macOS result")?;
    ensure!(
        super::valid_job(job) && id == job.as_bytes(),
        "wrong macOS result run"
    );
    crate::remote_artifacts::check_darwin(app, target)?;
    Ok(Some(app))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_results_require_matching_job_checksum_and_real_executable() {
        let id = "job-1";
        let cpu = "aarch64-apple-darwin";
        let mut bytes = crate::macos_link::sample_package(id);
        assert!(linked(&bytes, cpu, id).unwrap().is_none());
        assert!(linked(&bytes, cpu, "other").is_err());
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8] = id.len() as u8;
        bytes[9..9 + id.len()].copy_from_slice(id.as_bytes());
        assert!(
            linked(&bytes, cpu, id)
                .unwrap_err()
                .to_string()
                .contains("digest")
        );
        let len = bytes.len() - 32;
        let digest = Sha256::digest(&bytes[..len]);
        bytes[len..].copy_from_slice(&digest);
        assert!(linked(&bytes, cpu, id).is_err());
        assert!(
            linked(&bytes, cpu, "other")
                .unwrap_err()
                .to_string()
                .contains("run")
        );
        assert!(super::super::validate(&bytes, cpu, id).is_err());
        for i in 0..bytes.len() {
            assert!(linked(&bytes[..i], cpu, id).is_err());
        }
    }
}
