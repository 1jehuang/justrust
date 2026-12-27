//! Keep source roots mirrored on the remote machine.
//!
//! A root is first mirrored with rsync (fast for many files, deletes stale
//! ones). After that only changes travel: a scan (`git ls-files` plus a
//! `stat` per file, about 8 ms for the 2,100 files of Jcode) is compared
//! with the manifest of what was last pushed, and each changed file goes out
//! as one `Write` frame. The scan, not inotify, decides what is pushed, so a
//! missed or overflowed watch can delay a push but never lose one.

use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::remote_backend::Target;
use crate::remote_build::shell_quote;

/// Ordinary files larger than this are not mirrored (demo videos, datasets).
pub const MAX_FILE: u64 = 8 << 20;
/// Above this many changed files, rsync is cheaper than single frames.
pub const RSYNC_ABOVE: usize = 300;

/// Probe the actual executable on PATH, not its version string. Apple's
/// openrsync does not implement the native transport's secluded arguments.
/// `--version` prevents any transfer or remote-shell invocation.
pub(crate) fn native_rsync_supported() -> bool {
    rsync_supports_secluded_args(std::ffi::OsStr::new("rsync"))
}

fn rsync_supports_secluded_args(program: &std::ffi::OsStr) -> bool {
    Command::new(program)
        .args(["--secluded-args", "--version"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Quote one word for rsync's `-e` parser, which is not a POSIX shell.
/// Backslashes have no escape meaning there. A literal apostrophe is written
/// as two adjacent apostrophes inside a single-quoted word instead.
pub(crate) fn rsync_shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "''"))
}

/// Keep rsync's mature traversal, delta, filter and deletion semantics while
/// selecting the target's byte-stream transport. Native exec replaces only the
/// remote shell, not rsync itself. Secluded arguments carry paths in the rsync
/// protocol instead of asking a second shell to interpret filename quoting.
pub(crate) fn configure_rsync(command: &mut Command, target: &Target) {
    command.args(["-z", "-e", &target.rsync_shell()]);
    if target.native.is_some() {
        command.arg("--secluded-args");
    }
}

/// Native endpoints already contain routing and authentication. A neutral host
/// keeps rsync from expanding `user@host` into SSH-specific `-l user` arguments.
pub(crate) fn rsync_destination(target: &Target, remote: &str) -> String {
    let host = if target.native.is_some() {
        "justrust-native"
    } else {
        &target.dest
    };
    format!("{host}:{remote}")
}

/// Upload exact bytes to a remote path (including private executable receipts).
/// Pass raw paths: rsync protects SSH arguments itself, and native exec uses
/// secluded arguments. Pre-quoting adds literal quotes with modern rsync.
pub(crate) fn upload_file(target: &Target, source: &Path, remote: &str) -> Result<()> {
    let mut command = Command::new("rsync");
    configure_rsync(&mut command, target);
    command
        .arg("--copy-links")
        .arg(source)
        .arg(rsync_destination(target, remote))
        .stdin(Stdio::null());
    executable_step(&mut command, "rsync executable upload")
}

#[derive(Debug)]
pub(crate) struct InstallDiskFull;
impl std::fmt::Display for InstallDiskFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote executable install ran out of disk space or quota")
    }
}
impl std::error::Error for InstallDiskFull {}

/// Preserve the receiver diagnostic, not just rsync's generic I/O exit code.
pub(crate) fn executable_step(command: &mut Command, stage: &str) -> Result<()> {
    executable_output(command, stage).map(drop)
}

pub(crate) fn executable_output(
    command: &mut Command,
    stage: &str,
) -> Result<std::process::Output> {
    let output = command.output().with_context(|| stage.to_owned())?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        if !stderr.is_empty() {
            eprint!("{stderr}");
        }
        return Ok(output);
    }
    let err = anyhow::anyhow!("{stage} failed ({}): {}", output.status, stderr.trim_end());
    if stderr.contains("No space left on device") || stderr.contains("Disk quota exceeded") {
        return Err(err.context(InstallDiskFull));
    }
    Err(err)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// The source change clock. Explicit large inputs use Unix ctime so
    /// generators restoring the original mtime still invalidate a snapshot.
    pub mtime_ns: i128,
    pub size: u64,
    pub mode: u32,
}

/// Relative path -> stamp of every mirrored regular file in a root.
pub type Manifest = BTreeMap<PathBuf, Stamp>;

/// What a scan found: the files to mirror, and those too large to mirror.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Manifest,
    /// Files still excluded by size. Never mirrored, and removed from the machine
    /// if an older, smaller version was, so the machine never builds a
    /// stale copy.
    pub oversized: Vec<PathBuf>,
}

/// Directories outside `pkg` holding files that its sources name by a literal
/// relative path: `#[path = "../x.rs"]`, `include!("../x.rs")` (also `_str`
/// and `_bytes`), or `concat!(env!("CARGO_MANIFEST_DIR"), "/../x")`.
///
/// Cargo metadata names packages, not files, so a mirror of the package
/// roots alone left such a file behind and the machine failed with
/// "couldn't find file" on a tree that builds locally. Only literals on one
/// line are read. Anything else is found from the failed build's error.
pub fn escaping_source_dirs(pkg: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let mut stack = vec![pkg.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                let name = entry.file_name();
                // Build output, VCS data, and nested packages (scanned as
                // packages of their own when they are part of the build).
                if name != "target"
                    && !name.to_string_lossy().starts_with('.')
                    && !path.join("Cargo.toml").is_file()
                {
                    stack.push(path);
                }
            } else if kind.is_file()
                && path.extension().is_some_and(|x| x == "rs")
                && let Ok(text) = std::fs::read_to_string(&path)
                && text.contains("../")
            {
                let here = path.parent().unwrap_or(pkg);
                for line in text.lines() {
                    escaping_literals(pkg, here, line, &mut out);
                }
            }
        }
    }
    out
}

fn escaping_literals(pkg: &Path, here: &Path, line: &str, out: &mut BTreeSet<PathBuf>) {
    let code = line.trim_start();
    if !code.contains("../") || code.starts_with("//") {
        return;
    }
    let manifest = code.contains("CARGO_MANIFEST_DIR");
    if !(manifest || code.contains("include") || code.contains("#[path")) {
        return;
    }
    // Odd pieces of a split on quotes are the string literals.
    for literal in code.split('"').skip(1).step_by(2) {
        if !literal.contains("../") {
            continue;
        }
        let base = if manifest { pkg } else { here };
        let file = lexical_normalize(&base.join(literal.trim_start_matches('/')));
        if !file.starts_with(pkg)
            && file.is_file()
            && let Some(dir) = file.parent()
        {
            out.insert(dir.to_path_buf());
        }
    }
}

/// `a/b/../c` as `a/c`, without touching the filesystem.
pub fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => (),
            c => out.push(c),
        }
    }
    out
}

/// Every regular file the build may read under `root`: tracked and untracked
/// files that are not gitignored (or a plain walk outside git).
pub fn scan(root: &Path) -> Result<Scan> {
    let mut out = Scan::default();
    let ignore = JustrustIgnore::load(root);
    let (listed, locks) = discover_source_entries(root, &ignore);
    let rels: Vec<PathBuf> = match listed {
        Ok(o) if o.status.success() => o
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| PathBuf::from(String::from_utf8_lossy(p).into_owned()))
            .collect(),
        _ => walk_with_ignore(root, None, &ignore)?,
    };
    let mut rels = rels;
    // Lockfiles decide which dependency versions the machine builds. Many
    // libraries gitignore theirs, and a machine without it resolves the
    // newest versions: different code than the local build, and nothing
    // shared with the local dependency cache. Mirror them regardless.
    for lock in locks {
        if !rels.contains(&lock) {
            rels.push(lock);
        }
    }
    let mut files = Vec::with_capacity(rels.len());
    for rel in rels {
        if skip_listed(root, &rel) || ignore.matches(&rel) {
            continue;
        }
        // Tracked files deleted from the worktree fail here and count as gone.
        let full = root.join(&rel);
        let Ok(md) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if !md.file_type().is_file() {
            continue;
        }
        if md.len() > MAX_FILE {
            out.oversized.push(rel);
            continue;
        }
        let (s, ns) = crate::sys::mtime(&md);
        let mode = crate::sys::mode(&md, &full) & 0o777;
        files.push((
            rel,
            Stamp {
                mtime_ns: s as i128 * 1_000_000_000 + ns as i128,
                size: md.len(),
                mode,
            },
        ));
    }
    out.files = manifest_from_observed_files(files);
    Ok(out)
}

/// An exception to the size filter, never a second source discovery mechanism.
/// Only the ordinary hosted Linux daemon may apply it to a completed scan.
pub(crate) mod large_files {
    use super::*;
    use anyhow::ensure;
    use std::fs::{File, Metadata};
    use std::io::Read;

    pub(crate) const LIST: &str = ".justrust-large-files";
    // One Write at a time, well below remote_session's 80 MiB packet limit.
    pub(crate) const PER_FILE: u64 = 32 << 20;
    pub(crate) const PER_ROOT: u64 = 64 << 20;
    const LIST_LIMIT: u64 = 16 << 10;

    pub(crate) type Plan = BTreeMap<PathBuf, Input>;
    pub(crate) struct Input {
        observed: Metadata,
        pub(crate) stamp: Stamp,
    }

    fn safe_path(path: &str) -> bool {
        !path.is_empty()
            && path.len() <= 1024
            && !path.contains(['\\', ':', '*', '?', '[', ']', '{', '}'])
            && !path.starts_with(['!', '#'])
            && !path.chars().any(char::is_control)
            && path.split('/').count() <= 32
            && path.split('/').all(|part| {
                let name = part.to_ascii_lowercase();
                !part.is_empty()
                    && part.trim() == part
                    && !part.starts_with('.')
                    && !matches!(name.as_str(), "target" | "cachedir.tag" | "node_modules")
                    && !name.starts_with("id_")
                    && !["credential", "secret", "password"]
                        .iter()
                        .any(|s| name.contains(s))
                    && !name.split(['.', '-', '_']).any(|s| s == "token")
                    && ![
                        ".env",
                        ".key",
                        ".pem",
                        ".p12",
                        ".pfx",
                        ".p8",
                        ".ppk",
                        ".der",
                        ".jks",
                        ".keystore",
                        ".kdbx",
                        ".keychain",
                        ".keychain-db",
                        ".mobileconfig",
                        ".provisionprofile",
                        ".mobileprovision",
                    ]
                    .iter()
                    .any(|s| name.ends_with(s))
            })
    }

