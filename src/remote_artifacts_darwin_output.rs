//! A caller-selected output directory is local, not a path on the Linux worker.
//! Keep Cargo's build and artifact lookup in the same private cache namespace.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const WORKER_FLAG: &str = "--target-dir=target/justrust-darwin/";

#[cfg(target_os = "linux")]
#[path = "remote_artifacts_darwin_worker.rs"]
mod worker;

/// `target` alone is not enough: some repositories have source fixtures
/// named target. The mirror skips Cargo-tagged trees, and otherwise includes
/// Git-listed paths under target, even force-added files in ignored trees.
fn protected_target(root: &Path, rel: &Path) -> bool {
    let mut target = false;
    for ancestor in rel.ancestors() {
        if ancestor.file_name().is_some_and(|n| n == "target") {
            if root.join(ancestor).join("CACHEDIR.TAG").is_file() {
                return true;
            }
            target = true;
        }
    }
    if !target {
        return false;
    }
    // Include the trailing separator so a `target/` ignore rule also covers
    // the first build, before the directory exists. check-ignore doesn't
    // support literal pathspec magic, so prefix user paths with ./ instead.
    let dir = Path::new(".").join(rel).join("");
    Command::new("git")
        .current_dir(root)
        .args(["check-ignore", "-q", "--"])
        .arg(&dir)
        .output()
        .is_ok_and(|o| o.status.success())
        && Command::new("git")
            .current_dir(root)
            .args(["--literal-pathspecs", "ls-files", "--cached", "-z", "--"])
            .arg(dir)
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout.is_empty())
}

#[derive(Debug)]
pub(crate) struct DarwinOutput {
    root: PathBuf,
    target: String,
}

impl DarwinOutput {
    /// Strip the override *before* routing, admission, or generating wire args.
    /// Do not reinterpret malformed repeated options as a successful build.
    pub(crate) fn take(args: &mut Vec<String>) -> Result<Self> {
        ensure!(
            args.first().is_some_and(|s| s == "build"),
            "expected a build"
        );
        let target = super::build_target(args)
            .filter(|t| crate::darwin_tools::supported(t))
            .context("expected one explicit macOS target")?
            .to_owned();
        let mut output = None;
        let mut release = false;
        let mut iter = args.iter().enumerate().take_while(|(_, a)| *a != "--");
        while let Some((i, arg)) = iter.next() {
            let (value, last) = match arg.as_str() {
                "--target-dir" => {
                    let (j, value) = iter.next().context("missing --target-dir value")?;
                    ensure!(!value.starts_with('-'), "missing --target-dir value");
                    (value.as_str(), j)
                }
                "-r" | "--release" => {
                    release = true;
                    continue;
                }
                _ => {
                    let flag = arg.split('=').next().unwrap_or(arg);
                    ensure!(
                        !matches!(
                            flag,
                            "--profile"
                                | "--config"
                                | "--artifact-dir"
                                | "--out-dir"
                                | "--message-format"
                        ),
                        "{flag} is not supported with hosted macOS --target-dir"
                    );
                    let Some(value) = arg.strip_prefix("--target-dir=") else {
                        continue;
                    };
                    (value, i)
                }
            };
            ensure!(output.is_none(), "multiple --target-dir options");
            ensure!(!value.is_empty(), "empty --target-dir value");
            let root: PathBuf = std::path::absolute(value)?.components().collect();
            ensure!(
                root.file_name().is_some() && !root.components().any(|c| c == Component::ParentDir),
                "use a --target-dir without parent traversal or a filesystem root"
            );
            ensure!(
                !root.is_symlink(),
                "--target-dir must not be a symbolic link"
            );
            // Resolve system aliases (e.g. /tmp on macOS) before comparing
            // with the synced roots, even for a not-yet-created directory.
            let parent = root
                .ancestors()
                .find(|p| p.exists())
                .context("cannot resolve --target-dir")?;
            let mut resolved = parent.canonicalize()?;
            resolved.extend(root.strip_prefix(parent)?.components());
            output = Some((i..=last, resolved));
        }
        ensure!(
            release,
            "hosted macOS --target-dir requires build --release"
        );
        let (range, root) = output.context("missing --target-dir")?;
        let output = Self { root, target };
        output.profile_dir()?;
        args.drain(range);
        Ok(output)
    }

