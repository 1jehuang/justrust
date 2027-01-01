//! The service can toggle an existing approval, never create one on disk. Keep
//! it out of the checkout. Selecting a different login cannot inherit it.
use super::{Target, now};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Approval {
    pub id: String,
    pub target: Target,
    pub retries: u8,
    pub expires_at: u64,
    pub scope: String,
}

pub(super) fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[derive(Clone)]
pub(super) struct Project {
    pub root: PathBuf,
    file: PathBuf,
}

impl Project {
    pub fn current(create: bool) -> Result<Option<Self>> {
        Self::open(create, true)
    }

    pub fn for_replay() -> Result<Self> {
        Self::open(true, false)?.context("missing support scope")
    }

    fn open(create: bool, checkout: bool) -> Result<Option<Self>> {
        let dir = crate::paths::home()?.join("support");
        if !create && !dir.try_exists()? {
            return Ok(None);
        }
        let root = std::env::current_dir()?.canonicalize()?;
        if create {
            ensure!(
                dir.is_absolute() && (!checkout || !dir.starts_with(&root)),
                "keep JUSTRUST_HOME outside the project at an absolute path"
            );
            ensure!(
                !checkout || root.join("Cargo.toml").is_file(),
                "run from the self-contained project root with Cargo.toml"
            );
            fs::create_dir_all(&dir)?;
        }
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "invalid support directory"
        );
        if create {
            ensure!(
                !checkout || !dir.canonicalize()?.starts_with(&root),
                "keep JustRust state outside the project"
            );
            crate::sys::set_mode(&dir, 0o700)?;
        }
        Self::at(&dir, root).map(Some)
    }

    pub(super) fn at(dir: &Path, root: PathBuf) -> Result<Self> {
        let mut hash = Sha256::new();
        hash.update(root.as_os_str().as_encoded_bytes());
        let (device, inode) = crate::sys::file_id(&fs::metadata(&root)?);
        if cfg!(unix) {
            hash.update(device.to_le_bytes());
        }
        hash.update(inode.to_le_bytes());
        let file = dir.join(format!("{:x}.json", hash.finalize()));
        Ok(Self { root, file })
    }

    fn lock(&self) -> Result<fs::File> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.file.with_extension("lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn read(&self) -> Result<Option<Approval>> {
        let meta = match fs::symlink_metadata(&self.file) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            meta.is_file() && meta.len() <= 1024,
            "invalid support approval"
        );
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            // SAFETY: geteuid takes no arguments.
            ensure!(
                meta.uid() == unsafe { libc::geteuid() }
                    && meta.mode() & 0o077 == 0
                    && meta.nlink() == 1,
                "support approval is not private"
            );
        }
        let mut data = Vec::new();
        options
            .open(&self.file)?
            .take(1025)
            .read_to_end(&mut data)?;
        let a: Approval = serde_json::from_slice(&data)
            .context("invalid approval, run `justrust support stop`")?;
        ensure!(
            hex(&a.id, 32) && hex(&a.scope, 64) && a.retries <= 5,
            "invalid support approval"
        );
        Ok((a.expires_at > now()).then_some(a))
    }

    pub fn save(&self, approval: &Approval) -> Result<()> {
        let _lock = self.lock()?;
        ensure!(
            self.read()?.is_none(),
            "a session exists here, run `justrust support stop` first"
        );
        let mut tmp = tempfile::NamedTempFile::new_in(self.file.parent().unwrap())?;
        tmp.write_all(&serde_json::to_vec(approval)?)?;
        tmp.persist(&self.file)?;
        Ok(())
    }

    /// Revocation is local first, even offline or after logout. A finishing
    /// watch must not remove a newer session that has replaced it.
    pub fn remove(&self, expected: Option<&Approval>) -> Result<Option<Approval>> {
        let _lock = self.lock()?;
        let current = self.read().unwrap_or_default();
        if expected.is_some() && current.as_ref() != expected {
            return Ok(None);
        }
        if let Err(e) = fs::remove_file(&self.file)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(e.into());
        }
        Ok(current)
    }
}