    // Open one component at a time. A check followed by fs::read(root.join(rel))
    // would follow an ancestor swapped for a symlink after the check.
    #[cfg(unix)]
    fn open(root: &Path, rel: &Path) -> Result<Option<File>> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let mut dir = File::options()
            .read(true)
            .custom_flags(flags | libc::O_DIRECTORY)
            .open(root)?;
        let mut components = rel.components().peekable();
        while let Some(component) = components.next() {
            let std::path::Component::Normal(name) = component else {
                bail!("invalid relative path")
            };
            let name = std::ffi::CString::new(name.as_encoded_bytes())?;
            let last = components.peek().is_none();
            let flags = if last {
                flags
            } else {
                flags | libc::O_DIRECTORY
            };
            // SAFETY: a borrowed directory fd, a live NUL-terminated name and no O_CREAT.
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::NotFound {
                    return Ok(None);
                }
                return Err(e).with_context(|| format!("cannot safely open {}", rel.display()));
            }
            // SAFETY: successful openat returned a new, owned descriptor.
            dir = unsafe { File::from_raw_fd(fd) };
        }
        let md = dir.metadata()?;
        ensure!(
            md.is_file() && md.nlink() == 1,
            "{} must be a regular file with a single link",
            rel.display()
        );
        Ok(Some(dir))
    }

    #[cfg(not(unix))]
    fn open(_: &Path, _: &Path) -> Result<Option<File>> {
        bail!("large file sync requires no-follow directory handles")
    }

    // A newly ignored path may now be under a symlink. Do not send a
    // supplemental Delete through it after rsync copied the symlink.
    pub(crate) fn still_regular(root: &Path, rel: &Path) -> Result<bool> {
        Ok(open(root, rel)?.is_some())
    }

    fn read(file: File, before: &Metadata, limit: u64) -> Result<Vec<u8>> {
        ensure!(before.len() <= limit, "file exceeds {limit} bytes");
        let mut bytes = Vec::with_capacity(before.len() as usize);
        (&file).take(before.len() + 1).read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        ensure!(
            bytes.len() as u64 == before.len()
                && after.len() == before.len()
                && before.modified()? == after.modified()?,
            "file changed during sync"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                before.dev() == after.dev()
                    && before.ino() == after.ino()
                    && before.ctime() == after.ctime()
                    && before.ctime_nsec() == after.ctime_nsec()
                    && after.nlink() == 1,
                "file replaced during sync"
            );
        }
        Ok(bytes)
    }

    fn list(root: &Path) -> Result<BTreeSet<PathBuf>> {
        let mut paths = BTreeSet::new();
        if let Some(file) = open(root, Path::new(LIST))? {
            let md = file.metadata()?;
            let text = String::from_utf8(read(file, &md, LIST_LIMIT)?)?;
            for (i, line) in text.lines().enumerate() {
                if line.trim().is_empty() || line.starts_with('#') {
                    continue;
                }
                ensure!(
                    safe_path(line) && paths.insert(PathBuf::from(line)),
                    "line {}: expected a unique, safe root-relative file path (no globs, hidden paths, caches or credentials)",
                    i + 1
                );
                ensure!(paths.len() <= 64, "at most 64 file paths are allowed");
            }
        }
        Ok(paths)
    }

    fn ignored(text: &str, rel: &Path) -> Result<bool> {
        let mut ignore = JustrustIgnore::parse(text);
        // Also match rsync's per-directory exclude semantics. An unrooted
        // `private/data` matches `a/private/data`, and `**/data` matches
        // `data` itself. Never guess about syntax our matcher cannot parse.
        for rule in text.lines().map(str::trim) {
            if rule.starts_with(['#', '!']) {
                continue;
            }
            ensure!(
                !rule.contains(['[', '\\']),
                "cannot verify character classes or escapes in .justrustignore for large inputs"
            );
            if !rule.starts_with('/') && rule.trim_end_matches('/').contains('/') {
                let extra = rule
                    .strip_prefix("**/")
                    .map_or_else(|| format!("*/{rule}"), str::to_owned);
                ignore.rules.extend(JustrustIgnore::parse(&extra).rules);
            }
        }
        Ok(rel.ancestors().any(|p| ignore.matches(p)))
    }

    fn allowed(root: &Path, rel: &Path) -> Result<bool> {
        let mut git_ignore = false;
        for dir in rel.ancestors().skip(1) {
            if open(root, &dir.join("CACHEDIR.TAG"))?.is_some() {
                return Ok(false);
            }
            git_ignore |= open(root, &dir.join(".gitignore"))?.is_some();
            if let Some(file) = open(root, &dir.join(".justrustignore"))? {
                let md = file.metadata()?;
                let text = String::from_utf8(read(file, &md, 256 << 10)?)?;
                if ignored(&text, rel.strip_prefix(dir)?)? {
                    return Ok(false);
                }
            }
        }
        // ls-files includes tracked paths even after they are ignored. Never
        // take a failed Git query as permission to transfer such a path.
        if git_ignore
            || root
                .ancestors()
                .any(|p| p.join(".git").try_exists().unwrap_or(true))
        {
            let status = Command::new("git")
                .args(["check-ignore", "--no-index", "-q", "--"])
                .arg(rel)
                .current_dir(root)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            match status.code() {
                Some(0) => return Ok(false),
                Some(1) => (),
                _ => bail!("could not verify Git ignores for {}", rel.display()),
            }
        }
        Ok(true)
    }

    pub(crate) fn plan(root: &Path, scan: &mut Scan) -> Result<Plan> {
        let mut plan = Plan::new();
        if std::fs::symlink_metadata(root.join(LIST))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(plan);
        }
        let paths = list(root)?;
        if !scan.files.contains_key(Path::new(LIST))
            || paths.is_empty()
            || !allowed(root, Path::new(LIST))?
        {
            return Ok(plan);
        }
        let mut total = 0;
        for rel in paths {
            let Some(file) = open(root, &rel)? else {
                continue;
            };
            if !scan.oversized.contains(&rel) || !allowed(root, &rel)? {
                continue;
            }
            let observed = file.metadata()?;
            let size = observed.len();
            ensure!(
                (MAX_FILE + 1..=PER_FILE).contains(&size),
                "{} changed size or exceeds {} MiB",
                rel.display(),
                PER_FILE >> 20
            );
            total += size;
            ensure!(
                total <= PER_ROOT,
                "large inputs exceed {} MiB per root",
                PER_ROOT >> 20
            );
            #[cfg(unix)]
            let (s, ns) = {
                use std::os::unix::fs::MetadataExt;
                (observed.ctime(), observed.ctime_nsec())
            };
            #[cfg(not(unix))]
            let (s, ns) = crate::sys::mtime(&observed);
            let stamp = Stamp {
                mtime_ns: s as i128 * 1_000_000_000 + ns as i128,
                size,
                mode: crate::sys::mode(&observed, &root.join(&rel)) & 0o777,
            };
            plan.insert(rel, Input { observed, stamp });
        }
        // No partial promotion on a bad entry or aggregate overflow.
        scan.oversized.retain(|rel| !plan.contains_key(rel));
        scan.files
            .extend(plan.iter().map(|(p, input)| (p.clone(), input.stamp)));
        Ok(plan)
    }

    impl Input {
        /// The scan may have preceded a long seed or bulk rsync. Reopen
        /// safely and revalidate consent and exclusions before sending bytes.
        pub(crate) fn bytes(&self, root: &Path, rel: &Path) -> Result<Vec<u8>> {
            let file = open(root, rel)?.context("large input disappeared")?;
            let data = read(file, &self.observed, PER_FILE)?;
            let contains = |s: &[u8]| memchr::memmem::find(&data, s).is_some();
            ensure!(
                !(contains(b"-----BEGIN ")
                    && (contains(b"PRIVATE KEY-----") || contains(b"PGP PRIVATE KEY BLOCK-----"))),
                "refusing private key material"
            );
            ensure!(
                allowed(root, rel)? && allowed(root, Path::new(LIST))? && list(root)?.contains(rel),
                "large input no longer authorized"
            );
            Ok(data)
        }
    }
}

fn discover_source_entries(
    root: &Path,
    ignore: &JustrustIgnore,
) -> (std::io::Result<std::process::Output>, Vec<PathBuf>) {
    // Both queries are fresh and read-only. Neither query depends on the other,
    // and metadata is still observed after both complete. A source tree changing
    // during discovery has never been an atomic snapshot, even when sequential.
    let excludes = ignore.git_exclude_pathspecs();
    std::thread::scope(|scope| {
        let locks = std::thread::Builder::new().spawn_scoped(scope, || ignored_lockfiles(root));
        let mut cmd = Command::new("git");
        cmd.args(["ls-files", "-co", "--exclude-standard", "-z"]);
        if !excludes.is_empty() {
            cmd.args(["--", "."]);
            cmd.args(&excludes);
        }
        let listed = cmd.current_dir(root).stderr(Stdio::null()).output();
        (listed, complete_ignored_lockfiles(root, locks))
    })
}

fn complete_ignored_lockfiles(
    root: &Path,
    pending: std::io::Result<std::thread::ScopedJoinHandle<'_, Vec<PathBuf>>>,
) -> Vec<PathBuf> {
    match pending {
        Ok(job) => job.join().unwrap_or_else(|_| ignored_lockfiles(root)),
        Err(_) => ignored_lockfiles(root),
    }
}

fn manifest_from_observed_files(files: Vec<(PathBuf, Stamp)>) -> Manifest {
    // FromIterator stably sorts and bulk-builds the tree. It retains the last
    // stamp for duplicate keys, matching repeated insertion, without repeated
    // O(log n) path comparisons for each freshly observed file.
    files.into_iter().collect()
}

/// Whether a file not reaching the machine certainly breaks the build
/// there (as opposed to assets that only matter if `include_bytes!`ed).
pub fn is_build_source(rel: &Path) -> bool {
    matches!(
        rel.extension().and_then(|e| e.to_str()),
        Some("rs" | "toml" | "lock")
    )
}

/// A stamp that never equals a real one: marks a file whose last push
/// failed, so the next diff sends it again (or deletes it).
pub const UNKNOWN: Stamp = Stamp {
    mtime_ns: -1,
    size: u64::MAX,
    mode: 0,
};

/// `Cargo.lock` files under `root` that git ignores.
fn ignored_lockfiles(root: &Path) -> Vec<PathBuf> {
    let Ok(o) = Command::new("git")
        .args([
            "ls-files",
            "-o",
            "-i",
            "--exclude-standard",
            // Collapse ignored directories before walking them ourselves. A
            // Cargo.lock pathspec makes git descend through every target/
            // artifact even though skip() discards those results afterward.
            "--directory",
            "-z",
        ])
        .current_dir(root)
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !o.status.success() {
        return Vec::new();
    }
    let mut locks = Vec::new();
    for entry in o.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let rel = PathBuf::from(String::from_utf8_lossy(entry).into_owned());
        if skip(&rel) {
            continue;
        }
        if entry.ends_with(b"/") {
            // Filter while traversing: ignored artifact directories may contain
            // hundreds of thousands of files, but only lockfiles are needed.
            // Do not allocate and retain a relative path for every artifact.
            if let Ok(files) =
                walk_matching(&root.join(&rel), Some(std::ffi::OsStr::new("Cargo.lock")))
            {
                locks.extend(files.into_iter().map(|p| rel.join(p)));
            }
        } else if rel.file_name().is_some_and(|n| n == "Cargo.lock") {
            locks.push(rel);
        }
    }
    locks
}

fn skip(rel: &Path) -> bool {
    rel.components().any(|c| {
        let c = c.as_os_str();
        c == "target" || c == ".git" || c == ".justrust"
    })
}

/// Skip rule for paths git listed (tracked, or untracked and not ignored).
/// A directory merely named `target` is source there (cargo's own testsuite
/// has `tests/testsuite/cargo_add/target/`); only a real cargo target dir,
/// marked by its `CACHEDIR.TAG`, is build output.
fn skip_listed(root: &Path, rel: &Path) -> bool {
    let Some(parent) = rel.parent() else {
        return false;
    };
    // Borrow prefixes from the listed path. Ordinary source paths need no
    // allocation, and only an actual target component requires a stat.
    for c in parent.components() {
        let name = c.as_os_str();
        if name == ".git" || name == ".justrust" {
            return true;
        }
        if name == "target"
            && parent.ancestors().any(|p| {
                p.file_name().is_some_and(|n| n == "target")
                    && root.join(p).join("CACHEDIR.TAG").is_file()
            })
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Default)]
pub(crate) struct JustrustIgnore {
    rules: Vec<IgnoreRule>,
}

/// Whether `root`'s `.justrustignore` keeps `rel` (a path under it) out of
/// its mirror.
pub fn excluded_from_mirror(root: &Path, rel: &Path) -> bool {
    JustrustIgnore::load(root).matches(rel)
}

#[derive(Debug)]
struct IgnoreRule {
    pattern: String,
    anchored: bool,
    dir_only: bool,
}

impl JustrustIgnore {
    pub(crate) fn load(root: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(root.join(".justrustignore")) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    pub(crate) fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let dir_only = line.ends_with('/');
            let trimmed = line.trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            let anchored = trimmed.starts_with('/') || trimmed.contains('/');
            let pattern = trimmed.trim_start_matches('/').to_string();
            if !pattern.is_empty() {
                rules.push(IgnoreRule {
                    pattern,
                    anchored,
                    dir_only,
                });
            }
        }
        Self { rules }
    }

    /// Pathspec excludes for `git ls-files` so ignored trees are not enumerated
    /// or allocated in Rust during cold/repair/gitignore rescans. Only anchored
    /// literal rules are forwarded; glob and unanchored rules still run in
    /// [`Self::matches`].
    fn git_exclude_pathspecs(&self) -> Vec<String> {
        self.rules
            .iter()
            .filter(|r| r.anchored && !r.pattern.contains(['*', '?', '[', ']']))
            .map(|r| format!(":(exclude,literal){}", r.pattern))
            .collect()
    }

    pub(crate) fn matches(&self, rel: &Path) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let rel_str = rel.to_string_lossy();
        let rel_norm = rel_str.replace('\\', "/");
        let rel_norm = rel_norm.trim_matches('/');
        if rel_norm.is_empty() {
            return false;
        }
        for rule in &self.rules {
            if rule.anchored {
                if glob_match(&rule.pattern, rel_norm) {
                    return true;
                }
                // Also match any descendant of an ignored directory/prefix.
                if let Some(rest) = rel_norm.strip_prefix(&rule.pattern)
                    && rest.starts_with('/')
                {
                    return true;
                }
            } else {
                // Unanchored single-segment pattern: match any path component
                // (or for dir_only, any non-final component or the whole path when checking a dir).
                let mut parts = rel_norm.split('/').peekable();
                while let Some(part) = parts.next() {
                    let is_last = parts.peek().is_none();
                    if rule.dir_only && is_last {
                        // Still match if caller is checking a directory path itself,
                        // or if it's a file, dir_only won't match a file's leaf unless
                        // checked as a dir. In scan() rel is a file, in walk() dirs are
                        // checked before descending.
                        if glob_match(&rule.pattern, part) && !rel_norm.contains('/') {
                            return true;
                        }
                    } else if glob_match(&rule.pattern, part) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_pi, mut star_ti) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
fn walk(root: &Path) -> Result<Vec<PathBuf>> {
    walk_matching(root, None)
}

fn walk_matching(root: &Path, wanted: Option<&std::ffi::OsStr>) -> Result<Vec<PathBuf>> {
    walk_with_ignore(root, wanted, &JustrustIgnore::load(root))
}

/// Traverse with identical pruning and symlink rules, optionally retaining only
/// a specific filename. Check entry type/name before constructing its path.
fn walk_with_ignore(
    root: &Path,
    wanted: Option<&std::ffi::OsStr>,
    ignore: &JustrustIgnore,
) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(root.join(&rel)) else {
            continue;
        };
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let mut is_cachedir = false;
        for e in rd.flatten() {
            let name = e.file_name();
            if name == "target" || name == ".git" || name == ".justrust" {
                continue;
            }
            match e.file_type() {
                Ok(t) if t.is_dir() => {
                    let child = rel.join(&name);
                    if !ignore.matches(&child) {
                        dirs.push(name);
                    }
                }
                Ok(t) if t.is_file() => {
                    if name == "CACHEDIR.TAG" {
                        is_cachedir = true;
                        break;
                    }
                    if wanted.is_none_or(|wanted| name == wanted) {
                        let child = rel.join(&name);
                        if !ignore.matches(&child) {
                            files.push(name);
                        }
                    }
                }
                _ => {}
            }
        }
        if is_cachedir {
            continue;
        }
        for name in dirs {
            stack.push(rel.join(name));
        }
        for name in files {
            out.push(rel.join(name));
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "remote_sync_scan_tests.rs"]
mod scan_tests;

// Git-listed target directories can contain source, not build output. Keep
// these exceptions exact: including target/*** would expose ignored files.
fn target_source_filters(root: &Path) -> Vec<String> {
    let list = |narrow: bool| {
        let mut git = Command::new("git");
        git.args(["ls-files", "-co", "--exclude-standard", "-z"]);
        if narrow {
            git.args(["--", ":(glob)**/target/**"]);
        }
        git.current_dir(root)
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
    };
    // A literal pathspec override can silently return zero matches. Preserve
    // the original no-pathspec query under caller-selected pathspec modes.
    let default_mode = [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ]
    .iter()
    .all(|key| std::env::var_os(key).is_none());
    let Some(listed) = (if default_mode { list(true) } else { None }).or_else(|| list(false))
    else {
        return Vec::new();
    };
    target_filters_from_listing(root, &listed.stdout)
}

fn target_filters_from_listing(root: &Path, listing: &[u8]) -> Vec<String> {
    let ignore = JustrustIgnore::load(root);
    let mut files = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for name in listing
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let rel = PathBuf::from(String::from_utf8_lossy(name).into_owned());
        if ignore.matches(&rel) {
            continue;
        }
        if !rel
            .parent()
            .is_some_and(|parent| parent.components().any(|c| c.as_os_str() == "target"))
            || skip_listed(root, &rel)
        {
            continue;
        }
        let mut parent = rel.parent();
        while let Some(dir) = parent {
            if !dir.components().any(|c| c.as_os_str() == "target") {
                break;
            }
            directories.insert(dir.to_path_buf());
            if dir.file_name().is_some_and(|name| name == "target") {
                targets.insert(dir.to_path_buf());
            }
            parent = dir.parent();
        }
        let Ok(metadata) = std::fs::symlink_metadata(root.join(&rel)) else {
            continue;
        };
        if !(metadata.is_file() || metadata.file_type().is_symlink()) || metadata.len() > MAX_FILE {
            continue;
        }
        files.insert(rel);
    }
    let literal = |path: &Path| {
        let mut pattern = String::from("/");
        for (i, component) in path.components().enumerate() {
            if i > 0 {
                pattern.push('/');
            }
            let component = component.as_os_str().to_string_lossy();
            if component == "target" {
                // Ensure wildcard parsing is active, including escaped backslashes.
                pattern.push_str("[t]arget");
            } else {
                for c in component.chars() {
                    if matches!(c, '\\' | '*' | '?' | '[' | ']') {
                        pattern.push('\\');
                    }
                    pattern.push(c);
                }
            }
        }
        pattern
    };
    directories
        .iter()
        .map(|dir| format!("--include={}/", literal(dir)))
        .chain(
            files
                .iter()
                .map(|file| format!("--include={}", literal(file))),
        )
        // Sender-only hiding retains normal deletion of stale source entries.
        // The later receiver target protection still keeps nested build caches.
        .chain(
            targets
                .iter()
                .map(|dir| format!("--filter=H {}/***", literal(dir))),
        )
        .collect()
}

#[derive(Debug, Default, PartialEq)]
pub struct Diff {
    // Path comparison ignores some spelling differences that receipts hash verbatim.
    pub spelling_changed: bool,
    pub changed: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.deleted.is_empty()
    }

    /// A file becoming a directory (or the reverse) cannot be applied as
    /// independent writes followed by deletes. The old entry blocks the
    /// write, and a later delete could remove a newly installed subtree.
    /// Both lists are ordered by path components, not by string prefix.
    pub fn needs_rsync(&self) -> bool {
        if self.changed.len() + self.deleted.len() > RSYNC_ABOVE {
            return true;
        }
        let (mut new, mut old) = (self.changed.as_slice(), self.deleted.as_slice());
        while let ([added, rest_new @ ..], [removed, rest_old @ ..]) = (new, old) {
            if added.starts_with(removed) || removed.starts_with(added) {
                return true;
            }
            if added < removed {
                new = rest_new;
            } else {
                old = rest_old;
            }
        }
        false
    }
}

