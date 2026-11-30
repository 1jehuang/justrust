//! Exact, conservative external Rust dependency snapshots for resident compilation.
//! Unsupported inputs are errors so callers can fall back to ordinary compilation.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Structural screening only, never independent runtime admission.
pub mod proc_macro;
mod procfs;

pub const SCHEMA: u32 = 3;
pub const MAX_FILES: usize = 16384;
pub const MAX_TOTAL_BYTES: u64 = 4 << 30;
pub const MAX_MANIFEST_BYTES: usize = 8 << 20;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    schema: u32,
    externs: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    native_directories: Vec<PathBuf>,
    macro_loader_paths: Option<Vec<PathBuf>>,
    files: Vec<Input>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Input {
    path: PathBuf,
    bytes: u64,
    hash: String,
}

impl Manifest {
    /// Paths are eviction hints only, never proof that inputs remain unchanged.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|input| input.path.as_path())
    }

    pub fn directories(&self) -> impl Iterator<Item = &Path> {
        self.directories
            .iter()
            .chain(&self.native_directories)
            .map(PathBuf::as_path)
    }

    /// Returns a content identity only after validating this manifest against disk.
    pub fn key(&self) -> Result<String, String> {
        self.verify()?;
        Ok(blake3::hash(&self.encoded()?).to_hex().to_string())
    }

    /// Recaptures content and directory membership, not merely file metadata.
    pub fn verify(&self) -> Result<(), String> {
        if self.schema != SCHEMA || self.externs.is_empty() {
            return Err("unsupported or empty manifest".into());
        }
        self.encoded()?;
        if snapshot(
            self.externs.clone(),
            self.directories.clone(),
            self.native_directories.clone(),
            self.macro_loader_paths.clone(),
        )? != *self
        {
            return Err("dependency inputs changed".into());
        }
        Ok(())
    }

    fn encoded(&self) -> Result<Vec<u8>, String> {
        // A bounded writer prevents oversized deserialized manifests from causing
        // an additional unbounded allocation while validating their encoding.
        struct Bounded(Vec<u8>);
        impl std::io::Write for Bounded {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.len() >= MAX_MANIFEST_BYTES.saturating_sub(self.0.len()) {
                    return Err(std::io::Error::other("manifest budget exceeded"));
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut out = Bounded(Vec::new());
        serde_json::to_writer(&mut out, self).map_err(|e| e.to_string())?;
        Ok(out.0)
    }
}

/// Capture explicit extern files and every Rust artifact in dependency search paths.
/// Bare/name-only extern resolution is deliberately unsupported.
pub fn capture(args: &[String], cwd: &Path) -> Result<Option<Manifest>, String> {
    capture_inner(args, cwd, None)
}

/// Explicit fresh-helper policy. This does not authorize retaining typed queries,
/// macro expansions, or external metadata decoders. The caller must enforce those
/// lifetime gates and supply the compiler command's effective environment.
pub fn capture_with_macros(
    args: &[String],
    cwd: &Path,
    environment: &BTreeMap<OsString, OsString>,
) -> Result<Option<Manifest>, String> {
    for (key, value) in environment {
        if key
            .to_str()
            .is_some_and(|name| name.starts_with("LD_") && name != "LD_LIBRARY_PATH")
            && !value.is_empty()
        {
            return Err("unsupported dynamic loader environment".into());
        }
    }
    let mut paths = Vec::new();
    if let Some(value) = environment.get(std::ffi::OsStr::new("LD_LIBRARY_PATH"))
        && !value.is_empty()
    {
        for path in std::env::split_paths(value) {
            if paths.len() >= 128 {
                return Err("loader path budget exceeded".into());
            }
            paths.push(normalize(&cwd.join(path))?);
        }
    }
    capture_inner(args, cwd, Some(paths))
}

fn capture_inner(
    args: &[String],
    cwd: &Path,
    macro_loader_paths: Option<Vec<PathBuf>>,
) -> Result<Option<Manifest>, String> {
    let mut externs = Vec::new();
    let mut searches = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--extern" || arg == "-L" {
            i += 1;
            let value = args
                .get(i)
                .ok_or_else(|| format!("missing value for {arg}"))?;
            if arg == "--extern" {
                externs.push(value.as_str());
            } else {
                searches.push(value.as_str());
            }
        } else if let Some(value) = arg.strip_prefix("--extern=") {
            externs.push(value);
        } else if let Some(value) = arg.strip_prefix("-L") {
            searches.push(value);
        }
        i += 1;
    }
    if externs.is_empty() {
        return Ok(None);
    }
    let cwd = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(cwd)
    };
    let mut paths = Vec::new();
    let mut names = std::collections::BTreeMap::new();
    for value in externs {
        let (name, path) = value
            .split_once('=')
            .ok_or("extern requires explicit name=path")?;
        if name.is_empty()
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || path.is_empty()
        {
            return Err("malformed extern input".into());
        }
        let path = normalize(&cwd.join(path))?;
        if let Some(old) = names.insert(name, path.clone()) {
            // Native Cargo can pass a matching rlib/rmeta pair when metadata
            // is not embedded. Both files are owned inputs, not ambiguity.
            let paired = old.parent() == path.parent()
                && old.file_stem() == path.file_stem()
                && matches!(
                    (
                        old.extension().and_then(|s| s.to_str()),
                        path.extension().and_then(|s| s.to_str())
                    ),
                    (Some("rlib"), Some("rmeta")) | (Some("rmeta"), Some("rlib"))
                );
            if old != path && !paired {
                return Err("ambiguous extern name".into());
            }
        }
        paths.push(path);
    }
    let mut dirs = Vec::new();
    let mut native_dirs = Vec::new();
    for value in searches {
        let (path, target) = if let Some(path) = value.strip_prefix("dependency=") {
            (path, &mut dirs)
        } else if let Some(path) = value.strip_prefix("native=") {
            (path, &mut native_dirs)
        } else {
            return Err("unsupported library search kind".into());
        };
        if path.is_empty() {
            return Err("empty library search path".into());
        }
        target.push(normalize(&cwd.join(path))?);
    }
    snapshot(paths, dirs, native_dirs, macro_loader_paths).map(Some)
}