    pub(crate) fn worker_flag(&self) -> String {
        let digest = Sha256::digest(self.root.as_os_str().as_encoded_bytes());
        format!("{WORKER_FLAG}{digest:x}")
    }

    /// Do not upload earlier releases as sources on subsequent builds.
    pub(crate) fn check_roots(&self, roots: &[PathBuf]) -> Result<()> {
        let dir = self.profile_dir()?;
        for root in roots {
            let root = root.canonicalize()?;
            if dir.starts_with(&root) || root.starts_with(&dir) {
                ensure!(
                    self.root
                        .strip_prefix(&root)
                        .is_ok_and(|rel| !rel.as_os_str().is_empty()
                            && (crate::remote_sync::excluded_from_mirror(&root, rel)
                                || protected_target(&root, rel))),
                    "put --target-dir outside the synced projects, in a protected Cargo target/ tree, or exclude it in .justrustignore"
                );
            }
        }
        Ok(())
    }

    /// Validate before admission and again after the build. The caller chooses
    /// the root. No link in the output tree can redirect returned binaries.
    pub(super) fn profile_dir(&self) -> Result<PathBuf> {
        let triple = self.root.join(&self.target);
        let dir = triple.join("release");
        for path in [&self.root, &triple, &dir, &dir.join("examples")] {
            match path.symlink_metadata() {
                Ok(meta) => ensure!(
                    meta.is_dir(),
                    "expected a non-link output directory: {}",
                    path.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
            }
        }
        Ok(dir)
    }

    pub(super) fn check_file(dir: &Path, name: &str) -> Result<()> {
        // A build sends top-level artifacts or examples, not arbitrary paths.
        let path = Path::new(name);
        ensure!(
            super::safe_name(name)
                && matches!(path.parent(), Some(p) if p == Path::new("") || p == Path::new("examples"))
                && !dir.join(name).is_symlink(),
            "invalid redirected macOS artifact {name:?}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const ARM: &str = "aarch64-apple-darwin";

    fn plan(path: &Path) -> Result<DarwinOutput> {
        DarwinOutput::take(&mut vec![
            "build".into(),
            "--release".into(),
            format!("--target={ARM}"),
            format!("--target-dir={}", path.display()),
        ])
    }

    #[test]
    fn release_directory_stays_local_and_worker_namespace_is_stable() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("a private directory").join("builds");
        for target in [ARM, "x86_64-apple-darwin"] {
            let mut args = vec![
                "build".into(),
                "--target-dir".into(),
                root.display().to_string(),
                "-r".into(),
                "--locked".into(),
                "--target".into(),
                target.into(),
                "-p".into(),
                "app".into(),
            ];
            let output = DarwinOutput::take(&mut args).unwrap();
            assert_eq!(
                args,
                ["build", "-r", "--locked", "--target", target, "-p", "app"]
            );
            assert_eq!(
                output.profile_dir().unwrap(),
                root.join(target).join("release")
            );
            let flag = output.worker_flag();
            let hash = flag
                .strip_prefix("--target-dir=target/justrust-darwin/")
                .unwrap();
            assert!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
            fs::create_dir_all(output.profile_dir().unwrap()).unwrap();
            assert_eq!(plan(&root).unwrap().worker_flag(), flag);
            assert_ne!(plan(&base.join("other")).unwrap().worker_flag(), flag);
        }
    }

    #[test]
    fn only_unambiguous_release_builds_are_rewritten() {
        let t = "--target=aarch64-apple-darwin";
        let d = "--target-dir=artifacts";
        for options in [
            vec!["test", "-r", t, d],
            vec!["build", t, d],
            vec!["build", "-r", d],
            vec!["build", "-r", "--target=wasm32-unknown-unknown", d],
            vec!["build", "-r", t, t, d],
            vec!["build", "-r", t, d, d],
            vec!["build", "-r", t, "--target-dir="],
            vec!["build", "-r", t, "--target-dir"],
            vec!["build", "--target-dir", "-r", t],
            vec!["build", "-r", t, "--", d],
            vec!["build", "-r", t, d, "--config", "other.toml"],
            vec!["build", "-r", t, d, "--profile=dev"],
            vec!["build", "-r", t, d, "--message-format=json"],
            vec!["build", "-r", t, d, "--artifact-dir=out"],
        ] {
            let mut args: Vec<String> = options.iter().map(|s| s.to_string()).collect();
            assert!(DarwinOutput::take(&mut args).is_err(), "{options:?}");
            assert_eq!(args, options);
        }
    }

    #[test]
    fn accept_cargo_output_but_not_a_target_source_fixture() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{args:?}: {result:?}");
        };
        git(&["init", "-q"]);
        fs::write(repo.join(".gitignore"), "/target/\n/other/\n").unwrap();
        let roots = std::slice::from_ref(&repo);
        let output = plan(&repo.join("target")).unwrap();
        output.check_roots(roots).unwrap();
        let nested = plan(&repo.join("target/customer builds")).unwrap();
        nested.check_roots(roots).unwrap();
        let dir = nested.profile_dir().unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("app"), "binary").unwrap();
        nested.check_roots(roots).unwrap();
        let scan = crate::remote_sync::scan(&repo).unwrap();
        assert!(
            !scan
                .files
                .contains_key(dir.join("app").strip_prefix(&repo).unwrap())
        );
        assert!(
            plan(&repo.join("other"))
                .unwrap()
                .check_roots(roots)
                .is_err()
        );
        git(&["add", "-f", "--", "target"]);
        assert!(output.check_roots(roots).is_err());
        assert!(nested.check_roots(roots).is_err());
        let fixture = repo.join("tests/target");
        fs::create_dir_all(&fixture).unwrap();
        fs::write(fixture.join("Cargo.toml"), "source").unwrap();
        let source = plan(&fixture).unwrap();
        assert!(source.check_roots(roots).is_err());
        let cache = repo.join("member/target");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("CACHEDIR.TAG"), "cache").unwrap();
        plan(&cache.join("out"))
            .unwrap()
            .check_roots(roots)
            .unwrap();
    }

    #[test]
    fn redirected_artifacts_are_not_project_sources() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("project");
        fs::create_dir(&repo).unwrap();
        let roots = std::slice::from_ref(&repo);
        let out = plan(&repo.join("my-builds")).unwrap();
        assert!(out.check_roots(roots).is_err());
        fs::write(repo.join(".justrustignore"), "/my-builds/\n").unwrap();
        out.check_roots(roots).unwrap();
        assert!(plan(&repo).unwrap().check_roots(roots).is_err());
        plan(&temp.path().join("separate"))
            .unwrap()
            .check_roots(roots)
            .unwrap();
        let dir = out.profile_dir().unwrap();
        fs::create_dir_all(&dir).unwrap();
        assert!(
            out.check_roots(&[repo.join("my-builds").join(ARM)])
                .is_err()
        );
        assert!(out.check_roots(std::slice::from_ref(&dir)).is_err());
        for name in ["app", "examples/app"] {
            DarwinOutput::check_file(&dir, name).unwrap();
        }
        for name in ["", "/external", "../app", "dir/app", "examples/../app"] {
            assert!(DarwinOutput::check_file(&dir, name).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn reject_linked_destination_before_and_after_submission() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("output");
        symlink(temp.path(), &root).unwrap();
        assert!(plan(&root).is_err());
        assert!(plan(&root.join("")).is_err());
        fs::remove_file(&root).unwrap();
        let output = plan(&root).unwrap();
        let dir = output.profile_dir().unwrap();
        fs::create_dir_all(&dir).unwrap();
        symlink(temp.path(), dir.join("app")).unwrap();
        assert!(DarwinOutput::check_file(&dir, "app").is_err());
        symlink(temp.path(), dir.join("examples")).unwrap();
        assert!(output.profile_dir().is_err());
    }
}