pub fn diff(old: &Manifest, new: &Manifest) -> Diff {
    let mut d = Diff::default();
    let mut old_iter = old.iter();
    let mut new_iter = new.iter();
    let mut old_entry = old_iter.next();
    let mut new_entry = new_iter.next();
    // Both manifests are ordered. Visit each entry once instead of performing
    // a tree lookup for every path in both maps. Each output stays path-sorted.
    while let (Some((old_path, old_stamp)), Some((new_path, new_stamp))) = (old_entry, new_entry) {
        let raw_equal = old_path.as_os_str() == new_path.as_os_str();
        match if raw_equal {
            std::cmp::Ordering::Equal
        } else {
            old_path.cmp(new_path)
        } {
            std::cmp::Ordering::Less => {
                d.deleted.push(old_path.clone());
                old_entry = old_iter.next();
            }
            std::cmp::Ordering::Equal => {
                d.spelling_changed |= !raw_equal;
                if old_stamp != new_stamp {
                    d.changed.push(new_path.clone());
                }
                old_entry = old_iter.next();
                new_entry = new_iter.next();
            }
            std::cmp::Ordering::Greater => {
                d.changed.push(new_path.clone());
                new_entry = new_iter.next();
            }
        }
    }
    d.deleted.extend(
        old_entry
            .into_iter()
            .chain(old_iter)
            .map(|(path, _)| path.clone()),
    );
    d.changed.extend(
        new_entry
            .into_iter()
            .chain(new_iter)
            .map(|(path, _)| path.clone()),
    );
    d
}

/// Directories to watch for a root: the root and every directory that holds
/// a mirrored file.
pub fn dirs(root: &Path, m: &Manifest) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    out.insert(root.to_path_buf());
    let mut previous_parent = None;
    for p in m.keys() {
        let mut d = p.parent();
        // Siblings are commonly adjacent in the manifest. The first already
        // inserted every ancestor, so avoid even constructing an absolute key.
        let spelling = d.map(Path::as_os_str);
        if spelling == previous_parent {
            continue;
        }
        previous_parent = spelling;
        while let Some(x) = d {
            if x.as_os_str().is_empty() || !out.insert(root.join(x)) {
                break;
            }
            d = x.parent();
        }
    }
    out
}

/// The jcode-mkdir wrapper on hosted build machines: the only sudo command
/// allowed there. Creates missing components owned by the ssh user and
/// refuses system trees.
pub const JCODE_MKDIR: &str = "/usr/local/sbin/jcode-mkdir";

/// Shell script that creates `remote` writable by the ssh user: a plain
/// `mkdir -p` (paths under the user's reach), then the hosted machines'
/// `jcode-mkdir` wrapper if present, then general sudo (aws and ssh
/// machines, where the user may sudo).
pub fn prepare_script(remote: &str) -> String {
    prepare_script_with(remote, JCODE_MKDIR)
}

// Only for a full source mirror, never for a cargo home or a prefix probe.
// Invalidate before any seed or rsync can run. Return only a hint: a seed
// still checks the destination itself, and we always checksum and delete.
fn full_mirror_script(remote: &str) -> String {
    let prepare = prepare_script(remote);
    let root = shell_quote(remote);
    let invalidate = crate::remote_resume::invalidate_script(remote);
    format!(
        "{prepare} || exit 1; \
         {invalidate} || exit 2; \
         if other=$(find {root} -mindepth 1 -maxdepth 1 ! -name target ! -name .justrust -print -quit) \
         && test -z \"$other\"; then printf seed; fi"
    )
}

fn prepare_script_with(remote: &str, wrapper: &str) -> String {
    let q = shell_quote(remote);
    let wq = shell_quote(wrapper);
    // Last resort, also for a root that already exists but is not ours: an
    // earlier, narrower root created it as root (only its leaf was chowned),
    // and widening the root to it made every later sync fail. Directories
    // inside it that root created on the way are taken over too.
    format!(
        "{{ mkdir -p {q} && {{ test ! -O {q} || chmod u+w {q}; }} && test -w {q} && ! find {q} -maxdepth 4 -type d ! -user \"$(id -un)\" | grep -q .; }} 2>/dev/null \
         || {{ test -x {wq} && sudo -n {wq} {q} && test -w {q} && ! find {q} -maxdepth 4 -type d ! -user \"$(id -un)\" | grep -q .; }} 2>/dev/null \
         || {{ sudo -n install -d -o \"$(id -un)\" -g \"$(id -gn)\" {q} \
               && sudo -n find {q} -maxdepth 4 -type d ! -user \"$(id -un)\" -exec chown \"$(id -un):$(id -gn)\" {{}} + \
               && test -w {q}; }} 2>/dev/null"
    )
}

/// Git identity of a root: its common git dir (shared by every worktree of
/// one repository) and its root commits (shared by clones).
#[derive(Debug, PartialEq, Eq)]
pub struct RepoId {
    pub common_dir: PathBuf,
    pub root_commits: BTreeSet<String>,
}

pub fn repo_id(root: &Path) -> Option<RepoId> {
    let git = |args: &[&str]| {
        let o = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        o.status
            .success()
            .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let common = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let roots = git(&["rev-list", "--max-parents=0", "HEAD"]).unwrap_or_default();
    Some(RepoId {
        common_dir: std::fs::canonicalize(&common).unwrap_or_else(|_| common.into()),
        root_commits: roots.lines().map(str::to_string).collect(),
    })
}

/// `(anonymous https URL, checked-out commit)` of `root`'s `origin`, for
/// [`Mirror::seed_from_origin`]. `git@host:owner/repo` becomes
/// `https://host/owner/repo` (a private repo then just fails to fetch,
/// anonymously). URLs carrying credentials, local paths and other schemes
/// give `None`.
pub fn public_origin(root: &Path) -> Option<(String, String)> {
    let git = |args: &[&str]| {
        let o = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        o.status
            .success()
            .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let url = anonymous_https(&git(&["remote", "get-url", "origin"])?)?;
    let head = git(&["rev-parse", "HEAD"])?;
    (head.len() >= 40 && head.bytes().all(|b| b.is_ascii_hexdigit())).then_some((url, head))
}

fn anonymous_https(url: &str) -> Option<String> {
    let url = if let Some(rest) = url.strip_prefix("https://") {
        let host = rest.split('/').next()?;
        if host.contains('@') {
            return None;
        }
        url.to_string()
    } else if let Some(rest) = url.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        format!("https://{host}/{}", path.trim_start_matches('/'))
    } else {
        let rest = url.strip_prefix("ssh://git@")?;
        let (host, path) = rest.split_once('/')?;
        let host = host.split(':').next()?;
        format!("https://{host}/{path}")
    };
    url.bytes()
        .all(|b| b.is_ascii_graphic() && b != b'\'' && b != b'\\')
        .then_some(url)
}

/// Lightweight identity extracted from `Cargo.toml` when git ancestry is absent
/// or disjoint (e.g. `git archive`, tarballs, fresh `git init`, shallow clones).
/// Used only to choose a local-on-remote seed candidate; `--checksum --delete`
/// always reconciles every byte afterwards.
#[derive(Debug, Clone)]
struct CargoIdentity {
    manifest_hash: String,
    package_name: Option<String>,
    workspace_members: std::collections::BTreeSet<String>,
}

fn cargo_identity(root: &Path) -> Option<CargoIdentity> {
    const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
    let path = root.join("Cargo.toml");
    let md = std::fs::metadata(&path).ok()?;
    if !md.is_file() || md.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let manifest_hash = crate::remote_checkpoint::digest(&bytes);
    let (package_name, workspace_members) = parse_cargo_identity(text);
    Some(CargoIdentity {
        manifest_hash,
        package_name,
        workspace_members,
    })
}

fn parse_cargo_identity(text: &str) -> (Option<String>, std::collections::BTreeSet<String>) {
    let mut section = "";
    let mut package_name = None;
    let mut workspace_members = std::collections::BTreeSet::new();
    let mut in_members_array = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && !in_members_array {
            section = line.trim_matches(|c| c == '[' || c == ']').trim();
            continue;
        }
        if section == "package"
            && package_name.is_none()
            && let Some(rest) = line.strip_prefix("name")
            && let Some(val) = rest.trim_start().strip_prefix('=')
            && let Some(name) = extract_toml_string(val.trim())
        {
            package_name = Some(name);
        } else if section == "workspace" {
            let chunk = if in_members_array {
                line
            } else if let Some(rest) = line.strip_prefix("members")
                && let Some(val) = rest.trim_start().strip_prefix('=')
                && let Some(after_open) = val.trim_start().strip_prefix('[')
            {
                in_members_array = true;
                after_open
            } else {
                continue;
            };
            let (body, closed) = match chunk.split_once(']') {
                Some((before, _)) => (before, true),
                None => (chunk, false),
            };
            for item in body.split(',') {
                if let Some(m) = extract_toml_string(item.trim()) {
                    workspace_members.insert(m);
                }
            }
            if closed {
                in_members_array = false;
            }
        }
    }
    (package_name, workspace_members)
}

fn extract_toml_string(s: &str) -> Option<String> {
    let q = s.chars().next()?;
    if q != '"' && q != '\'' {
        return None;
    }
    let rest = &s[1..];
    let end = rest.find(q)?;
    let val = &rest[..end];
    (!val.is_empty()).then(|| val.to_string())
}

fn cargo_seed_score(me: &CargoIdentity, other: &CargoIdentity) -> u8 {
    if me.manifest_hash == other.manifest_hash {
        return 2;
    }
    if me.package_name.is_some() && me.package_name == other.package_name {
        return 1;
    }
    if !me.workspace_members.is_empty() && !other.workspace_members.is_empty() {
        let mut shared = 0usize;
        let mut shared_concrete = 0usize;
        for m in me.workspace_members.intersection(&other.workspace_members) {
            shared += 1;
            if !m.contains('*') && !m.contains('?') && !m.contains('[') {
                shared_concrete += 1;
            }
        }
        let smaller = me
            .workspace_members
            .len()
            .min(other.workspace_members.len());
        if (shared_concrete >= 1 && shared * 2 >= smaller) || shared >= 2 {
            return 1;
        }
    }
    0
}

/// Ordered candidate mirrors to seed a new mirror of `root` from, best first:
/// a worktree of the same git repository, a clone sharing a git root commit,
/// an identical `Cargo.toml`, or a matching Cargo package/workspace.
/// Within each identity tier prefer greater `overlap`, then caller order.
pub fn pick_seeds<'a, K: Ord>(
    root: &Path,
    mirrored: impl IntoIterator<Item = &'a PathBuf>,
    mut overlap: impl FnMut(&Path) -> K,
) -> Vec<PathBuf> {
    use std::cmp::Reverse;

    let me_git = repo_id(root);
    let me_cargo = cargo_identity(root);
    if me_git.is_none() && me_cargo.is_none() {
        return Vec::new();
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut scored = Vec::new();
    for m in mirrored {
        if m == root || m.starts_with(root) || root.starts_with(m) || !m.is_dir() {
            continue;
        }
        if !seen.insert(m) {
            continue;
        }
        let mut score = 0u8;
        if let Some(ref me) = me_git
            && let Some(id) = repo_id(m)
        {
            if id.common_dir == me.common_dir {
                score = 4;
            } else if !me.root_commits.is_disjoint(&id.root_commits) {
                score = 3;
            }
        }
        if score == 0
            && let Some(ref me) = me_cargo
            && let Some(other) = cargo_identity(m)
        {
            score = cargo_seed_score(me, &other);
        }
        if score > 0 {
            scored.push((score, m));
        }
    }
    scored.sort_by_key(|(score, _)| Reverse(*score));
    for tied in scored.chunk_by_mut(|a, b| a.0 == b.0) {
        if tied.len() > 1 {
            tied.sort_by_cached_key(|(_, path)| Reverse(overlap(path)));
        }
    }
    scored.into_iter().map(|(_, p)| p.clone()).collect()
}

/// The best already-mirrored root to seed a new mirror of `root` from.
#[cfg(test)]
pub fn pick_seed<'a>(
    root: &Path,
    mirrored: impl IntoIterator<Item = &'a PathBuf>,
) -> Option<PathBuf> {
    pick_seeds(root, mirrored, |_| ()).into_iter().next()
}

