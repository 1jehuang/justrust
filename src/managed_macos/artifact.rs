//! Verify both pieces of the result before publishing a new, private file.

use super::{Artifact, MAX_ARTIFACT, TARGET, sha256};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::prelude::*;
use serde::Deserialize;
use std::io::Write;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Download {
    schema: u8,
    id: String,
    sha256: String,
    size: usize,
    content_base64: String,
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

// Reject a bad destination before spending quota, including dangling symlinks.
// This is not the no-clobber guarantee: that is enforced at publication time.
pub(crate) fn check_destination(path: &Path) -> Result<()> {
    ensure!(
        path.file_name().is_some() && parent(path).is_dir(),
        "--out must name a new file in an existing directory"
    );
    match path.symlink_metadata() {
        Ok(_) => bail!("--out already exists, refusing to overwrite"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("cannot inspect --out"),
    }
}

pub(super) fn install(
    download: Download,
    id: &str,
    expected: &Artifact,
    path: &Path,
) -> Result<()> {
    ensure!(
        download.schema == 1
            && download.id == id
            && download.size == expected.size
            && (1..=MAX_ARTIFACT).contains(&download.size)
            && download.sha256 == expected.sha256
            && download.content_base64.len() == download.size.div_ceil(3) * 4,
        "managed Mac artifact metadata mismatch"
    );
    let data = BASE64_STANDARD
        .decode(download.content_base64)
        .map_err(|_| anyhow!("invalid managed Mac artifact encoding"))?;
    ensure!(
        data.len() == expected.size && sha256(&data) == expected.sha256,
        "managed Mac artifact size or SHA-256 mismatch"
    );
    crate::remote_artifacts::check_darwin(&data, TARGET)
        .context("expected an Apple Silicon macOS Mach-O executable")?;

    publish(&data, path)
}

pub(crate) fn publish(data: &[u8], path: &Path) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(parent(path))
        .map_err(|_| anyhow!("cannot stage artifact in --out directory"))?;
    file.write_all(data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .map_err(|_| anyhow!("cannot publish artifact to --out without overwriting"))?;
    Ok(())
}
