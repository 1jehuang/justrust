//! Build a bounded, reproducible snapshot from the Git index and working tree.
//! Git selects paths only. Never invoke Cargo, filters or project hooks here.

use super::sha256;
use crate::remote_sync::JustrustIgnore;
use anyhow::{Context, Result, bail, ensure};
use base64::prelude::*;
use flate2::{Compression, write::GzEncoder};
use serde::Serialize;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;

const MAX_FILES: usize = 8192;
const MAX_SOURCE: usize = 64 << 20;
const MAX_LISTING: usize = 8 << 20;
const MAX_IGNORE: usize = 1 << 20;
// `macos-link xcode` talks to a different, versioned native finisher.
const XCODE_MAX_JSON: usize = 16 << 20;
const XCODE_MAX_GZIP: usize = 2 << 20;

pub(crate) struct Snapshot {
    pub paths: Vec<String>,
    pub expanded: usize,
    pub gzip: Vec<u8>,
    pub sha256: String,
}

#[derive(Serialize)]
struct Source<'a> {
    schema: u8,
    files: Vec<Entry<'a>>,
}

#[derive(Serialize)]
struct Entry<'a> {
    path: &'a str,
    executable: bool,
    data: String,
}

pub(crate) fn tracked(root: &Path, jobs: &str) -> Result<Vec<u8>> {
    let mut git = Command::new("git");
    // No credentials, tracing, environment-selected worktree/index, lazy
    // network fetches, pager or project-supplied filesystem monitor.
    git.current_dir(root).env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            git.env(name, value);
        }
    }
    let mut child = git
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-z",
            "--cached",
            "--stage",
            "--",
            ".",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("{jobs} require git"))?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(MAX_LISTING as u64 + 1)
        .read_to_end(&mut bytes);
    let status = child.wait()?;
    read?;
    ensure!(bytes.len() <= MAX_LISTING, "Git file list exceeds 8 MiB");
    ensure!(status.success(), "{jobs} require a Git working tree");
    Ok(bytes)
}

pub(crate) fn eligible(path: &str) -> Result<bool> {
    ensure!(
        path.len() <= 512
            && !path.contains([':', '\\'])
            && !path.chars().any(super::unsafe_character)
            && path
                .split('/')
                .all(|p| !matches!(p, "" | "." | "..") && p.len() <= 255),
        "unsafe or oversized tracked source path"
    );
    let lower = path.to_ascii_lowercase();
    let mut cargo = false;
    for part in lower.split('/') {
        if matches!(
            part,
            ".git"
                | "target"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".justrust"
                | ".jcode"
                | ".netrc"
                | ".git-credentials"
                | ".npmrc"
                | ".pypirc"
                | ".docker"
                | ".kube"
                | "jcode-subscription.env"
                | "id_rsa"
                | "id_dsa"
                | "id_ecdsa"
                | "id_ed25519"
        ) || part.starts_with(".env")
            || (cargo && part.starts_with("credentials"))
            || [
                ".key",
                ".pem",
                ".p12",
                ".pfx",
                ".p8",
                ".ppk",
                ".jks",
                ".keystore",
            ]
            .iter()
            .any(|s| part.ends_with(s))
        {
            return Ok(false);
        }
        cargo = part == ".cargo";
    }
    Ok(true)
}