fn normalize(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("nonabsolute manifest path".into());
    }
    let mut out = PathBuf::new();
    // Inspect before removing '..', so symlink/.. cannot disguise traversal.
    for component in path.components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => {
                out.pop();
            }
            other => {
                out.push(other.as_os_str());
                let metadata =
                    fs::symlink_metadata(&out).map_err(|e| format!("{}: {e}", out.display()))?;
                if metadata.file_type().is_symlink() {
                    return Err("symlink dependency path".into());
                }
            }
        }
    }
    if out.to_str().is_none() {
        return Err("non UTF-8 dependency path".into());
    }
    Ok(out)
}

fn rust_artifact(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|x| x.to_str()),
        Some("rlib" | "rmeta")
    )
}

fn membership(
    dirs: &[PathBuf],
    native_dirs: &[PathBuf],
    macros: bool,
) -> Result<BTreeSet<PathBuf>, String> {
    let mut paths = BTreeSet::new();
    let mut entries = 0usize;
    for (dir, native) in dirs
        .iter()
        .map(|d| (d, false))
        .chain(native_dirs.iter().map(|d| (d, true)))
    {
        if normalize(dir)? != *dir || !fs::metadata(dir).map_err(|e| e.to_string())?.is_dir() {
            return Err("invalid dependency directory".into());
        }
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            entries += 1;
            if entries > MAX_FILES {
                return Err("file budget exceeded (directory entries)".into());
            }
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_symlink() {
                return Err("symlink in dependency directory".into());
            }
            // Build-script OUT_DIRs passed as `-L native=` routinely contain
            // build/include/src subdirectories that linkers never read.
            if native && kind.is_dir() {
                continue;
            }
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("non UTF-8 directory entry")?;
            if (matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("so" | "dylib" | "dll" | "lib")
            ) || name.contains(".so."))
                && (native || !macros || path.extension().is_none_or(|ext| ext != "so"))
            {
                return Err("dynamic/proc-macro dependency closure unsupported".into());
            }
            if native
                || rust_artifact(&path)
                || macros && path.extension().is_some_and(|ext| ext == "so")
            {
                if !kind.is_file() {
                    return Err("nonregular Rust artifact".into());
                }
                paths.insert(path);
                if paths.len() > MAX_FILES {
                    return Err("file budget exceeded".into());
                }
            }
        }
    }
    Ok(paths)
}

