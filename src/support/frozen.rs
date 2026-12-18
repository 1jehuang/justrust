//! Pin a support watch's tracked working bytes once. Each attempt starts from
//! a fresh copy, not a checkout or the possibly modified previous attempt.

use crate::managed_macos::snapshot;
use crate::remote_sync::{JustrustIgnore, MAX_FILE};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tempfile::TempDir;

const MAX_FILES: usize = 8192;
const MAX_BYTES: usize = 64 << 20;
const MAX_IGNORE: usize = 1 << 20;
const LABEL: &str = "support snapshot";

pub(super) struct Frozen {
    pub(super) paths: Vec<String>,
    pub(super) bytes: usize,
    pub(super) sha256: String,
    files: Vec<Pinned>,
}

struct Pinned {
    path: String,
    mode: u32,
    data: Vec<u8>,
}

impl Frozen {
    pub(super) fn capture(root: &Path, key: Option<&str>) -> Result<Self> {
        let listing = snapshot::tracked(root, "support snapshots")?;
        // The local exclusion policy applies even when not in the index. Never
        // follow a link or silently include everything on a policy read error.
        let mut rules = String::new();
        if let Some(file) = snapshot::ignore_file(root)? {
            file.take(MAX_IGNORE as u64 + 1)
                .read_to_string(&mut rules)
                .context("read .justrustignore as UTF-8")?;
            ensure!(rules.len() <= MAX_IGNORE, ".justrustignore exceeds 1 MiB");
        }
        let ignore = JustrustIgnore::parse(&rules);
        let mut files = Vec::new();
        let mut bytes = 0;
        snapshot::visit(
            root,
            &listing,
            LABEL,
            |path| !ignore.matches(Path::new(path)),
            |path, mode, file| {
                ensure!(
                    files.len() < MAX_FILES,
                    "support snapshot exceeds {MAX_FILES} files"
                );
                // Do not preview or pin files the hosted mirror would omit.
                let data = snapshot::read_checked(
                    file,
                    path,
                    key,
                    (MAX_BYTES - bytes).min(MAX_FILE as usize),
                    "support snapshot exceeds 8 MiB per file or 64 MiB total",
                    LABEL,
                )?;
                ensure!(
                    path != ".justrustignore" || data == rules.as_bytes(),
                    ".justrustignore changed during capture, retry"
                );
                bytes += data.len();
                files.push(Pinned {
                    path: path.to_owned(),
                    mode,
                    data,
                });
                Ok(())
            },
        )?;
        snapshot::check_paths(files.iter().map(|f| f.path.as_str()).collect(), LABEL)?;
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));

        // Frame each field unambiguously and independently of host word size.
        let mut digest = Sha256::new();
        digest.update(b"justrust-support-v1\0");
        for file in &files {
            digest.update((file.path.len() as u64).to_le_bytes());
            digest.update(file.path.as_bytes());
            digest.update(file.mode.to_le_bytes());
            digest.update((file.data.len() as u64).to_le_bytes());
            digest.update(&file.data);
        }
        Ok(Self {
            paths: files.iter().map(|file| file.path.clone()).collect(),
            bytes,
            sha256: format!("{:x}", digest.finalize()),
            files,
        })
    }

    pub(super) fn materialize(&self) -> Result<TempDir> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("justrust-support-");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let dir = builder.tempdir()?;
        // Only the private, validated relative paths can create files. Neither
        // the original checkout nor the caller's preview list is consulted.
        for file in &self.files {
            let path = dir.path().join(&file.path);
            fs::create_dir_all(path.parent().context("missing input parent")?)?;
            let mut out = File::create_new(path)?;
            out.write_all(&file.data)?;
            #[cfg(unix)]
            out.set_permissions(fs::Permissions::from_mode(file.mode))?;
        }
        Ok(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const KEY: &str = "synthetic-support-key";

    fn git(root: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.current_dir(root).env_clear();
        for name in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let status = cmd
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ALLOW_PROTOCOL", "")
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn project() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]").unwrap();
        fs::write(root.join("Cargo.lock"), "").unwrap();
        fs::write(root.join("src/lib.rs"), "staged").unwrap();
        git(root, &["init", "-q", "--template="]);
        git(root, &["add", "-f", "."]);
        dir
    }

    #[test]
    fn fresh_copies_pin_working_bytes_across_edits() {
        let project = project();
        let root = project.path();
        let current = b"edited\0\xfe";
        fs::write(root.join("src/lib.rs"), current).unwrap();
        fs::write(root.join("untracked"), KEY).unwrap();
        let frozen = Frozen::capture(root, Some(KEY)).unwrap();
        assert_eq!(frozen.paths, ["Cargo.lock", "Cargo.toml", "src/lib.rs"]);
        assert_eq!(frozen.bytes, "[package]".len() + current.len());
        assert_eq!(frozen.sha256.len(), 64);
        assert_eq!(frozen.sha256, Frozen::capture(root, None).unwrap().sha256);
        fs::write(root.join("src/lib.rs"), "changed").unwrap();
        assert_ne!(frozen.sha256, Frozen::capture(root, None).unwrap().sha256);
        drop(project);

        let first = frozen.materialize().unwrap();
        fs::write(first.path().join("src/lib.rs"), "modified by build").unwrap();
        fs::write(first.path().join("generated"), "stale").unwrap();
        let second = frozen.materialize().unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(fs::read(second.path().join("src/lib.rs")).unwrap(), current);
        for name in [".git", "generated", "untracked"] {
            assert!(!second.path().join(name).exists());
        }
    }

    #[test]
    fn tracked_and_untracked_ignore_rules_apply_before_reading() {
        let dir = project();
        let root = dir.path();
        fs::create_dir(root.join("private")).unwrap();
        for name in ["private/secret", "src/debug.tmp", ".env", "identity.pem"] {
            fs::write(root.join(name), KEY).unwrap();
        }
        git(root, &["add", "-f", "."]);
        let policy = root.join(".justrustignore");
        fs::write(&policy, "/private/\n*.tmp\n").unwrap();
        let capture = || Frozen::capture(root, Some(KEY));
        let frozen = capture().unwrap();
        assert_eq!(frozen.paths, ["Cargo.lock", "Cargo.toml", "src/lib.rs"]);
        fs::write(root.join("private/secret"), "changed").unwrap();
        assert_eq!(frozen.sha256, capture().unwrap().sha256);
        git(root, &["add", "-f", ".justrustignore"]);
        assert_eq!(
            capture().unwrap().paths,
            [".justrustignore", "Cargo.lock", "Cargo.toml", "src/lib.rs"]
        );
        fs::write(&policy, "/private/\n*.tmp\nCargo.lock\n").unwrap();
        assert!(capture().is_err());
    }

    #[test]
    fn credentials_missing_lock_and_oversize_inputs_fail_closed() {
        let dir = project();
        let root = dir.path();
        let source = root.join("src/lib.rs");
        let capture = || Frozen::capture(root, Some(KEY));
        for data in [KEY, "-----BEGIN OPENSSH PRIVATE KEY-----"] {
            fs::write(&source, data).unwrap();
            let error = capture().err().unwrap().to_string();
            assert!(error.contains("credential") && !error.contains(data));
        }
        File::create(&source)
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        assert!(capture().err().unwrap().to_string().contains("8 MiB"));
        fs::write(&source, "ok").unwrap();
        fs::write(root.join(KEY), "ok").unwrap();
        git(root, &["add", "-f", KEY]);
        let error = capture().err().unwrap().to_string();
        assert!(error.contains("credential") && !error.contains(KEY));
        fs::remove_file(root.join(KEY)).unwrap();
        let policy = root.join(".justrustignore");
        fs::write(&policy, [0xff]).unwrap();
        assert!(capture().is_err());
        File::create(&policy)
            .unwrap()
            .set_len(MAX_IGNORE as u64 + 1)
            .unwrap();
        assert!(capture().is_err());
        fs::remove_file(&policy).unwrap();
        fs::remove_file(root.join("Cargo.lock")).unwrap();
        assert!(capture().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn private_materialization_preserves_mode_and_digest_covers_rename() {
        let dir = project();
        let root = dir.path();
        let source = root.join("src/lib.rs");
        let capture = || Frozen::capture(root, None).unwrap();
        let original = capture();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o751)).unwrap();
        let executable = capture();
        assert_ne!(original.sha256, executable.sha256);
        let copy = executable.materialize().unwrap();
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(copy.path()), 0o700);
        assert_eq!(mode(&copy.path().join("src/lib.rs")), 0o751);
        git(root, &["mv", "src/lib.rs", "src/renamed.rs"]);
        assert_ne!(executable.sha256, capture().sha256);
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_supply_inputs_or_policy() {
        use std::os::unix::fs::symlink;
        let dir = project();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("lib.rs");
        fs::write(&secret, KEY).unwrap();
        fs::remove_dir_all(root.join("src")).unwrap();
        symlink(outside.path(), root.join("src")).unwrap();
        let capture = || Frozen::capture(root, Some(KEY));
        assert_eq!(capture().unwrap().paths, ["Cargo.lock", "Cargo.toml"]);
        let policy = root.join(".justrustignore");
        symlink(&secret, &policy).unwrap();
        assert!(capture().is_err());
        fs::remove_file(&policy).unwrap();
        fs::hard_link(&secret, &policy).unwrap();
        assert!(capture().is_err());
    }
}