// Adjacent paths sorted component-wise are sufficient to detect file/dir
// prefix conflicts and directories differing only in case. The Mac guest
// also checks Unicode normalization and full case folding before writing.
pub(crate) fn check_paths(mut paths: Vec<&str>, label: &str) -> Result<()> {
    paths.sort_by_cached_key(|p| p.to_lowercase().replace('/', "\0"));
    for pair in paths.windows(2) {
        let mut a = pair[0].split('/');
        let mut b = pair[1].split('/');
        loop {
            let (Some(x), Some(y)) = (a.next(), b.next()) else {
                bail!("duplicate file or conflicting directory in {label}");
            };
            if x != y {
                ensure!(
                    x.to_lowercase() != y.to_lowercase(),
                    "case collision in {label}"
                );
                break;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn working_file(root: &Path, path: &str, _: bool) -> Result<Option<(File, u32)>> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;

    let mut current = File::open(root)?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let name = CString::new(part)?;
        let last = parts.peek().is_none();
        // Reject devices and FIFOs before opening. The subsequent open and
        // metadata checks are descriptor-relative even if a path is swapped.
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: current is live, name is a C string and stat is writable.
        if unsafe {
            libc::fstatat(
                current.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None); // Locally deleted tracked file.
            }
            return Err(error.into());
        }
        // SAFETY: fstatat initialized stat on success above.
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != if last { libc::S_IFREG } else { libc::S_IFDIR }
            || (last && stat.st_nlink != 1)
        {
            return Ok(None);
        }
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | libc::O_NOCTTY
            | if last { 0 } else { libc::O_DIRECTORY };
        // SAFETY: the directory descriptor and C string are live. No creation.
        let fd = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: successful openat returned a new owned descriptor.
        current = unsafe { File::from_raw_fd(fd) };
    }
    let meta = current.metadata()?;
    Ok((meta.is_file() && meta.nlink() == 1).then_some((current, meta.mode() & 0o777)))
}

#[cfg(windows)]
pub(crate) fn working_file(
    root: &Path,
    path: &str,
    executable: bool,
) -> Result<Option<(File, u32)>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, GetFileInformationByHandle,
    };

    let mut name = root.to_path_buf();
    let mut parents = Vec::new();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        ensure!(!part.ends_with([' ', '.']), "ambiguous Windows source path");
        name.push(part);
        // Pin parents against rename and reject junctions as well as symlinks.
        let file = match File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&name)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(None);
        }
        if parts.peek().is_none() && meta.is_file() {
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: file owns the handle and info is a writable output buffer.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let mode = if executable { 0o755 } else { 0o644 };
            return Ok((info.nNumberOfLinks == 1).then_some((file, mode)));
        }
        if !meta.is_dir() {
            return Ok(None);
        }
        parents.push(file);
    }
    Ok(None)
}

/// Use the same no-follow checks for a local exclusion file outside the index.
pub(crate) fn ignore_file(root: &Path) -> Result<Option<File>> {
    let name = ".justrustignore";
    if let Some((file, _)) = working_file(root, name, false)? {
        return Ok(Some(file));
    }
    match root.join(name).symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => bail!(".justrustignore must be a regular file, not a link"),
    }
}

/// Git selects paths, never bytes. Apply caller-specific exclusions before
/// opening anything, and require both Cargo inputs to survive all filtering.
pub(crate) fn visit<'a>(
    root: &Path,
    listing: &'a [u8],
    label: &str,
    include: impl Fn(&str) -> bool,
    mut add: impl FnMut(&'a str, u32, File) -> Result<()>,
) -> Result<()> {
    let mut manifest = false;
    let mut lock = false;
    visit_files(root, listing, label, include, |path, mode, file| {
        add(path, mode, file)?;
        manifest |= path == "Cargo.toml";
        lock |= path == "Cargo.lock";
        Ok(())
    })?;
    ensure!(
        manifest && lock,
        "run from a project with tracked, regular Cargo.toml and Cargo.lock files"
    );
    Ok(())
}

// Only the explicit project gates below may consume the raw no-follow walk.
fn visit_files<'a>(
    root: &Path,
    listing: &'a [u8],
    label: &str,
    include: impl Fn(&str) -> bool,
    mut add: impl FnMut(&'a str, u32, File) -> Result<()>,
) -> Result<()> {
    for record in listing.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let line =
            std::str::from_utf8(record).with_context(|| format!("{label} requires UTF-8 paths"))?;
        let (metadata, path) = line.split_once('\t').context("invalid Git file list")?;
        let (mode, _) = metadata.split_once(' ').context("invalid Git file mode")?;
        ensure!(
            metadata.ends_with(" 0"),
            "resolve Git conflicts before submitting"
        );
        if !matches!(mode, "100644" | "100755") || !eligible(path)? || !include(path) {
            continue; // Exclude gitlinks and indexed symlinks even if replaced locally.
        }
        let Some((file, mode)) = working_file(root, path, mode == "100755")? else {
            continue;
        };
        add(path, mode, file)?;
    }
    Ok(())
}