#[cfg(unix)]
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct StatStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
impl StatStamp {
    fn from_meta(m: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedInput {
    stamp: StatStamp,
    hash: String,
    dynamic_needed: Option<Vec<String>>,
    archive_checked: bool,
}

#[cfg(unix)]
const MAX_STAT_CACHE_ENTRIES: usize = 8192;

#[cfg(unix)]
struct StatCacheState {
    loaded_from: Option<PathBuf>,
    entries: BTreeMap<PathBuf, CachedInput>,
    dirty: bool,
}

#[cfg(unix)]
fn stat_cache() -> &'static Mutex<StatCacheState> {
    static CACHE: OnceLock<Mutex<StatCacheState>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(StatCacheState {
            loaded_from: None,
            entries: BTreeMap::new(),
            dirty: false,
        })
    })
}

#[cfg(unix)]
fn disk_cache_path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("JUSTRUST_CARGO_RESIDENT_DIR")?);
    let meta = fs::symlink_metadata(&dir).ok()?;
    use std::os::unix::fs::PermissionsExt;
    if !meta.is_dir() || meta.file_type().is_symlink() || (meta.permissions().mode() & 0o777) != 0o700 {
        return None;
    }
    Some(dir.join("stat-hash-cache-v1.json"))
}

#[cfg(unix)]
fn load_disk_cache_if_needed(state: &mut StatCacheState) {
    let Some(path) = disk_cache_path() else {
        return;
    };
    if state.loaded_from.as_ref() == Some(&path) {
        return;
    }
    state.loaded_from = Some(path.clone());
    if let Ok(bytes) = fs::read(&path)
        && bytes.len() <= 4 * 1024 * 1024
        && let Ok(loaded) = serde_json::from_slice::<BTreeMap<PathBuf, CachedInput>>(&bytes)
    {
        for (k, v) in loaded {
            if state.entries.len() >= MAX_STAT_CACHE_ENTRIES {
                break;
            }
            state.entries.entry(k).or_insert(v);
        }
    }
}

#[cfg(unix)]
fn flush_disk_cache_if_dirty() {
    let Ok(mut state) = stat_cache().lock() else {
        return;
    };
    if !state.dirty {
        return;
    }
    let Some(path) = disk_cache_path() else {
        state.dirty = false;
        return;
    };
    let Ok(encoded) = serde_json::to_vec(&state.entries) else {
        state.dirty = false;
        return;
    };
    state.dirty = false;
    drop(state);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, &encoded).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev()
            && a.ino() == b.ino()
            && a.len() == b.len()
            && a.mtime() == b.mtime()
            && a.mtime_nsec() == b.mtime_nsec()
            && a.ctime() == b.ctime()
            && a.ctime_nsec() == b.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len()
            && a.modified().ok() == b.modified().ok()
            && a.created().ok() == b.created().ok()
    }
}

// Cargo may publish dependency artifacts while a pipelined root starts. A
// failed observation is not an identity: discard it and recapture everything.
// Never retry a completed manifest mismatch or an unsupported input. Three
// attempts bound IO and preserve ordinary fail-open compilation under churn.
fn retry_unstable_snapshot<T>(mut attempt: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    for index in 0..3 {
        match attempt() {
            Err(error)
                if index < 2
                    && matches!(
                        error.as_str(),
                        "dependency membership changed during capture"
                            | "input raced open"
                            | "input changed during read"
                            | "input changed during capture"
                    ) => {}
            result => return result,
        }
    }
    unreachable!("last snapshot attempt always returns")
}

fn snapshot(
    externs: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    native_directories: Vec<PathBuf>,
    macro_loader_paths: Option<Vec<PathBuf>>,
) -> Result<Manifest, String> {
    retry_unstable_snapshot(|| {
        snapshot_once(
            externs.clone(),
            directories.clone(),
            native_directories.clone(),
            macro_loader_paths.clone(),
        )
    })
}