/// Where roots are mirrored: an ssh target (or, in tests, this machine)
/// plus the prefix every remote path gets.
#[derive(Clone, Debug)]
pub struct Mirror {
    pub target: Option<Target>,
    pub prefix: String,
}

impl Mirror {
    pub fn remote(&self, p: &Path) -> String {
        if self.prefix.is_empty() {
            p.display().to_string()
        } else {
            format!("{}{}", self.prefix, p.display())
        }
    }

    /// Prepare a full mirror and return whether a seed might be worthwhile.
    pub fn prepare(&self, root: &Path) -> Result<bool> {
        let remote = self.remote(root);
        let Some(t) = &self.target else {
            let dir = Path::new(&remote);
            std::fs::create_dir_all(dir)?;
            if dir.join(".justrust").is_symlink() {
                bail!("cannot invalidate source checkpoint in {remote}");
            }
            if let Err(e) = std::fs::remove_file(dir.join(crate::remote_checkpoint::TOKEN_FILE))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
            return Ok(std::fs::read_dir(dir)?.all(|e| {
                e.is_ok_and(|e| e.file_name() == "target" || e.file_name() == ".justrust")
            }));
        };
        let out = t
            .command()
            .arg(full_mirror_script(&remote))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        if out.status.code() == Some(2) {
            bail!("cannot invalidate source checkpoint in {remote}");
        }
        if !out.status.success() {
            // Hosted machines create mirrors through `jcode-mkdir`, which
            // refuses everything else (a container's /work, /workspace).
            let hint = if remote.starts_with("/home/") || remote.starts_with("/Users/") {
                ""
            } else {
                ". Hosted machines only mirror projects under /home or /Users: move the checkout there"
            };
            bail!("cannot create {remote} on the remote machine{hint}");
        }
        Ok(out.stdout == b"seed")
    }

    /// Seed the (new, empty) mirror of `root` from its public git origin:
    /// the machine fetches the checked-out commit (or, if it was never
    /// pushed, the default branch) at depth 1 straight from the forge, so
    /// the following `--checksum` rsync sends only local changes. A first
    /// sync of a repo with no mirrored relative sent every file over the
    /// home uplink: jcode-website 320 s, gear-perf 250 s (FINDINGS 69).
    /// Only anonymous https origins: the machine holds no credentials, and
    /// a URL with userinfo is never sent. Fail open.
    pub fn seed_from_origin(&self, root: &Path) -> bool {
        let Some((url, head)) = public_origin(root) else {
            return false;
        };
        self.seed_from_url(root, &url, &head)
    }

    fn seed_from_url(&self, root: &Path, url: &str, head: &str) -> bool {
        let dst = shell_quote(&self.remote(root));
        let (url, head) = (shell_quote(url), shell_quote(head));
        // `timeout` is GNU coreutils: on the Linux machines always, but not on
        // macOS, where the script also runs for a local mirror (and the test).
        let script = format!(
            "test -d {dst} && test -z \"$(ls -A {dst} | grep -vx -e target -e .justrust)\" || exit 1; \
             g=$(mktemp -d); trap 'rm -rf \"$g\"' EXIT; export GIT_TERMINAL_PROMPT=0; \
             t=; command -v timeout >/dev/null 2>&1 && t='timeout 120'; \
             git init -q --bare \"$g\" && \
             {{ $t git --git-dir=\"$g\" fetch -q --depth 1 {url} {head} \
                || $t git --git-dir=\"$g\" fetch -q --depth 1 {url} HEAD; }} && \
             git --git-dir=\"$g\" --work-tree={dst} checkout -q -f FETCH_HEAD -- ."
        );
        let mut c = match &self.target {
            Some(t) => {
                let mut c = t.command();
                c.arg(script);
                c
            }
            None => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(script);
                c
            }
        };
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Seed the (new, empty) mirror of `root` from the machine's existing
    /// mirror of `from` with a machine-local copy, so the following rsync
    /// only sends what differs. Copies sources only: the machine's `target/`
    /// dirs hold path-keyed cargo fingerprints and are left alone. Returns
    /// whether a seed was copied. Fail open: any problem means no seed.
    pub fn seed(&self, root: &Path, from: &Path) -> bool {
        let (src, dst) = (
            shell_quote(&self.remote(from)),
            shell_quote(&self.remote(root)),
        );
        // Only into a mirror holding nothing but build output. Sources only:
        // incremental state is shared across worktrees via CanonicalDirGuard's
        // JUSTRUST_SHARED_INCREMENTAL_DIR with zero copying (copying multi-GB
        // incremental dirs on ext4 previously cost 22s+ on cold clones).
        // `--link-dest` hardlinks unchanged source files instead of copying bytes
        // (O(inodes) on ext4/xfs; automatically falls back to copy across devices).
        // Safe because subsequent `rsync` and `remote_agent::write_atomic` always
        // write temp files and rename rather than mutating hardlinked files in place.
        let script = format!(
            "test -d {src} && test -d {dst} && test -z \"$(ls -A {dst} | grep -vx -e target -e .justrust)\" \
             && rsync -a --link-dest={src}/ --exclude=target/ --exclude=.justrust/ --filter=':- .justrustignore' {src}/ {dst}/"
        );
        let mut c = match &self.target {
            Some(t) => {
                let mut c = t.command();
                c.arg(script);
                c
            }
            None => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(script);
                c
            }
        };
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Mirror `root` with rsync. Returns files sent. The machine's own
    /// `target/` dirs are protected from deletion so they stay warm.
    /// Oversized files are skipped here: the caller deletes them remotely.
    pub fn rsync(&self, root: &Path) -> Result<usize> {
        self.rsync_with(root, false)
    }