// A credential scanner can itself contain marker fragments, patterns for
// matching PEM labels and escaped, deliberately invalid examples. Fail
// closed on binary data, possible base64 bodies, or *any* other opener.
pub(crate) fn private_key(bytes: &[u8]) -> bool {
    use memchr::memmem;
    use regex::bytes::Regex;
    use std::sync::LazyLock;

    const BEGIN: &[u8] = b"-----BEGIN ";
    if memmem::find(bytes, BEGIN).is_none()
        || (memmem::find(bytes, b"PRIVATE KEY-----").is_none()
            && memmem::find(bytes, b"PGP PRIVATE KEY BLOCK-----").is_none())
    {
        return false;
    }
    static BODY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/]{48}").unwrap());
    if bytes.len() > 1 << 20 || std::str::from_utf8(bytes).is_err() || BODY.is_match(bytes) {
        return true;
    }
    // A quoted standalone delimiter used as an argument, never a pair
    // of delimiters around a payload or a header followed by a newline.
    static MARKER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^(?:[A-Z ]+|\{[a-z_]*\} ?)?PRIVATE KEY-----"[,)]"#).unwrap()
    });
    // Non-base64, tiny hyphenated placeholder between literal backslash-ns.
    static DUMMY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^PRIVATE KEY-----\\n[a-z]{1,10}-[a-z]{1,10}\\n-----END PRIVATE KEY-----\\n""#)
            .unwrap()
    });
    // A regex alternation of labels followed by a wildcard or another
    // alternative, not a literal key header.
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\((?:\?:)?[A-Z ]+(?:\|[A-Z ]+)+\)[? ]PRIVATE KEY-----(?:\.|\[|\|)").unwrap()
    });
    let has_end = memmem::find(bytes, b"-----END ").is_some();
    memmem::find_iter(bytes, BEGIN).any(|i| {
        let tail = &bytes[i + BEGIN.len()..];
        let tail = &tail[..tail.len().min(128)];
        let quoted = i > 0 && bytes[i - 1] == b'"';
        let literal = quoted
            && (tail.starts_with(b"\")")
                || DUMMY.is_match(tail)
                || (!has_end && MARKER.is_match(tail)));
        !literal && !PATTERN.is_match(tail)
    })
}

pub(crate) fn read_checked(
    file: File,
    path: &str,
    key: Option<&str>,
    limit: usize,
    too_large: &str,
    label: &str,
) -> Result<Vec<u8>> {
    // Avoid allocating the entire remaining budget for a known-oversize file.
    // The bounded read still catches a file growing after the descriptor stat.
    ensure!(file.metadata()?.len() <= limit as u64, "{too_large}");
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "{too_large}");
    let contains = |needle: &[u8]| memchr::memmem::find(&bytes, needle).is_some();
    ensure!(
        !key.is_some_and(|k| path.contains(k) || contains(k.as_bytes())) && !private_key(&bytes),
        "credential or private key detected in tracked source, refusing {label}"
    );
    Ok(bytes)
}

pub(super) fn capture(root: &Path, key: Option<&str>) -> Result<Snapshot> {
    pack(root, key, &tracked(root, "managed Mac jobs")?)
}

fn exclusions(root: &Path) -> Result<String> {
    // Include untracked rules. A linked, invalid or oversized policy must
    // fail closed rather than silently disclosing excluded files.
    let mut rules = String::new();
    if let Some(file) = ignore_file(root)? {
        file.take(MAX_IGNORE as u64 + 1)
            .read_to_string(&mut rules)
            .context("read .justrustignore as UTF-8")?;
        ensure!(rules.len() <= MAX_IGNORE, ".justrustignore exceeds 1 MiB");
    }
    Ok(rules)
}

// JRM2: gzip of magic, then [BE16 path bytes, u8 executable, BE32 file
// bytes, UTF-8 path, raw content] records, terminated by a zero path length.
// Both the service and guest can validate this without buffering a JSON tree
// or base64 copies. Only one file and the compressed snapshot are held here.
fn pack(root: &Path, key: Option<&str>, listing: &[u8]) -> Result<Snapshot> {
    let rules = exclusions(root)?;
    let ignore = JustrustIgnore::parse(&rules);
    let mut paths = Vec::new();
    let mut expanded = 0;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(b"JRM2")?;
    visit(
        root,
        listing,
        "Mac snapshot",
        |path| !ignore.matches(Path::new(path)),
        |path, mode, file| {
            ensure!(
                paths.len() < MAX_FILES,
                "Mac snapshot exceeds {MAX_FILES} files, exclude non-build files in .justrustignore"
            );
            let bytes = read_checked(
                file,
                path,
                key,
                MAX_SOURCE - expanded,
                "Mac snapshot exceeds 64 MiB of source, exclude non-build files in .justrustignore",
                "Mac snapshot",
            )?;
            ensure!(
                path != ".justrustignore" || bytes == rules.as_bytes(),
                ".justrustignore changed during capture, retry"
            );
            // eligible() bounds the encoded path at 512 bytes.
            encoder.write_all(&(path.len() as u16).to_be_bytes())?;
            encoder.write_all(&[u8::from(mode & 0o111 != 0)])?;
            encoder.write_all(&(bytes.len() as u32).to_be_bytes())?;
            encoder.write_all(path.as_bytes())?;
            encoder.write_all(&bytes)?;
            expanded += bytes.len();
            paths.push(path.to_owned());
            Ok(())
        },
    )?;
    check_paths(paths.iter().map(String::as_str).collect(), "Mac snapshot")?;
    encoder.write_all(&[0, 0])?;
    let gzip = encoder.finish()?;
    Ok(Snapshot {
        paths,
        expanded,
        sha256: sha256(&gzip),
        gzip,
    })
}