fn snapshot_once(
    mut externs: Vec<PathBuf>,
    mut directories: Vec<PathBuf>,
    mut native_directories: Vec<PathBuf>,
    macro_loader_paths: Option<Vec<PathBuf>>,
) -> Result<Manifest, String> {
    externs.sort();
    externs.dedup();
    directories.sort();
    directories.dedup();
    native_directories.sort();
    native_directories.dedup();
    if externs.len() > MAX_FILES || directories.len() + native_directories.len() > MAX_FILES {
        return Err("input budget exceeded".into());
    }
    let macros = macro_loader_paths.is_some();
    if let Some(loader_paths) = &macro_loader_paths {
        if loader_paths.len() > 128 {
            return Err("loader path budget exceeded".into());
        }
        for path in loader_paths {
            if normalize(path)? != *path {
                return Err("invalid loader path".into());
            }
        }
    }
    let members = membership(&directories, &native_directories, macros)?;
    let mut paths = members.clone();
    for path in &externs {
        if !(rust_artifact(path) || macros && path.extension().is_some_and(|ext| ext == "so"))
            || normalize(path)? != *path
        {
            return Err("invalid direct external artifact".into());
        }
        paths.insert(path.clone());
    }
    if paths.len() > MAX_FILES {
        return Err("file budget exceeded".into());
    }
    if macros {
        paths.insert(procfs::loader_configuration()?);
    }
    let mut total = 0u64;
    let mut files = Vec::new();
    let mut observed = Vec::new();
    let runtime_paths = if macros {
        procfs::runtime_paths()?
    } else {
        BTreeMap::new()
    };
    let mut runtime = BTreeSet::new();
    let mut visited = BTreeSet::new();
    while let Some(path) = paths.pop_first() {
        if !visited.insert(path.clone()) {
            continue;
        }
        if visited.len() > MAX_FILES {
            return Err("file budget exceeded".into());
        }
        normalize(&path)?;
        let before = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if !before.is_file() || before.file_type().is_symlink() {
            return Err("nonregular input".into());
        }
        if before.len() > MAX_TOTAL_BYTES - total {
            return Err("byte budget exceeded".into());
        }
        let is_native_archive = native_directories
            .iter()
            .any(|dir| path.parent() == Some(dir.as_path()))
            && path.extension().is_some_and(|ext| ext == "a");
        let dynamic =
            macros && (path.extension().is_some_and(|ext| ext == "so") || runtime.contains(&path));
        if dynamic && before.len() > 64 * 1024 * 1024 {
            return Err("macro object budget exceeded".into());
        }

        #[cfg(unix)]
        let cached_hit = {
            let stamp = StatStamp::from_meta(&before);
            stat_cache().lock().ok().and_then(|mut state| {
                load_disk_cache_if_needed(&mut state);
                let entry = state.entries.get(&path)?;
                if entry.stamp != stamp {
                    return None;
                }
                if is_native_archive && !entry.archive_checked {
                    return None;
                }
                if dynamic && entry.dynamic_needed.is_none() {
                    return None;
                }
                Some((entry.hash.clone(), entry.dynamic_needed.clone()))
            })
        };
        #[cfg(not(unix))]
        let cached_hit: Option<(String, Option<Vec<String>>)> = None;

        let (bytes, hash_hex, needed_libs, after) = if let Some((hash_hex, needed_libs)) = cached_hit
        {
            let after = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if !unchanged(&before, &after) {
                return Err("input changed during read".into());
            }
            (before.len(), hash_hex, needed_libs, after)
        } else {
            let mut file = File::open(&path).map_err(|e| e.to_string())?;
            if !unchanged(&before, &file.metadata().map_err(|e| e.to_string())?) {
                return Err("input raced open".into());
            }
            // Thin archives and linker scripts can reference files outside the closure.
            // Only self-contained ar archives are admitted as native static libraries.
            if is_native_archive {
                let mut magic = [0u8; 8];
                file.read_exact(&mut magic).map_err(|e| e.to_string())?;
                if &magic != b"!<arch>\n" {
                    return Err("non-self-contained native archive unsupported".into());
                }
                use std::io::{Seek, SeekFrom};
                file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            }
            let mut hasher = blake3::Hasher::new();
            let mut bytes = 0u64;
            let mut object = Vec::new();
            let mut buffer = [0u8; 65536];
            loop {
                let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                bytes += n as u64;
                if bytes > MAX_TOTAL_BYTES - total {
                    return Err("byte budget exceeded".into());
                }
                hasher.update(&buffer[..n]);
                if dynamic {
                    if object.len().saturating_add(n) > 64 * 1024 * 1024 {
                        return Err("macro object budget exceeded".into());
                    }
                    object.extend_from_slice(&buffer[..n]);
                }
            }
            let after = file.metadata().map_err(|e| e.to_string())?;
            if bytes != before.len() || !unchanged(&before, &after) {
                return Err("input changed during read".into());
            }
            let needed_libs = if dynamic {
                Some(proc_macro::validate_proc_macro_elf(&object).map_err(|e| e.to_string())?)
            } else {
                None
            };
            let hash_hex = hasher.finalize().to_hex().to_string();
            #[cfg(unix)]
            if let Ok(mut state) = stat_cache().lock() {
                if state.entries.len() >= MAX_STAT_CACHE_ENTRIES {
                    state.entries.clear();
                }
                state.entries.insert(
                    path.clone(),
                    CachedInput {
                        stamp: StatStamp::from_meta(&after),
                        hash: hash_hex.clone(),
                        dynamic_needed: needed_libs.clone(),
                        archive_checked: is_native_archive,
                    },
                );
                state.dirty = true;
            }
            (bytes, hash_hex, needed_libs, after)
        };
        total += bytes;
        if let Some(needed_list) = needed_libs {
            for needed in needed_list {
                let selected = runtime_paths
                    .get(&needed)
                    .ok_or("runtime dependency is not mapped in compiler host")?;
                procfs::validate_loader_paths(
                    macro_loader_paths.as_ref().unwrap(),
                    &needed,
                    selected,
                )?;
                runtime.insert(selected.clone());
                if !visited.contains(selected) {
                    paths.insert(selected.clone());
                }
            }
        }
        files.push(Input {
            path: path.clone(),
            bytes,
            hash: hash_hex,
        });
        observed.push((path, after));
    }
    if membership(&directories, &native_directories, macros)? != members {
        return Err("dependency membership changed during capture".into());
    }
    for (path, metadata) in observed {
        normalize(&path)?;
        if !unchanged(
            &metadata,
            &fs::symlink_metadata(path).map_err(|e| e.to_string())?,
        ) {
            return Err("input changed during capture".into());
        }
    }
    #[cfg(unix)]
    flush_disk_cache_if_dirty();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = Manifest {
        schema: SCHEMA,
        externs,
        directories,
        native_directories,
        macro_loader_paths,
        files,
    };
    manifest.encoded()?;
    Ok(manifest)
}

