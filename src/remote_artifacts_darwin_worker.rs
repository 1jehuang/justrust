//! A cold default build publishes a tagged `target` by rename. Cargo creating
//! parents for a simultaneous `--target-dir=target/justrust-darwin/<hash>`
//! can briefly leave `target` empty. A rename over it strands the nested mkdir
//! on an unlinked inode (ENOENT). Publish a nonempty parent before starting
//! redirected Cargo, without serializing the builds or retrying user code.
use super::{DarwinOutput, WORKER_FLAG};
use anyhow::{Context, Result};
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, mkdirat, open, openat, renameat_with};
use rustix::io::Errno;
use std::ffi::OsString;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;

const NAMESPACE: &str = "justrust-darwin";
const DIR: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl DarwinOutput {
    pub(crate) fn prepare_worker(cwd: &Path, args: &[OsString]) -> Result<()> {
        // Only the normalized client flag, never a user-supplied output path.
        let args = args.split(|arg| arg == "--").next().unwrap_or_default();
        if args.first().is_none_or(|arg| arg != "build")
            || !args.iter().any(|arg| arg == "--release" || arg == "-r")
        {
            return Ok(());
        }
        let Some(hash) = args.iter().find_map(|arg| {
            arg.to_str()?.strip_prefix(WORKER_FLAG).filter(|key| {
                key.len() == 64
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            })
        }) else {
            return Ok(());
        };
        if let [target] = crate::record::requested_targets(args, None).as_slice()
            && target.to_str().is_some_and(crate::darwin_tools::supported)
        {
            prepare_parent(cwd, hash).context("target/justrust-darwin")?;
        }
        Ok(())
    }
}

fn prepare_parent(cwd: &Path, hash: &str) -> Result<()> {
    let root = cwd.join("target");
    let open_root = || open(&root, DIR, Mode::empty());
    let target = match open_root() {
        Ok(dir) => dir,
        Err(Errno::NOENT) => {
            let stage = tempfile::Builder::new()
                .prefix(".jr-target-")
                .tempdir_in(cwd)?;
            fs::create_dir(stage.path().join(NAMESPACE))?;
            fs::write(
                stage.path().join("CACHEDIR.TAG"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n# JustRust cargo build cache.\n",
            )?;
            match renameat_with(CWD, stage.path(), CWD, &root, RenameFlags::NOREPLACE) {
                Ok(()) => {
                    // The path is gone. Disarm cleanup instead of deleting any
                    // unrelated directory that might later reuse its name.
                    let _ = stage.keep();
                    return Ok(());
                }
                Err(Errno::EXIST) => open_root()?, // Cargo or another redirect won.
                Err(err) => return Err(err.into()),
            }
        }
        Err(err) => return Err(err.into()),
    };
    ensure_namespace(&root, target, hash)
}

fn ensure_namespace(root: &Path, mut target: OwnedFd, hash: &str) -> Result<()> {
    // Existing targets may contain sources. Never retag them or follow links.
    // Only an *empty* preexisting target can still be displaced by Cargo.
    let mut result = mkdirat(&target, NAMESPACE, Mode::RWXU);
    if result == Err(Errno::NOENT) {
        target = open(root, DIR, Mode::empty())?;
        result = mkdirat(&target, NAMESPACE, Mode::RWXU);
    }
    if let Err(err) = result
        && err != Errno::EXIST
    {
        return Err(err.into());
    }
    let parent = openat(&target, NAMESPACE, DIR, Mode::empty())?;
    // Leave the digest leaf to Cargo so it gets its normal cache tag.
    match openat(parent, hash, DIR, Mode::empty()) {
        Ok(_) | Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn request() -> Vec<OsString> {
        vec![
            "build".into(),
            "--release".into(),
            "--target=aarch64-apple-darwin".into(),
            format!("{WORKER_FLAG}{}", "f".repeat(64)).into(),
        ]
    }

    #[test]
    fn cold_redirects_cannot_leave_an_empty_replaceable_parent() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let root = cwd.join("target");
        let cargo = cwd.join("target-stage");
        fs::create_dir(&cargo).unwrap();
        fs::write(cargo.join("CACHEDIR.TAG"), "cargo").unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    DarwinOutput::prepare_worker(cwd, &request()).unwrap();
                });
            }
        });
        assert!(fs::rename(&cargo, &root).is_err());
        assert!(root.join("CACHEDIR.TAG").is_file());
        assert_eq!(fs::read_dir(root.join(NAMESPACE)).unwrap().count(), 0);
        assert_eq!(fs::read_dir(cwd).unwrap().count(), 2);
    }

    #[test]
    fn cargo_rename_during_nested_mkdir_reopens_the_winner_once() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let root = cwd.join("target");
        fs::create_dir(&root).unwrap();
        let stale = open(&root, DIR, Mode::empty()).unwrap();
        let cargo = cwd.join("target-stage");
        fs::create_dir(&cargo).unwrap();
        fs::write(cargo.join("CACHEDIR.TAG"), "original").unwrap();
        fs::rename(cargo, &root).unwrap();
        assert_eq!(mkdirat(&stale, NAMESPACE, Mode::RWXU), Err(Errno::NOENT));
        let hash = "f".repeat(64);
        ensure_namespace(&root, stale, &hash).unwrap();
        let leaf = root.join(NAMESPACE).join(hash);
        fs::create_dir(&leaf).unwrap();
        fs::write(leaf.join("product"), "warm").unwrap();
        DarwinOutput::prepare_worker(cwd, &request()).unwrap();
        assert_eq!(fs::read_to_string(leaf.join("product")).unwrap(), "warm");
        assert_eq!(
            fs::read_to_string(root.join("CACHEDIR.TAG")).unwrap(),
            "original"
        );
    }

    #[test]
    fn refuse_files_and_links_without_retagging_existing_sources() {
        for depth in 1..=3 {
            let temp = tempfile::tempdir().unwrap();
            let cwd = temp.path();
            let outside = cwd.join("elsewhere");
            fs::create_dir(&outside).unwrap();
            let blocked: std::path::PathBuf = ["target", NAMESPACE, &"f".repeat(64)][..depth]
                .iter()
                .collect();
            let blocked = cwd.join(blocked);
            fs::create_dir_all(blocked.parent().unwrap()).unwrap();
            symlink(&outside, &blocked).unwrap();
            assert!(DarwinOutput::prepare_worker(cwd, &request()).is_err());
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
            fs::remove_file(&blocked).unwrap();
            fs::write(&blocked, "source").unwrap();
            assert!(DarwinOutput::prepare_worker(cwd, &request()).is_err());
            assert_eq!(fs::read_to_string(&blocked).unwrap(), "source");
            assert!(!cwd.join("target/CACHEDIR.TAG").exists());
        }
    }

    #[test]
    fn only_prepare_the_generated_darwin_release_namespace() {
        let temp = tempfile::tempdir().unwrap();
        for (index, other) in [
            (0, "check"),
            (1, "--locked"),
            (2, "--target=wasm32-unknown-unknown"),
            (3, "--target-dir=plain"),
            (3, "--target-dir=target/justrust-darwin/../other"),
        ] {
            let mut args = request();
            args[index] = other.into();
            DarwinOutput::prepare_worker(temp.path(), &args).unwrap();
        }
        let mut args = request();
        args.insert(3, "--".into());
        DarwinOutput::prepare_worker(temp.path(), &args).unwrap();
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}