/// Capture only tracked working files under the current directory. Never use
/// the project argument as a filesystem path, Git pathspec or lookup root.
pub(crate) fn xcode(root: &Path, project: &str, key: Option<&str>) -> Result<Snapshot> {
    ensure!(
        project.len() <= 255
            && project.strip_suffix(".xcodeproj").is_some_and(|stem| {
                !stem.is_empty()
                    && !stem.starts_with(['-', '.', ' '])
                    && !stem.ends_with(' ')
                    && stem
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '))
            }),
        "select a single .xcodeproj in the current directory"
    );
    let listing = tracked(root, "Xcode snapshots")?;
    pack_xcode(
        root,
        key,
        &listing,
        &format!("{project}/project.pbxproj"),
        &exclusions(root)?,
    )
}

fn xcode_source(path: &str) -> bool {
    path.to_ascii_lowercase().split('/').all(|part| {
        !matches!(
            part,
            "deriveddata"
                | "xcuserdata"
                | "provisioning profiles"
                | ".appstoreconnect"
                | ".credentials"
                | "credentials"
                | "credentials.json"
                | "credentials.plist"
                | "credentials.toml"
        ) && ![
            ".xcuserstate",
            ".mobileprovision",
            ".provisionprofile",
            ".mobileconfig",
            ".keychain",
            ".keychain-db",
            ".cer",
            ".crt",
            ".der",
        ]
        .iter()
        .any(|suffix| part.ends_with(suffix))
    })
}

fn pack_xcode<'a>(
    root: &Path,
    key: Option<&str>,
    listing: &'a [u8],
    manifest: &str,
    rules: &str,
) -> Result<Snapshot> {
    let mut files = Vec::new();
    let mut remaining = XCODE_MAX_JSON;
    let add = |path: &'a str, mode: u32, file: File| {
        ensure!(files.len() < 4096, "Xcode snapshot exceeds 4096 files");
        let bytes = read_checked(
            file,
            path,
            key,
            remaining / 4 * 3,
            "Xcode snapshot exceeds 16 MiB JSON",
            "Mac snapshot",
        )?;
        ensure!(
            path != ".justrustignore" || bytes == rules.as_bytes(),
            ".justrustignore changed during capture, retry"
        );
        let data = BASE64_STANDARD.encode(bytes);
        remaining -= data.len();
        files.push(Entry {
            path,
            executable: mode & 0o111 != 0,
            data,
        });
        Ok(())
    };
    let ignore = JustrustIgnore::parse(rules);
    visit_files(
        root,
        listing,
        "Xcode snapshot",
        |path| xcode_source(path) && !ignore.matches(Path::new(path)),
        add,
    )?;
    ensure!(
        files.iter().any(|entry| entry.path == manifest),
        "the selected .xcodeproj requires a tracked, regular, non-excluded project.pbxproj"
    );
    check_paths(files.iter().map(|e| e.path).collect(), "Xcode snapshot")?;
    let paths = files.iter().map(|f| f.path.to_owned()).collect();
    let json = serde_json::to_vec(&Source { schema: 1, files })?;
    ensure!(
        json.len() <= XCODE_MAX_JSON,
        "Xcode snapshot exceeds 16 MiB JSON"
    );
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json)?;
    let gzip = encoder.finish()?;
    ensure!(
        gzip.len() <= XCODE_MAX_GZIP,
        "Xcode snapshot exceeds 2 MiB gzip"
    );
    Ok(Snapshot {
        paths,
        expanded: json.len(),
        sha256: sha256(&gzip),
        gzip,
    })
}