#[cfg(test)]
mod retry_tests {
    use super::retry_unstable_snapshot;

    #[test]
    fn unstable_observations_are_discarded_before_success() {
        for reason in [
            "dependency membership changed during capture",
            "input raced open",
            "input changed during read",
            "input changed during capture",
        ] {
            let mut calls = 0;
            let result = retry_unstable_snapshot(|| {
                calls += 1;
                if calls < 3 {
                    Err(reason.to_owned())
                } else {
                    Ok(42)
                }
            });
            assert_eq!(result, Ok(42));
            assert_eq!(calls, 3);
        }
    }

    #[test]
    fn persistent_churn_is_bounded_and_returns_the_last_failure() {
        let mut calls = 0;
        let result: Result<(), _> = retry_unstable_snapshot(|| {
            calls += 1;
            Err("dependency membership changed during capture".to_owned())
        });
        assert_eq!(calls, 3);
        assert_eq!(
            result,
            Err("dependency membership changed during capture".to_owned())
        );
    }

    #[test]
    fn validation_mismatches_and_unsupported_inputs_are_not_retried() {
        for reason in [
            "dependency inputs changed",
            "nonregular input",
            "byte budget exceeded",
        ] {
            let mut calls = 0;
            let result: Result<(), _> = retry_unstable_snapshot(|| {
                calls += 1;
                Err(reason.to_owned())
            });
            assert_eq!(calls, 1);
            assert_eq!(result, Err(reason.to_owned()));
        }
    }
}