    /// Mirror sources by content, keeping receiver mtimes for unchanged files
    /// and using receiver write times for changed files. Preserving sender
    /// mtimes can leave changed sources older than warm Cargo dep-info after
    /// reconnect, incorrectly reusing metadata compiled from different bytes.
    /// Checksums are required even without a seed: receiver mtimes deliberately
    /// differ, and size alone cannot detect same-size edits. The legacy seed
    /// checksum hint remains accepted for callers, but no longer opts out.
    pub fn rsync_with(&self, root: &Path, _checksum: bool) -> Result<usize> {
        let src = format!("{}/", root.display());
        let remote = self.remote(root);
        let mut c = Command::new("rsync");
        c.args(target_source_filters(root));
        c.args([
            "-a",
            // A frozen input may have read-only directories. The receiver must
            // still create children and build outputs without changing sender
            // permissions or the permissions/executable bits of source files.
            "--chmod=Du+w",
            "--no-times",
            "--checksum",
            "--delete",
            "--out-format=%i",
            &format!("--max-size={MAX_FILE}"),
            "--filter=P target/",
            "--filter=P .justrust/",
            "--exclude=.git",
            "--exclude=target/",
            "--exclude=.justrust/",
            // Lockfiles travel even when gitignored (see `scan`).
            "--include=Cargo.lock",
            "--filter=:- .justrustignore",
            "--filter=:- .gitignore",
        ]);
        let dst = match &self.target {
            Some(t) => {
                // `configure_rsync` enables `-z` compression over WAN and wires
                // the target's transport (native exec or ssh).
                configure_rsync(&mut c, t);
                rsync_destination(t, &format!("{remote}/"))
            }
            None => format!("{remote}/"),
        };
        c.arg(&src)
            .arg(&dst)
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        if cfg!(target_os = "macos") && self.target.is_none() {
            ensure_local_dirs_writable(Path::new(&remote));
        }
        let sent = rsync_retry(root, || c.output().context("rsync (is it installed?)"))?;
        if cfg!(target_os = "macos") {
            match &self.target {
                None => ensure_local_dirs_writable(Path::new(&remote)),
                Some(t) => {
                    let q = shell_quote(&remote);
                    let _ = t
                        .command()
                        .arg(format!(
                            "find {q} -type d ! -perm -u+w -exec chmod u+w {{}} +"
                        ))
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
        Ok(sent)
    }
}

fn ensure_local_dirs_writable(dir: &Path) {
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !m.is_dir() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = m.permissions().mode();
        if mode & 0o200 == 0 {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o200));
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        ensure_local_dirs_writable(&entry.path());
    }
}

/// Exit 255 also covers authentication and host key failures. Require evidence
/// of an established stream and allow only rsync's own optional error trailer,
/// never a disconnect accompanied by a separate fatal diagnostic.
fn rsync_stream_closed(stderr: &str) -> bool {
    fn positive_decimal(s: &str) -> bool {
        s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok_and(|n| n > 0)
    }

    let mut lines = stderr.lines();
    if !lines
        .next()
        .and_then(|line| line.strip_prefix("rsync: connection unexpectedly closed ("))
        .and_then(|s| s.strip_suffix(" bytes received so far) [sender]"))
        .is_some_and(positive_decimal)
    {
        return false;
    }
    let Some(trailer) = lines.next() else {
        return true;
    };
    let Some((line, version)) = trailer
        .strip_prefix("rsync error: unexplained error (code 255) at io.c(")
        .and_then(|s| s.strip_suffix(']'))
        .and_then(|s| s.split_once(") [sender="))
    else {
        return false;
    };
    lines.next().is_none()
        && positive_decimal(line)
        && !version.is_empty()
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+_".contains(&b))
}

/// Exit 24 means the sender's file list raced local source replacement. A
/// fresh invocation rescans it and applies deletions. One interrupted stream
/// may also be retried within the same budget. Never accept a partial transfer.
fn rsync_retry(
    root: &Path,
    mut transfer: impl FnMut() -> Result<std::process::Output>,
) -> Result<usize> {
    const MAX_ATTEMPTS: usize = 3;
    let mut sent = 0;
    let mut retried_stream = false;
    for attempt in 1..=MAX_ATTEMPTS {
        let out = transfer()?;
        sent += String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with(">f") || l.starts_with("<f"))
            .count();
        if out.status.success() {
            return Ok(sent);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let retry_stream =
            !retried_stream && out.status.code() == Some(255) && rsync_stream_closed(&stderr);
        if attempt < MAX_ATTEMPTS && (out.status.code() == Some(24) || retry_stream) {
            retried_stream |= retry_stream;
            std::thread::sleep(std::time::Duration::from_millis(25));
            continue;
        }
        bail!(
            "rsync {} failed ({}): {}",
            root.display(),
            out.status,
            stderr.trim()
        );
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn sparse(root: &Path, name: &str, size: u64) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path).unwrap().set_len(size).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn large_files_only_promote_exact_nonignored_oversized_sources() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        git(&["init", "-q"]);
        for name in [
            "data/a b.bin",
            "data/a.bin",
            "demo.mp4",
            "big.rs",
            "ignored.bin",
            "tracked.bin",
            "excluded.bin",
            "nested/hidden.bin",
            "other/private/x.bin",
            "root-only.bin",
            "cache/data",
        ] {
            sparse(root, name, MAX_FILE + 1);
        }
        sparse(root, "ordinary", MAX_FILE);
        git(&["add", "big.rs", "tracked.bin"]);
        std::fs::write(root.join(".gitignore"), "ignored.bin\ntracked.bin\n").unwrap();
        let ignore = root.join(".justrustignore");
        std::fs::write(&ignore, "/excluded.bin\nprivate/x.bin\n**/root-only.bin\n").unwrap();
        std::fs::write(root.join("nested/.justrustignore"), "*.bin\n").unwrap();
        std::fs::write(root.join("cache/CACHEDIR.TAG"), b"").unwrap();
        std::fs::write(
            root.join(large_files::LIST),
            "# explicit only\r\n\r\ndata/a b.bin\r\nignored.bin\ntracked.bin\nexcluded.bin\n\
             nested/hidden.bin\nother/private/x.bin\nroot-only.bin\ncache/data\nordinary\nmissing\n",
        ).unwrap();
        let mut scan = scan(root).unwrap();
        let blob = Path::new("data/a b.bin");
        assert!(!scan.files.contains_key(blob));
        assert!(scan.oversized.contains(&blob.to_owned()));
        let plan = large_files::plan(root, &mut scan).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(scan.files[blob].size, MAX_FILE + 1);
        assert_eq!(scan.files[Path::new("ordinary")].size, MAX_FILE);
        assert!(!scan.oversized.contains(&blob.to_owned()));
        assert!(scan.oversized.contains(&PathBuf::from("demo.mp4")));
        assert!(scan.oversized.contains(&PathBuf::from("big.rs")));
        assert_eq!(
            plan[blob].bytes(root, blob).unwrap().len() as u64,
            MAX_FILE + 1
        );
        std::fs::write(root.join(".gitignore"), "data/\n").unwrap();
        assert!(plan[blob].bytes(root, blob).is_err());
        std::fs::write(root.join(".gitignore"), "").unwrap();
        std::fs::write(ignore, "data/[ab]*\n").unwrap();
        assert!(plan[blob].bytes(root, blob).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn large_files_bound_the_whole_plan_before_transfer() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let list = root.join(large_files::LIST);
        for name in ["a", "b"] {
            sparse(root, name, 32 << 20);
        }
        sparse(root, "c", MAX_FILE + 1);
        std::fs::write(&list, "a\nb\n").unwrap();
        let mut observed = scan(root).unwrap();
        assert_eq!(large_files::plan(root, &mut observed).unwrap().len(), 2);
        for bad in [
            "c",
            "a",
            "../x",
            "a/../x",
            "a//x",
            "a/./x",
            "/x",
            "C:/x",
            "a\\x",
            "*.bin",
            "a?",
            "[a]",
            "target/x",
            ".git/x",
            ".justrust/x",
            ".env",
            ".ssh/id_rsa",
            "id_ed25519",
            "Credentials.toml",
            "signing.P12",
            "certs/Distribution.P8",
            "files/identity.ppk",
            "backup/login.keychain-db",
            "data/user.mobileconfig",
            "data/key.pem",
            "a\0x",
        ] {
            std::fs::write(&list, format!("a\nb\n{bad}\n")).unwrap();
            let mut observed = scan(root).unwrap();
            assert!(large_files::plan(root, &mut observed).is_err(), "{bad:?}");
            assert!(
                !observed.files.contains_key(Path::new("a")),
                "no partial promotion"
            );
        }
        sparse(root, "a", (32 << 20) + 1);
        for invalid in [
            b"a\n".to_vec(),
            vec![0xff],
            vec![b'#'; (16 << 10) + 1],
            (0..65)
                .map(|i| format!("file{i}\n"))
                .collect::<String>()
                .into_bytes(),
        ] {
            std::fs::write(&list, invalid).unwrap();
            assert!(large_files::plan(root, &mut scan(root).unwrap()).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn large_files_reject_links_replacements_revocation_and_private_keys() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let rel = Path::new("data/blob.bin");
        let blob = root.join(rel);
        let list = root.join(large_files::LIST);
        let approve = || std::fs::write(&list, "data/blob.bin\n").unwrap();
        let plan = || large_files::plan(root, &mut scan(root).unwrap());
        sparse(root, "data/blob.bin", MAX_FILE + 1);
        approve();
        let old = plan().unwrap();
        std::fs::remove_file(&list).unwrap();
        assert!(old[rel].bytes(root, rel).is_err());
        symlink(&blob, &list).unwrap();
        assert!(plan().is_err());
        std::fs::remove_file(&list).unwrap();
        approve();
        std::fs::rename(root.join("data"), root.join("real")).unwrap();
        symlink("real", root.join("data")).unwrap();
        assert!(plan().is_err());
        assert!(large_files::still_regular(root, rel).is_err());
        assert!(old[rel].bytes(root, rel).is_err());
        std::fs::remove_file(root.join("data")).unwrap();
        std::fs::create_dir(root.join("data")).unwrap();
        symlink(root.join("real/blob.bin"), &blob).unwrap();
        assert!(plan().is_err());
        std::fs::remove_file(&blob).unwrap();
        std::fs::hard_link(root.join("real/blob.bin"), &blob).unwrap();
        assert!(plan().is_err());
        std::fs::remove_file(&blob).unwrap();
        std::fs::write(&blob, "-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&blob)
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        assert!(old[rel].bytes(root, rel).is_err());
        assert!(
            plan().unwrap()[rel]
                .bytes(root, rel)
                .unwrap_err()
                .to_string()
                .contains("private key")
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_rsync_probe_requires_option_acceptance_and_successful_execution() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "jr-rsync-capability-{} with spaces",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let executable = root.join("rsync");
        // Accept only the exact non-transferring capability probe. A version
        // string alone is not evidence that this option was implemented.
        std::fs::write(
            &executable,
            "#!/bin/sh\n[ \"$#\" = 2 ] && [ \"$1\" = --secluded-args ] && [ \"$2\" = --version ]\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The probe reports a script that is still busy as unsupported.
        assert!(crate::test_fork::eventually(|| {
            rsync_supports_secluded_args(executable.as_os_str())
        }));
        std::fs::write(
            &executable,
            "#!/bin/sh\nprintf 'rsync version 99.0\\n'\nexit 1\n",
        )
        .unwrap();
        assert!(!rsync_supports_secluded_args(executable.as_os_str()));
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!rsync_supports_secluded_args(executable.as_os_str()));
        assert!(!rsync_supports_secluded_args(
            root.join("missing").as_os_str()
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rsync_shell_parser_preserves_quoted_program_and_endpoint() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "jr-rsync-shell-parser-{} with 'quotes'",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let executable = root.join("native client with 'quotes'");
        let receipt = root.join("argv");
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf '%s\\000' \"$@\" > {}\nexit 37\n",
                shell_quote(&receipt.to_string_lossy())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let endpoint = r#"{"key_path":"/private/a 'quoted' \\ key","address":"127.0.0.1"}"#;
        let shell = format!(
            "{} __native rsync {}",
            rsync_shell_quote(&executable.to_string_lossy()),
            rsync_shell_quote(endpoint)
        );
        let source = root.join("source");
        std::fs::write(&source, b"payload").unwrap();
        let output = Command::new("rsync")
            .args(["--secluded-args", "-e", &shell])
            .arg(&source)
            .arg("justrust-native:/unused")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let received = std::fs::read(&receipt).unwrap_or_else(|error| {
            panic!(
                "rsync did not invoke quoted shell: {error}: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        let args: Vec<_> = received.split(|byte| *byte == 0).collect();
        assert_eq!(
            &args[..5],
            &[
                b"__native".as_slice(),
                b"rsync",
                endpoint.as_bytes(),
                b"justrust-native",
                b"rsync"
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rsync_native_uses_secluded_arguments_without_ssh() {
        let mut target = Target {
            dest: "ubuntu@native.invalid".into(),
            opts: vec!["-o".into(), "ProxyCommand=must-not-run".into()],
            native: None,
        };
        let mut ssh = Command::new("rsync");
        configure_rsync(&mut ssh, &target);
        let ssh_args: Vec<_> = ssh.get_args().map(|s| s.to_string_lossy()).collect();
        assert_eq!(ssh_args[0], "-z");
        assert_eq!(ssh_args[1], "-e");
        assert!(ssh_args[2].starts_with("ssh "));
        assert!(!ssh_args.iter().any(|s| s == "--secluded-args"));
        assert_eq!(
            rsync_destination(&target, "/a 'quoted' path"),
            "ubuntu@native.invalid:/a 'quoted' path"
        );

        target.native = Some(crate::remote_native::Endpoint {
            address: "127.0.0.1".into(),
            port: 443,
            server_name: "justrust-native".into(),
            certificate_sha256: "ab".repeat(32),
            key_path: "/private/key with 'quotes'".into(),
            resume_path: "/private/resume with spaces".into(),
        });
        let mut native = Command::new("rsync");
        configure_rsync(&mut native, &target);
        let native_args: Vec<_> = native.get_args().map(|s| s.to_string_lossy()).collect();
        assert_eq!(native_args[0], "-z");
        assert_eq!(native_args[1], "-e");
        assert!(native_args[2].contains(" __native rsync "));
        assert!(!native_args[2].contains("ProxyCommand"));
        assert_eq!(native_args[3], "--secluded-args");
        assert_eq!(
            rsync_destination(&target, "/a 'quoted' path"),
            "justrust-native:/a 'quoted' path"
        );
    }

    #[cfg(unix)]
    fn scripted_rsync(steps: &[(i32, &str)]) -> Result<usize> {
        use std::os::unix::process::ExitStatusExt;
        let mut remaining = steps.iter();
        let result = rsync_retry(Path::new("/source"), || {
            let &(code, stderr) = remaining.next().expect("unexpected rsync retry");
            // Negative codes model termination by signal.
            let raw = if code < 0 { -code } else { code << 8 };
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(raw),
                stdout: b">f+++++++++ source.rs\n".to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            })
        });
        assert_eq!(remaining.len(), 0, "missing rsync retry: {steps:?}");
        result
    }

    #[cfg(unix)]
    #[test]
    fn rsync_vanished_retries_require_a_successful_fresh_transfer() {
        let vanished = (24, "source transfer failed");
        assert_eq!(scripted_rsync(&[vanished, (0, "")]).unwrap(), 2);
        for steps in [
            &[vanished, vanished, vanished][..],
            &[(23, "source transfer failed")],
            &[vanished, (12, "source transfer failed")],
        ] {
            let error = scripted_rsync(steps).unwrap_err();
            assert!(error.to_string().contains("source transfer failed"));
        }
    }

    #[cfg(unix)]
    const STREAM_CLOSED: &str = "rsync: connection unexpectedly closed (312 bytes received so far) [sender]\n\
        rsync error: unexplained error (code 255) at io.c(303) [sender=3.5.2-g41bbd895]\n";

    #[cfg(unix)]
    #[test]
    fn rsync_stream_retries_once_within_the_source_attempt_budget() {
        let closed = (255, STREAM_CLOSED);
        let vanished = (24, "file vanished");
        let ok = (0, "");
        assert_eq!(scripted_rsync(&[closed, ok]).unwrap(), 2);
        assert_eq!(scripted_rsync(&[vanished, closed, ok]).unwrap(), 3);
        assert_eq!(scripted_rsync(&[closed, vanished, ok]).unwrap(), 3);
        assert!(scripted_rsync(&[vanished, vanished, closed]).is_err());

        let first = "rsync: connection unexpectedly closed (42 bytes received so far) [sender]";
        let error = scripted_rsync(&[(255, first), closed]).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "rsync /source failed (exit status: 255): {}",
                STREAM_CLOSED.trim()
            )
        );
        let error = scripted_rsync(&[closed, (23, "permission denied")]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "rsync /source failed (exit status: 23): permission denied"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rsync_stream_rejects_fatal_or_unestablished_failures() {
        for code in [-9, 12, 23] {
            assert!(scripted_rsync(&[(code, STREAM_CLOSED)]).is_err());
        }
        for stderr in [
            String::new(),
            STREAM_CLOSED.replace("312", "0"),
            STREAM_CLOSED.replace("312", "+1"),
            STREAM_CLOSED.replace("312", "3x"),
            STREAM_CLOSED.replace("312", "18446744073709551616"),
            STREAM_CLOSED.replace("[sender]", "[receiver]"),
            STREAM_CLOSED.replace("code 255", "code 12"),
            format!("Permission denied (publickey).\n{STREAM_CLOSED}"),
            format!("Host key verification failed.\n{STREAM_CLOSED}"),
            format!("{STREAM_CLOSED}No space left on device\n"),
        ] {
            assert!(scripted_rsync(&[(255, &stderr)]).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_directory_swaps_use_checksum_mirror_in_both_directions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("src");
        let mirror = Mirror {
            target: None,
            prefix: tmp.path().join("machine").display().to_string(),
        };
        std::fs::create_dir(&root).unwrap();
        let entry = root.join("entry");
        let remote = PathBuf::from(mirror.remote(&root)).join("entry");
        std::fs::write(&entry, b"one").unwrap();
        let initial = scan(&root).unwrap().files;
        mirror.prepare(&root).unwrap();
        mirror.rsync(&root).unwrap();
        std::fs::remove_file(&entry).unwrap();
        std::fs::create_dir(&entry).unwrap();
        std::fs::write(entry.join("child"), b"two").unwrap();
        std::fs::write(root.join("earlier"), b"three").unwrap();
        let nested = scan(&root).unwrap().files;
        assert!(diff(&initial, &nested).needs_rsync());
        mirror.rsync(&root).unwrap();
        assert_eq!(std::fs::read(remote.join("child")).unwrap(), b"two");
        std::fs::remove_file(entry.join("child")).unwrap();
        std::fs::remove_dir(&entry).unwrap();
        std::fs::write(&entry, b"four").unwrap();
        assert!(diff(&nested, &scan(&root).unwrap().files).needs_rsync());
        mirror.rsync(&root).unwrap();
        assert_eq!(std::fs::read(remote).unwrap(), b"four");
        let ordinary = Diff {
            changed: vec!["entry.rs".into(), "more".into()],
            deleted: vec!["entry".into(), "other/file".into()],
            ..Default::default()
        };
        assert!(!ordinary.needs_rsync());
    }

    // Hosted receivers run Linux rsync. macOS ships openrsync, which ignores
    // `--chmod` for directories, so this local-receiver test is Linux-only.
    #[cfg(target_os = "linux")]
    #[test]
    fn rsync_read_only_source_keeps_source_modes_and_writable_receiver_directories() {
        use std::os::unix::fs::PermissionsExt;

        let d = std::env::temp_dir().join(format!("jr-readonly-rsync-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let root = d.join("source");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let source = nested.join("lib.rs");
        let executable = nested.join("helper.sh");
        std::fs::write(&source, "pub fn source() {}\n").unwrap();
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        for (path, mode) in [
            (&source, 0o400),
            (&executable, 0o500),
            (&nested, 0o500),
            (&root, 0o500),
        ] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let mirror = Mirror {
            target: None,
            prefix: d.join("machine").display().to_string(),
        };
        let destination = PathBuf::from(mirror.remote(&root));
        mirror.prepare(&root).unwrap();
        let first = mirror.rsync(&root);
        let source_modes: Vec<_> = [&root, &nested, &source, &executable]
            .into_iter()
            .map(|p| std::fs::metadata(p).unwrap().permissions().mode() & 0o777)
            .collect();
        // Restore only this test's owned source directories before any assertion,
        // so a failing regression does not strand an unremovable scratch tree.
        for path in [&root, &nested] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let result = (|| -> Result<()> {
            first?;
            assert_eq!(source_modes, [0o500, 0o500, 0o400, 0o500]);
            assert_eq!(
                std::fs::read(destination.join("nested/lib.rs"))?,
                b"pub fn source() {}\n"
            );
            assert_eq!(
                std::fs::metadata(destination.join("nested/lib.rs"))?
                    .permissions()
                    .mode()
                    & 0o777,
                0o400
            );
            assert_eq!(
                std::fs::metadata(destination.join("nested/helper.sh"))?
                    .permissions()
                    .mode()
                    & 0o777,
                0o500
            );
            for path in [&destination, &destination.join("nested")] {
                assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o700);
            }
            std::fs::create_dir_all(destination.join("target"))?;
            std::fs::write(destination.join("target/warm-cache"), b"preserved")?;
            // Re-mirroring a frozen input must retain warm target artifacts.
            for path in [&root, &nested] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o500))?;
            }
            let second = mirror.rsync(&root);
            for path in [&root, &nested] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            }
            second?;
            assert_eq!(
                std::fs::read(destination.join("target/warm-cache"))?,
                b"preserved"
            );
            Ok(())
        })();
        // A baseline failure may also leave read-only receiver directories.
        for path in [&destination, &destination.join("nested")] {
            if path.is_dir() {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        std::fs::remove_dir_all(&d).unwrap();
        result.unwrap();
    }

    fn st(t: i128) -> Stamp {
        Stamp {
            mtime_ns: t,
            size: 1,
            mode: 0o644,
        }
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_rsync_changed_content_is_newer_than_fingerprint() {
        use std::fs::{File, FileTimes};
        use std::time::{Duration, SystemTime};

        let d = std::env::temp_dir().join(format!("jr-reconnect-rsync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("source");
        std::fs::create_dir_all(&root).unwrap();
        let mirror = || Mirror {
            target: None,
            prefix: d.join("machine").display().to_string(),
        };
        let dst = PathBuf::from(mirror().remote(&root));
        let old = SystemTime::now() - Duration::from_secs(120);
        let set_mtime = |path: &Path, time| {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(time))
                .unwrap();
        };
        let source = root.join("lib.rs");
        std::fs::write(&source, "pub fn before() {}\n").unwrap();
        set_mtime(&source, old);
        mirror().prepare(&root).unwrap();
        mirror().rsync(&root).unwrap();
        let remote_source = dst.join("lib.rs");
        let fingerprint = dst.join("target/dep-info");
        std::fs::create_dir_all(fingerprint.parent().unwrap()).unwrap();
        std::fs::write(&fingerprint, "warm Cargo fingerprint").unwrap();
        let built = SystemTime::now() - Duration::from_secs(60);
        set_mtime(&remote_source, old);
        set_mtime(&fingerprint, built);

        // Reconnect after a size-changing edit whose local mtime predates
        // the remote build. Reconstruct Mirror to discard connection state.
        std::fs::write(&source, "pub fn after_reconnect() {}\n").unwrap();
        set_mtime(&source, old);
        assert_eq!(mirror().rsync(&root).unwrap(), 1);
        assert_eq!(
            std::fs::read(&source).unwrap(),
            std::fs::read(&remote_source).unwrap()
        );
        let synced = std::fs::metadata(&remote_source)
            .unwrap()
            .modified()
            .unwrap();
        assert!(
            synced > built,
            "changed source must invalidate Cargo dep-info"
        );

        // Equal-size content edits with identical sender and receiver mtimes
        // must also transfer, rather than passing rsync's quick check.
        std::fs::write(&source, "pub fn equal_size_edit() {}\n").unwrap();
        set_mtime(&source, synced);
        assert_eq!(mirror().rsync(&root).unwrap(), 1);
        assert_eq!(
            std::fs::read(&source).unwrap(),
            std::fs::read(&remote_source).unwrap()
        );
        let unchanged = std::fs::metadata(&remote_source)
            .unwrap()
            .modified()
            .unwrap();

        // Seeded and unseeded resyncs of identical bytes must retain the
        // receiver timestamp even when the local timestamp differs.
        set_mtime(&source, old);
        for checksum in [false, true] {
            assert_eq!(mirror().rsync_with(&root, checksum).unwrap(), 0);
            assert_eq!(
                std::fs::metadata(&remote_source)
                    .unwrap()
                    .modified()
                    .unwrap(),
                unchanged
            );
        }
        assert_eq!(
            std::fs::read_to_string(&fingerprint).unwrap(),
            "warm Cargo fingerprint"
        );
        assert_eq!(
            std::fs::metadata(&fingerprint).unwrap().modified().unwrap(),
            built
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_rsync_rebuilds_warm_cargo_metadata() {
        let d = std::env::temp_dir().join(format!("jr-reconnect-cargo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("source");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"reconnect-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        let source = root.join("src/lib.rs");
        std::fs::write(&source, "pub fn value() -> u8 { 1 }\n").unwrap();
        let mirror = || Mirror {
            target: None,
            prefix: d.join("machine").display().to_string(),
        };
        mirror().prepare(&root).unwrap();
        mirror().rsync(&root).unwrap();
        let dst = PathBuf::from(mirror().remote(&root));
        // This nested, dependency-free Cargo fixture directly exercises Cargo
        // freshness on the same machine as its local Mirror. It must not use
        // another hosted sync or require an installed justrust executable.
        let check = || {
            Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
                .args(["check", "--offline"])
                .current_dir(&dst)
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("RUSTC_WRAPPER")
                .env_remove("RUSTC_WORKSPACE_WRAPPER")
                .env_remove("JUSTRUST_RUN_DIR")
                .env_remove("JUSTRUST_RUN_ID")
                .env_remove("JUSTRUST_RUN_ID_OVERRIDE")
                .output()
                .unwrap()
        };
        let warm = check();
        assert!(warm.status.success(), "{warm:?}");
        // Invalid new bytes have an older mtime than the successfully built
        // metadata. A stale Fresh result would incorrectly report success.
        std::fs::write(&source, "pub fn value() -> u8 { \"\" }\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000))
            .unwrap();
        mirror().rsync(&root).unwrap();
        let changed = check();
        assert!(
            !changed.status.success(),
            "Cargo reused stale metadata: {changed:?}"
        );
        assert!(
            String::from_utf8_lossy(&changed.stderr).contains("E0308"),
            "{changed:?}"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn listed_target_dirs_are_source_unless_cargo_tagged() {
        let d = std::env::temp_dir().join(format!("jr-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("tests/cargo_add/target")).unwrap();
        std::fs::create_dir_all(d.join("target/debug")).unwrap();
        std::fs::write(d.join("target/CACHEDIR.TAG"), "x").unwrap();
        assert!(!skip_listed(
            &d,
            Path::new("tests/cargo_add/target/Cargo.toml")
        ));
        assert!(skip_listed(&d, Path::new("target/debug/foo")));
        assert!(skip_listed(&d, Path::new(".git/config")));
        assert!(!skip_listed(&d, Path::new("src/target.rs")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn rsync_keeps_target_sources_without_uploading_ignored_files_or_build_caches() {
        let d = std::env::temp_dir().join(format!("jr-target-source-rsync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("source");
        let rel = Path::new("tests/a[?]\\*/target");
        std::fs::create_dir_all(root.join(rel).join("out")).unwrap();
        std::fs::create_dir_all(root.join(rel).join("nested/target")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(root.join(".gitignore"), "target/\n*.secret\n").unwrap();
        std::fs::write(root.join("normal.rs"), "normal source").unwrap();
        std::fs::write(root.join(rel).join("mod.rs"), "first").unwrap();
        std::fs::write(root.join(rel).join("out/Cargo.toml"), "source fixture").unwrap();
        std::os::unix::fs::symlink("mod.rs", root.join(rel).join("in")).unwrap();
        std::fs::write(
            root.join(rel).join("private.rs"),
            "ignored by its target parent",
        )
        .unwrap();
        std::fs::write(root.join(rel).join("password.secret"), "ignored secret").unwrap();
        std::fs::write(root.join("target/CACHEDIR.TAG"), "cargo build directory").unwrap();
        std::fs::write(root.join("target/debug/local"), "do not upload").unwrap();
        std::fs::write(
            root.join(rel).join("nested/target/CACHEDIR.TAG"),
            "cargo build directory",
        )
        .unwrap();
        std::fs::write(
            root.join(rel).join("nested/target/local.rs"),
            "even tracked build output is not source",
        )
        .unwrap();
        let huge = root.join(rel).join("huge.rs");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        for path in [
            rel.join("mod.rs"),
            rel.join("out/Cargo.toml"),
            rel.join("in"),
            rel.join("huge.rs"),
            rel.join("nested/target/local.rs"),
        ] {
            git(&["add", "-f", "--", path.to_str().unwrap()]);
        }
        let mirror = Mirror {
            target: None,
            prefix: d.join("machine").display().to_string(),
        };
        for cwd in [&root, &root.join("tests")] {
            let full = Command::new("git")
                .args(["ls-files", "-co", "--exclude-standard", "-z"])
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(full.status.success());
            assert_eq!(
                target_source_filters(cwd),
                target_filters_from_listing(cwd, &full.stdout)
            );
        }
        let dst = PathBuf::from(mirror.remote(&root));
        std::fs::create_dir_all(dst.join("target/debug")).unwrap();
        std::fs::create_dir_all(dst.join(rel).join("nested/target")).unwrap();
        std::fs::write(dst.join("target/debug/warm"), "root cache stays warm").unwrap();
        std::fs::write(
            dst.join(rel).join("nested/target/warm"),
            "nested cache stays warm",
        )
        .unwrap();
        std::fs::write(dst.join(rel).join("stale.rs"), "stale source").unwrap();

        mirror.rsync(&root).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join(rel).join("mod.rs")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join(rel).join("out/Cargo.toml")).unwrap(),
            "source fixture"
        );
        assert_eq!(
            std::fs::read_link(dst.join(rel).join("in")).unwrap(),
            Path::new("mod.rs")
        );
        assert_eq!(
            std::fs::read_to_string(dst.join("normal.rs")).unwrap(),
            "normal source"
        );
        for absent in [
            "private.rs",
            "password.secret",
            "huge.rs",
            "stale.rs",
            "nested/target/local.rs",
        ] {
            assert!(
                !dst.join(rel).join(absent).exists(),
                "unexpected transfer: {absent}"
            );
        }
        assert!(!dst.join("target/debug/local").exists());
        assert_eq!(
            std::fs::read_to_string(dst.join("target/debug/warm")).unwrap(),
            "root cache stays warm"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join(rel).join("nested/target/warm")).unwrap(),
            "nested cache stays warm"
        );

        let source = root.join(rel).join("mod.rs");
        let modified = std::fs::metadata(&source).unwrap().modified().unwrap();
        std::fs::write(&source, "NEXT!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        mirror.rsync_with(&root, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join(rel).join("mod.rs")).unwrap(),
            "NEXT!"
        );
        std::fs::remove_file(&source).unwrap();
        mirror.rsync(&root).unwrap();
        assert!(
            !dst.join(rel).join("mod.rs").exists(),
            "deleted tracked source survived bulk sync"
        );
        assert!(dst.join("target/debug/warm").is_file());
        assert!(dst.join(rel).join("nested/target/warm").is_file());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The real case: cargo's testsuite fixtures under `.../target/`.
    #[test]
    #[ignore = "needs ~/justrust/toolchain/cargo"]
    fn jr_cargo_scan_keeps_target_fixtures() {
        let root = PathBuf::from(std::env::var("HOME").unwrap()).join("justrust/toolchain/cargo");
        let s = scan(&root).unwrap();
        let n = s
            .files
            .keys()
            .filter(|p| p.starts_with("tests/testsuite/cargo_add/target"))
            .count();
        assert!(n > 0, "cargo_add/target fixtures missing from the scan");
        assert!(!s.files.keys().any(|p| p.starts_with("target")));
    }

    #[test]
    fn diff_finds_changes_and_deletions() {
        let old: Manifest = [("a".into(), st(1)), ("b".into(), st(1))].into();
        let new: Manifest = [("a".into(), st(2)), ("c".into(), st(1))].into();
        let d = diff(&old, &new);
        assert_eq!(d.changed, vec![PathBuf::from("a"), PathBuf::from("c")]);
        assert_eq!(d.deleted, vec![PathBuf::from("b")]);
        assert!(diff(&new, &new).is_empty());
    }

    // Preserve the original lookup algorithm as an independent exact oracle.
    fn lookup_diff(old: &Manifest, new: &Manifest) -> Diff {
        Diff {
            spelling_changed: new.keys().any(|p| {
                old.get_key_value(p)
                    .is_some_and(|(q, _)| q.as_os_str() != p.as_os_str())
            }),
            changed: new
                .iter()
                .filter(|(path, stamp)| old.get(*path) != Some(*stamp))
                .map(|(path, _)| path.clone())
                .collect(),
            deleted: old
                .keys()
                .filter(|path| !new.contains_key(*path))
                .cloned()
                .collect(),
        }
    }

    #[test]
    fn spelling_only_change_invalidates_receipt_without_transferring_files() {
        let old = Manifest::from([(PathBuf::from("src//lib.rs"), st(1))]);
        let new = Manifest::from([(PathBuf::from("src/lib.rs"), st(1))]);
        let result = diff(&old, &new);
        assert!(result.is_empty());
        assert!(result.spelling_changed);
        assert_eq!(result, lookup_diff(&old, &new));
    }

    #[test]
    fn diff_exhaustive_ordered_manifest_oracle() {
        let original = st(1);
        let stamps = [
            None,
            Some(original),
            Some(Stamp {
                mtime_ns: 2,
                ..original
            }),
            Some(Stamp {
                size: original.size + 1,
                ..original
            }),
            Some(Stamp {
                mode: original.mode ^ 0o111,
                ..original
            }),
            Some(UNKNOWN),
            Some(Stamp {
                mtime_ns: i128::MIN,
                size: u64::MAX,
                mode: u32::MAX,
            }),
        ];
        let paths = ["a", "a/child", "z"];
        let manifests: Vec<Manifest> = (0..stamps.len().pow(paths.len() as u32))
            .map(|mut state| {
                paths
                    .iter()
                    .filter_map(|path| {
                        let stamp = stamps[state % stamps.len()];
                        state /= stamps.len();
                        stamp.map(|stamp| (PathBuf::from(path), stamp))
                    })
                    .collect()
            })
            .collect();
        for old in &manifests {
            for new in &manifests {
                assert_eq!(
                    diff(old, new),
                    lookup_diff(old, new),
                    "old={old:?}, new={new:?}"
                );
            }
        }
    }

    /// Focused local diagnostic, not the session-weighted performance gate.
    #[test]
    #[ignore = "measures a real local source manifest; run with --ignored --nocapture"]
    fn diff_real_manifest_diagnostic() {
        use std::hint::black_box;
        use std::time::Instant;

        let root = std::env::var_os("JUSTRUST_DIFF_BENCH_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let old = scan(&root).unwrap().files;
        assert!(!old.is_empty());
        let mut sparse = old.clone();
        for (index, stamp) in sparse.values_mut().enumerate() {
            if index % 257 == 0 {
                stamp.mode ^= 0o111;
            }
        }
        let mut churn = sparse.clone();
        for path in old.keys().step_by(1021) {
            churn.remove(path);
        }
        churn.insert(PathBuf::from("justrust-diagnostic-added.rs"), UNKNOWN);
        for (case, new) in [
            ("unchanged", &old),
            ("sparse-mode", &sparse),
            ("add-delete", &churn),
        ] {
            assert_eq!(diff(&old, new), lookup_diff(&old, new));
            let measure = |implementation: fn(&Manifest, &Manifest) -> Diff| {
                let mut samples = Vec::new();
                for _ in 0..7 {
                    let start = Instant::now();
                    black_box(implementation(black_box(&old), black_box(new)));
                    samples.push(start.elapsed().as_nanos());
                }
                samples.sort_unstable();
                samples[samples.len() / 2]
            };
            println!(
                "manifest_diff case={case} old={} new={} lookup_median_ns={} diff_median_ns={}",
                old.len(),
                new.len(),
                measure(lookup_diff),
                measure(diff),
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn full_mirror_invalidates_before_seeding_without_disclosing_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("a mirror's root");
        let run = || {
            Command::new("sh")
                .arg("-c")
                .arg(full_mirror_script(root.to_str().unwrap()))
                .output()
                .unwrap()
        };
        assert_eq!(run().stdout, b"seed");
        std::fs::create_dir(root.join("target")).unwrap();
        let protected = root.join("target/output");
        std::fs::write(&protected, b"warm").unwrap();
        crate::remote_checkpoint::write(&root, "old").unwrap();
        let token = root.join(crate::remote_checkpoint::TOKEN_FILE);
        let out = run();
        assert!(out.status.success() && out.stdout == b"seed");
        assert!(!token.exists());
        std::fs::write(root.join(".hidden\nsource"), []).unwrap();
        crate::remote_checkpoint::write(&root, "again").unwrap();
        let out = run();
        assert!(out.status.success() && out.stdout.is_empty());
        assert!(!token.exists());
        assert_eq!(std::fs::read(protected).unwrap(), b"warm");
        std::fs::create_dir(&token).unwrap();
        assert_eq!(run().status.code(), Some(2));
        std::fs::rename(root.join(".justrust"), root.join("aside")).unwrap();
        std::os::unix::fs::symlink("aside", root.join(".justrust")).unwrap();
        assert_eq!(run().status.code(), Some(2));
    }

    // Runs `sh` scripts.
    #[cfg(unix)]
    #[test]
    fn prepare_script_fallback_chain() {
        let d = std::env::temp_dir().join(format!("jr-prep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = d.join("log");
        // A fake sudo that records what it was asked and runs it, and a
        // fake jcode-mkdir that creates the directory.
        let script = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            crate::sys::set_mode(&p, 0o755).unwrap();
            p
        };
        script(
            "sudo",
            &format!(
                "[ \"$1\" = -n ] && shift; echo \"sudo $*\" >> {}; exec \"$@\"",
                log.display()
            ),
        );
        let wrapper = script("jcode-mkdir", "mkdir -p \"$1\"");
        let run = |target: &Path, wrapper: &Path| {
            let _ = std::fs::remove_file(&log);
            let ok = Command::new("sh")
                .arg("-c")
                .arg(prepare_script_with(
                    &target.display().to_string(),
                    &wrapper.display().to_string(),
                ))
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                )
                .status()
                .unwrap()
                .success();
            (ok, std::fs::read_to_string(&log).unwrap_or_default())
        };
        // Writable parent: plain mkdir, no sudo. Spaces and quotes survive.
        let plain = d.join("it's a dir/x");
        assert_eq!(run(&plain, &wrapper), (true, String::new()));
        assert!(plain.is_dir());
        // A prior frozen-source sync may leave our receiver root read-only.
        // Recover owner write permission without sudo or broadening other bits.
        crate::sys::set_mode(&plain, 0o500).unwrap();
        assert_eq!(run(&plain, &wrapper), (true, String::new()));
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&plain).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        // Read-only parent: mkdir fails, the wrapper runs under sudo.
        let ro = d.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        crate::sys::set_mode(&ro, 0o555).unwrap();
        let target = ro.join("proj");
        // As root (CI containers) mkdir succeeds anyway: nothing to check.
        if Command::new("mkdir")
            .arg(&target)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            std::fs::remove_dir(&target).unwrap();
        } else {
            let (ok, log1) = run(&target, &bin.join("missing"));
            // No wrapper: the general sudo install fallback runs (and fails
            // here since the fake sudo is not root).
            assert!(!ok);
            assert!(log1.contains("sudo install -d"), "{log1}");
            crate::sys::set_mode(&ro, 0o755).unwrap();
            // With the wrapper present it is tried first. Make the parent
            // writable only for the wrapper by letting it chmod.
            crate::sys::set_mode(&ro, 0o555).unwrap();
            let wrapper2 = script(
                "jcode-mkdir2",
                "chmod 755 \"$(dirname \"$1\")\" && mkdir -p \"$1\"",
            );
            let (ok, log2) = run(&target, &wrapper2);
            assert!(ok, "{log2}");
            assert!(
                log2.starts_with(&format!("sudo {}", wrapper2.display())),
                "{log2}"
            );
            assert!(!log2.contains("install -d"), "{log2}");
            assert!(target.is_dir());
        }
        crate::sys::set_mode(&ro, 0o755).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn bulk_manifest_matches_ordered_insertions() {
        let choices: Vec<_> = ["a", "b"]
            .into_iter()
            .flat_map(|key| {
                [
                    UNKNOWN,
                    Stamp {
                        mtime_ns: 1,
                        size: 3,
                        mode: 0o644,
                    },
                    Stamp {
                        mtime_ns: -7,
                        size: 9,
                        mode: 0o755,
                    },
                ]
                .into_iter()
                .map(move |stamp| (PathBuf::from(key), stamp))
            })
            .collect();
        for len in 0..=4 {
            for mut n in 0..choices.len().pow(len) {
                let rows: Vec<_> = (0..len)
                    .map(|_| {
                        let row = choices[n % choices.len()].clone();
                        n /= choices.len();
                        row
                    })
                    .collect();
                let mut expected = Manifest::new();
                for (path, stamp) in &rows {
                    expected.insert(path.clone(), *stamp);
                }
                assert_eq!(manifest_from_observed_files(rows), expected);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn fresh_scan_observes_deletes_modes_symlinks_and_size_changes() {
        let d = std::env::temp_dir().join(format!("jr-scan-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&d)
                .status()
                .unwrap()
                .success()
        );
        for name in ["deleted", "mode", "replaced", "large"] {
            std::fs::write(d.join(name), "x").unwrap();
        }
        assert!(
            Command::new("git")
                .args(["add", "."])
                .current_dir(&d)
                .status()
                .unwrap()
                .success()
        );
        let initial = scan(&d).unwrap();
        assert_eq!(initial.files.len(), 4);
        std::fs::remove_file(d.join("deleted")).unwrap();
        crate::sys::set_mode(&d.join("mode"), 0o755).unwrap();
        std::fs::write(d.join("mode"), "longer").unwrap();
        std::fs::remove_file(d.join("replaced")).unwrap();
        std::os::unix::fs::symlink("missing", d.join("replaced")).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(d.join("large"))
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        let changed = scan(&d).unwrap();
        assert_eq!(changed.files.len(), 1);
        let stamp = changed.files.get(Path::new("mode")).unwrap();
        assert_eq!(stamp.mode, 0o755);
        assert_eq!(stamp.size, 6);
        assert_eq!(changed.oversized, vec![PathBuf::from("large")]);
        std::fs::write(d.join("large"), "small").unwrap();
        let recovered = scan(&d).unwrap();
        assert_eq!(recovered.files.len(), 2);
        assert!(recovered.oversized.is_empty());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn watch_dirs_include_all_ancestors_across_sibling_groups() {
        let root = Path::new("workspace");
        let mut m = Manifest::new();
        let stamp = Stamp {
            mtime_ns: 0,
            size: 0,
            mode: 0,
        };
        for file in [
            "root.rs",
            "src/a",
            "src/b",
            "src/m/n/x",
            "src/m/n/y",
            "src/z",
            "tests/unit/t",
        ] {
            m.insert(PathBuf::from(file), stamp);
        }
        let expected = ["src", "src/m", "src/m/n", "tests", "tests/unit"]
            .into_iter()
            .map(|p| root.join(p))
            .chain(std::iter::once(root.to_path_buf()))
            .collect();
        assert_eq!(dirs(root, &m), expected);
    }

    #[test]
    fn scan_skips_target_and_big_files() {
        let d = std::env::temp_dir().join(format!("jr-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("target/debug")).unwrap();
        std::fs::write(d.join("src/lib.rs"), "x").unwrap();
        std::fs::write(d.join("target/debug/out"), "x").unwrap();
        std::fs::write(d.join("big.bin"), vec![0u8; (MAX_FILE + 1) as usize]).unwrap();
        let s = scan(&d).unwrap();
        let m = s.files;
        let keys: Vec<_> = m.keys().cloned().collect();
        assert_eq!(keys, vec![PathBuf::from("src/lib.rs")]);
        assert_eq!(s.oversized, vec![PathBuf::from("big.bin")]);
        assert!(is_build_source(Path::new("src/lib.rs")));
        assert!(!is_build_source(Path::new("big.bin")));
        let ds = dirs(&d, &m);
        assert!(ds.contains(&d) && ds.contains(&d.join("src")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    // Runs `sh` scripts.
    #[cfg(unix)]
    #[test]
    fn gitignored_lockfiles_are_still_mirrored() {
        let d = std::env::temp_dir().join(format!("jr-scan-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&d)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(d.join(".gitignore"), "Cargo.lock\n*.log\n").unwrap();
        std::fs::write(d.join("Cargo.lock"), "lock").unwrap();
        std::fs::write(d.join("sub/Cargo.lock"), "lock").unwrap();
        std::fs::write(d.join("x.log"), "noise").unwrap();
        std::fs::write(d.join("lib.rs"), "x").unwrap();
        let keys: Vec<PathBuf> = scan(&d).unwrap().files.keys().cloned().collect();
        for want in ["Cargo.lock", "sub/Cargo.lock", "lib.rs", ".gitignore"] {
            assert!(keys.contains(&PathBuf::from(want)), "{want}: {keys:?}");
        }
        assert!(!keys.contains(&PathBuf::from("x.log")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn ignored_lockfile_discovery_matches_git_without_build_trees() {
        let d = std::env::temp_dir().join(format!("jr-scan-ignored-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&d)
                .output()
                .unwrap();
            assert!(out.status.success(), "{:?}", out.stderr);
            out
        };
        git(&["init", "-q"]);
        std::fs::write(
            d.join(".gitignore"),
            "Cargo.lock\ncache/\ntarget/\n.justrust/\n*.log\n",
        )
        .unwrap();
        for rel in [
            "Cargo.lock",
            "sub/Cargo.lock",
            "cache/nested/Cargo.lock",
            "cache/target/deep/Cargo.lock",
            "target/deep/Cargo.lock",
            ".justrust/Cargo.lock",
            "cache/.justrust/Cargo.lock",
            "cache/private.log",
        ] {
            let path = d.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "fixture").unwrap();
        }
        let oracle = git(&[
            "ls-files",
            "-o",
            "-i",
            "--exclude-standard",
            "-z",
            "--",
            "Cargo.lock",
            "**/Cargo.lock",
        ]);
        let expected: BTreeSet<_> = oracle
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| PathBuf::from(String::from_utf8_lossy(p).into_owned()))
            .filter(|p| !skip(p))
            .collect();
        let actual: BTreeSet<_> = ignored_lockfiles(&d).into_iter().collect();
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 3);
        let scanned = scan(&d).unwrap();
        assert!(actual.iter().all(|p| scanned.files.contains_key(p)));
        assert!(!scanned.files.contains_key(Path::new("cache/private.log")));
        std::fs::remove_file(d.join("cache/nested/Cargo.lock")).unwrap();
        assert!(!ignored_lockfiles(&d).contains(&PathBuf::from("cache/nested/Cargo.lock")));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn ignored_lockfile_thread_failures_rescan_fresh() {
        let d =
            std::env::temp_dir().join(format!("jr-scan-thread-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&d)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(d.join(".gitignore"), "Cargo.lock\n").unwrap();
        std::fs::write(d.join("Cargo.lock"), "fresh").unwrap();
        let expected = vec![PathBuf::from("Cargo.lock")];
        assert_eq!(
            complete_ignored_lockfiles(&d, Err(std::io::Error::other("injected spawn failure"))),
            expected
        );
        std::thread::scope(|scope| {
            let pending = std::thread::Builder::new()
                .spawn_scoped(scope, || panic!("injected worker failure"));
            assert_eq!(complete_ignored_lockfiles(&d, pending), expected);
        });
        std::fs::remove_file(d.join("Cargo.lock")).unwrap();
        assert!(
            complete_ignored_lockfiles(&d, Err(std::io::Error::other("injected spawn failure")))
                .is_empty()
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    #[ignore = "compares fresh Git discovery scheduling on a real source tree"]
    fn concurrent_discovery_diagnostic() {
        use std::time::Instant;
        let root = std::env::var_os("JUSTRUST_SCAN_BENCH_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let list = || {
            let out = Command::new("git")
                .args(["ls-files", "-co", "--exclude-standard", "-z"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success());
            out.stdout
        };
        let mut serial_times = Vec::new();
        let mut parallel_times = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            let serial_list = list();
            let serial_locks = ignored_lockfiles(&root);
            serial_times.push(start.elapsed().as_nanos());
            let start = Instant::now();
            let (parallel_list, parallel_locks) =
                discover_source_entries(&root, &JustrustIgnore::load(&root));
            let parallel_list = parallel_list.unwrap();
            assert!(parallel_list.status.success());
            parallel_times.push(start.elapsed().as_nanos());
            assert_eq!(serial_list, parallel_list.stdout);
            assert_eq!(serial_locks, parallel_locks);
        }
        serial_times.sort_unstable();
        parallel_times.sort_unstable();
        println!(
            "fresh_discovery serial_median_ns={} parallel_median_ns={} samples=7",
            serial_times[3], parallel_times[3]
        );
    }

    /// Read-only focused diagnostic, not a substitute for bench/suite.py.
    #[test]
    #[ignore = "profiles the complete local vendored source tree"]
    fn scan_phase_diagnostic() {
        use std::hint::black_box;
        use std::time::Instant;

        let root = std::env::var_os("JUSTRUST_SCAN_BENCH_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let start = Instant::now();
        let listed = Command::new("git")
            .args(["ls-files", "-co", "--exclude-standard", "-z"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(listed.status.success());
        let mut rels: Vec<PathBuf> = listed
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| PathBuf::from(String::from_utf8_lossy(p).into_owned()))
            .collect();
        let listed_ns = start.elapsed().as_nanos();
        let start = Instant::now();
        for lock in ignored_lockfiles(&root) {
            if !rels.contains(&lock) {
                rels.push(lock);
            }
        }
        let locks_ns = start.elapsed().as_nanos();
        let listed_count = rels.len();
        let start = Instant::now();
        let rels: Vec<_> = rels
            .into_iter()
            .filter(|rel| !skip_listed(&root, rel))
            .collect();
        let filter_ns = start.elapsed().as_nanos();
        let start = Instant::now();
        let mut entries = Vec::new();
        let mut oversized = Vec::new();
        for rel in rels {
            let full = root.join(&rel);
            let Ok(md) = std::fs::symlink_metadata(&full) else {
                continue;
            };
            if !md.file_type().is_file() {
                continue;
            }
            if md.len() > MAX_FILE {
                oversized.push(rel);
                continue;
            }
            let (seconds, nanos) = crate::sys::mtime(&md);
            entries.push((
                rel,
                Stamp {
                    mtime_ns: seconds as i128 * 1_000_000_000 + nanos as i128,
                    size: md.len(),
                    mode: crate::sys::mode(&md, &full) & 0o777,
                },
            ));
        }
        let stat_ns = start.elapsed().as_nanos();
        let mut insertion_samples = Vec::new();
        let mut bulk_samples = Vec::new();
        for _ in 0..7 {
            let rows = entries.clone();
            let start = Instant::now();
            let mut inserted = Manifest::new();
            for (path, stamp) in rows {
                inserted.insert(path, stamp);
            }
            insertion_samples.push(start.elapsed().as_nanos());
            let rows = entries.clone();
            let start = Instant::now();
            let bulk = manifest_from_observed_files(rows);
            bulk_samples.push(start.elapsed().as_nanos());
            assert_eq!(inserted, bulk);
            black_box((inserted, bulk));
        }
        insertion_samples.sort_unstable();
        bulk_samples.sort_unstable();
        println!(
            "scan_phases listed={listed_count} files={} oversized={} git_listing_ns={listed_ns} ignored_locks_ns={locks_ns} filter_ns={filter_ns} stat_ns={stat_ns} insertion_median_ns={} bulk_median_ns={}",
            entries.len(),
            oversized.len(),
            insertion_samples[3],
            bulk_samples[3]
        );
        for iteration in 0..3 {
            let start = Instant::now();
            let actual = scan(&root).unwrap();
            println!(
                "scan_whole iteration={iteration} files={} oversized={} elapsed_ns={}",
                actual.files.len(),
                actual.oversized.len(),
                start.elapsed().as_nanos()
            );
        }
    }

    /// Read-only focused diagnostic, not a substitute for bench/suite.py.
    #[test]
    #[ignore = "set JUSTRUST_SCAN_BENCH_ROOT to a representative source tree"]
    fn representative_source_scan() {
        let root = PathBuf::from(std::env::var_os("JUSTRUST_SCAN_BENCH_ROOT").unwrap());
        let mut expected = None;
        for iteration in 0..5 {
            let start = std::time::Instant::now();
            let scan = scan(&root).unwrap();
            eprintln!(
                "source scan {iteration}: {:.3}s, {} files, {} oversized",
                start.elapsed().as_secs_f64(),
                scan.files.len(),
                scan.oversized.len()
            );
            if let Some((files, oversized)) = &expected {
                assert_eq!(&scan.files, files, "source tree changed during diagnostic");
                assert_eq!(&scan.oversized, oversized);
            }
            expected = Some((scan.files, scan.oversized));
        }
    }

    #[test]
    fn origin_urls_become_anonymous_https_or_nothing() {
        let a = |u: &str| anonymous_https(u);
        assert_eq!(
            a("https://github.com/o/r.git").as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(
            a("git@github.com:o/r.git").as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(
            a("ssh://git@github.com:22/o/r").as_deref(),
            Some("https://github.com/o/r")
        );
        // Credentials never leave this machine.
        assert_eq!(a("https://tok@github.com/o/r"), None);
        assert_eq!(a("https://u:p@github.com/o/r"), None);
        for u in ["/srv/r.git", "file:///r", "http://h/r", "https://h/o/r'x"] {
            assert_eq!(a(u), None, "{u}");
        }
    }

    #[cfg_attr(windows, ignore)]
    #[test]
    fn seeds_an_empty_mirror_from_git_then_never_over_sources() {
        let d = std::env::temp_dir().join(format!("jr-gitseed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let src = d.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&src)
                .output()
                .unwrap();
            assert!(o.status.success(), "{args:?}: {o:?}");
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(src.join("sub/lib.rs"), "committed").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "x"]);
        let head = git(&["rev-parse", "HEAD"]);
        let m = Mirror {
            target: None,
            prefix: d.join("machine").display().to_string(),
        };
        let root = d.join("ws");
        let dst = PathBuf::from(m.remote(&root));
        std::fs::create_dir_all(dst.join("target")).unwrap();
        let url = src.display().to_string();
        assert!(m.seed_from_url(&root, &url, &head));
        assert_eq!(
            std::fs::read_to_string(dst.join("sub/lib.rs")).unwrap(),
            "committed"
        );
        assert!(!dst.join(".git").exists());
        // An unknown commit falls back to the default branch.
        let _ = std::fs::remove_dir_all(dst.join("sub"));
        assert!(m.seed_from_url(&root, &url, &"0".repeat(40)));
        assert!(dst.join("sub/lib.rs").is_file());
        // Never over a mirror that already holds sources.
        std::fs::write(dst.join("sub/lib.rs"), "synced").unwrap();
        assert!(!m.seed_from_url(&root, &url, &head));
        assert_eq!(
            std::fs::read_to_string(dst.join("sub/lib.rs")).unwrap(),
            "synced"
        );
        // An unreachable origin is no seed, not an error.
        let other = d.join("ws2");
        std::fs::create_dir_all(m.remote(&other)).unwrap();
        assert!(!m.seed_from_url(&other, &d.join("nope").display().to_string(), &head));
        let _ = std::fs::remove_dir_all(&d);
    }

    // Mirrors are unix paths on the machine: a Windows path (`C:\..`)
    // under a local prefix is not a valid file name there.
    #[cfg_attr(windows, ignore)]
    #[test]
    fn seeds_from_worktree_then_clone_and_copies_sources_only() {
        let d = std::env::temp_dir().join(format!("jr-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let o = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(o.status.success(), "{args:?}: {o:?}");
        };
        let (main, wt, clone, other) = (
            d.join("main"),
            d.join("wt"),
            d.join("clone"),
            d.join("other"),
        );
        for r in [&main, &other] {
            std::fs::create_dir_all(r).unwrap();
            git(r, &["init", "-q"]);
            std::fs::write(r.join("lib.rs"), r.display().to_string()).unwrap();
            git(r, &["add", "."]);
            git(r, &["commit", "-qm", "x"]);
        }
        git(
            &main,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        );
        git(
            &d,
            &[
                "clone",
                "-q",
                main.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let all = vec![other.clone(), clone.clone(), main.clone()];
        assert_eq!(
            pick_seeds(&wt, &all, |path| path == clone),
            [main.clone(), clone.clone()]
        );
        assert_eq!(
            pick_seed(&wt, &[other.clone(), clone.clone()]),
            Some(clone.clone())
        );
        assert_eq!(pick_seed(&other, &all[1..]), None);
        assert_eq!(pick_seed(&d.join("nogit"), &all), None);

        // A local "machine": mirrors under a prefix.
        let m = Mirror {
            target: None,
            prefix: d.join("machine").display().to_string(),
        };
        let (src, dst) = (PathBuf::from(m.remote(&main)), PathBuf::from(m.remote(&wt)));
        std::fs::create_dir_all(src.join("target")).unwrap();
        std::fs::write(src.join("lib.rs"), "seed").unwrap();
        std::fs::write(src.join("target/big"), "x").unwrap();
        std::fs::create_dir_all(dst.join("target")).unwrap();
        assert!(m.seed(&wt, &main));
        assert_eq!(std::fs::read_to_string(dst.join("lib.rs")).unwrap(), "seed");
        assert!(!dst.join("target/big").exists());
        // Never over an existing mirror. The seed hard-links unchanged
        // sources, and sources are replaced (temp file, rename), never
        // rewritten in place, so a seeded file keeps its content.
        std::fs::write(src.join("lib.rs.tmp"), "newer").unwrap();
        std::fs::rename(src.join("lib.rs.tmp"), src.join("lib.rs")).unwrap();
        assert!(!m.seed(&wt, &main));
        assert_eq!(std::fs::read_to_string(dst.join("lib.rs")).unwrap(), "seed");

        // Checksum sync after a seed: a same-size, same-mtime edit still
        // transfers, and matching files retain the receiver's mtime.
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("lib.rs"), "SEED").unwrap();
        std::fs::write(wt.join("same.rs"), "same").unwrap();
        std::fs::write(dst.join("same.rs"), "same").unwrap();
        let mt = std::fs::metadata(dst.join("lib.rs"))
            .unwrap()
            .modified()
            .unwrap();
        for f in ["lib.rs", "same.rs"] {
            std::fs::File::options()
                .write(true)
                .open(wt.join(f))
                .unwrap()
                .set_modified(mt)
                .unwrap();
        }
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        std::fs::File::options()
            .write(true)
            .open(dst.join("same.rs"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(m.rsync_with(&wt, true).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(dst.join("lib.rs")).unwrap(), "SEED");
        assert_eq!(
            std::fs::metadata(dst.join("same.rs"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn pick_seeds_falls_back_to_cargo_manifest_for_archives_and_fresh_git_repos() {
        let d = std::env::temp_dir().join(format!("jr-seed-cargo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (orig, archive, edited, unrelated) = (
            d.join("orig"),
            d.join("archive"),
            d.join("edited"),
            d.join("unrelated"),
        );
        for p in [&orig, &archive, &edited, &unrelated] {
            std::fs::create_dir_all(p).unwrap();
        }
        let manifest = "[workspace]\nmembers = [\"crates/foo\", \"crates/bar\"]\n\n[package]\nname = \"my-app\"\nversion = \"0.1.0\"\n";
        let edited_manifest = "[workspace]\nmembers = [\"crates/foo\", \"crates/bar\", \"crates/baz\"]\n\n[package]\nname = \"my-app\"\nversion = \"0.2.0\"\n";
        let other_manifest = "[workspace]\nmembers = [\"crates/*\"]\n\n[package]\nname = \"totally-different\"\nversion = \"0.1.0\"\n";
        std::fs::write(orig.join("Cargo.toml"), manifest).unwrap();
        std::fs::write(archive.join("Cargo.toml"), manifest).unwrap();
        std::fs::write(edited.join("Cargo.toml"), edited_manifest).unwrap();
        std::fs::write(unrelated.join("Cargo.toml"), other_manifest).unwrap();

        let nested = archive.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("Cargo.toml"), manifest).unwrap();
        std::fs::write(d.join("Cargo.toml"), manifest).unwrap();
        let candidates = [
            unrelated.clone(),
            edited.clone(),
            orig.clone(),
            orig.clone(),
            d.clone(),
            archive.clone(),
            nested,
            d.join("missing"),
        ];
        let seeds = pick_seeds(&archive, &candidates, |path| path == edited);
        assert_eq!(seeds, vec![orig.clone(), edited.clone()]);
        assert!(pick_seeds(&unrelated, &[orig, edited], |_| ()).is_empty());

        let _ = std::fs::remove_dir_all(&d);
    }

    // A local "machine" mirrors under a prefix, and a Windows drive path
    // under a local prefix is not a valid file name there.
    #[cfg_attr(windows, ignore)]
    #[test]
    fn justrustignore_excludes_tracked_and_untracked_trees_from_scan_and_rsync() {
        let d = std::env::temp_dir().join(format!("jr-ignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let src = d.join("src_repo");
        let dst = d.join("dst_mirror");
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::create_dir_all(src.join("toolchain/rustc")).unwrap();
        std::fs::create_dir_all(src.join("bench/results")).unwrap();
        std::fs::write(
            src.join(".justrustignore"),
            "# comment\n/toolchain/\n/bench/results/\n*.tmp\n",
        )
        .unwrap();
        std::fs::write(src.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(src.join("src/scratch.tmp"), "ignored\n").unwrap();
        std::fs::write(src.join("toolchain/rustc/big.rs"), "ignored\n").unwrap();
        std::fs::write(src.join("bench/results/out.json"), "{}\n").unwrap();

        let scanned = scan(&src).unwrap();
        assert!(scanned.files.contains_key(Path::new("src/lib.rs")));
        assert!(
            !scanned
                .files
                .contains_key(Path::new("toolchain/rustc/big.rs"))
        );
        assert!(
            !scanned
                .files
                .contains_key(Path::new("bench/results/out.json"))
        );
        assert!(!scanned.files.contains_key(Path::new("src/scratch.tmp")));

        let mirror = Mirror {
            target: None,
            prefix: dst.display().to_string(),
        };
        mirror.prepare(&src).unwrap();
        mirror.rsync_with(&src, false).unwrap();
        let remote = PathBuf::from(mirror.remote(&src));
        assert!(remote.join("src/lib.rs").is_file());
        assert!(!remote.join("toolchain/rustc/big.rs").exists());
        assert!(!remote.join("bench/results/out.json").exists());
        assert!(!remote.join("src/scratch.tmp").exists());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn git_ls_files_uses_justrustignore_pathspecs_and_keeps_excluded_root_packages() {
        let d = std::env::temp_dir().join(format!("jr-git-ignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let repo = d.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("toolchain/cargo/src")).unwrap();
        std::fs::create_dir_all(repo.join("bench/results")).unwrap();
        std::fs::write(
            repo.join(".justrustignore"),
            "/toolchain/\n/bench/results/\n*.tmp\n",
        )
        .unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(repo.join("src/scratch.tmp"), "ignored\n").unwrap();
        std::fs::write(
            repo.join("toolchain/cargo/Cargo.toml"),
            "[package]\nname = \"c\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(repo.join("toolchain/cargo/src/lib.rs"), "pub fn c() {}\n").unwrap();
        std::fs::write(repo.join("bench/results/out.json"), "{}\n").unwrap();

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);

        let ignore = JustrustIgnore::load(&repo);
        assert_eq!(
            ignore.git_exclude_pathspecs(),
            vec![
                ":(exclude,literal)toolchain",
                ":(exclude,literal)bench/results",
            ]
        );

        let scanned = scan(&repo).unwrap();
        assert!(scanned.files.contains_key(Path::new("src/lib.rs")));
        assert!(
            !scanned
                .files
                .contains_key(Path::new("toolchain/cargo/src/lib.rs"))
        );
        assert!(
            !scanned
                .files
                .contains_key(Path::new("bench/results/out.json"))
        );
        assert!(!scanned.files.contains_key(Path::new("src/scratch.tmp")));

        // An excluded-root package inside `/toolchain/` has no `.justrustignore`
        // of its own, so scanning it directly still mirrors all its files.
        let sub = scan(&repo.join("toolchain/cargo")).unwrap();
        assert!(sub.files.contains_key(Path::new("Cargo.toml")));
        assert!(sub.files.contains_key(Path::new("src/lib.rs")));

        let _ = std::fs::remove_dir_all(&d);
    }
}
