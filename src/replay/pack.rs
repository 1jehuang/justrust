//! Replays are regular files, not tar archives. No links, owner IDs, special
//! modes, absolute names, implicit directories from the caller, or hooks.
//! The recipe and the ordered, checksummed files are compressed in independent
//! packs so a repeated invocation can reuse an account's existing uploads.
use super::{Recipe, valid_compiler};
use crate::managed_macos::snapshot;
use crate::remote_checkpoint::digest;
use crate::remote_sync::{Manifest, large_files};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tempfile::TempDir;

const MAX_FILES: usize = 150_000;
const MAX_TOTAL: u64 = 2 << 30;
const MAX_FILE: u64 = large_files::PER_FILE;
const MAX_RECIPE: usize = 128 << 10;
const MAX_RAW_PACK: usize = 40 << 20;
const MAGIC: &[u8] = b"JRR1";

pub(super) fn sensitive(bytes: &[u8], key: &str) -> bool {
    static TOKEN: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(
        r#"(?i-u)(?:jck_(?:live|test)_|gh[pousr]_|github_pat_|sk-(?:proj-)?|AKIA|ASIA|glpat-|xox[baprs]-)[a-z0-9_-]{16,}|(?:token|secret|password|api[_-]?key|access_key_id)\s*[:=]\s*["']?[a-z0-9_./+=-]{12,}|https?://[^\s/@]{1,128}:[^\s/@]{1,128}@"#,
    ).unwrap()
    });
    (!key.is_empty() && memchr::memmem::find(bytes, key.as_bytes()).is_some())
        || snapshot::private_key(bytes)
        || TOKEN.is_match(bytes)
}

fn safe(name: &str) -> Result<()> {
    ensure!(
        snapshot::eligible(name)?
            && name.split('/').all(|p| {
                !p.ends_with([' ', '.'])
                    && !matches!(
                        p.to_ascii_lowercase().as_str(),
                        "credentials"
                            | "credentials.json"
                            | "credentials.toml"
                            | "secrets.json"
                            | "secrets.toml"
                            | ".configstore"
                            | ".authinfo"
                    )
            }),
        "excluded or unsafe source path"
    );
    #[cfg(windows)]
    crate::remote_windows::wire_path(Path::new(name))?;
    Ok(())
}

fn relative(common: &Path, path: &Path) -> Result<String> {
    let rel = path.strip_prefix(common)?;
    if rel.as_os_str().is_empty() {
        return Ok(".".into());
    }
    let name = rel.to_str().context("non-UTF-8 source path")?;
    #[cfg(windows)]
    let name = &name.replace('\\', "/");
    safe(name)?;
    Ok(name.to_string())
}

pub(super) fn validate_dirs(recipe: &Recipe) -> Result<()> {
    ensure!((1..=64).contains(&recipe.roots.len()), "invalid root count");
    for path in recipe.roots.iter().chain([&recipe.cwd]) {
        if path != "." {
            safe(path)?;
        }
    }
    if recipe.roots.len() > 1 {
        ensure!(
            recipe.roots.iter().all(|r| r != "."),
            "overlapping source roots"
        );
        snapshot::check_paths(
            recipe.roots.iter().map(String::as_str).collect(),
            "replay roots",
        )?;
    }
    ensure!(
        under_root(&recipe.roots, &recipe.cwd),
        "working directory outside input roots"
    );
    Ok(())
}

fn under_root(roots: &[String], name: &str) -> bool {
    roots
        .iter()
        .any(|r| r == "." || Path::new(name).starts_with(r))
}

pub(super) struct Pack {
    pub data: Vec<u8>,
    pub sha: String,
}

impl Pack {
    pub fn checked(data: Vec<u8>, sha: String) -> Result<Self> {
        ensure!(digest(&data) == sha, "corrupt replay data");
        Ok(Self { data, sha })
    }
}

pub(super) struct Bundle {
    pub packs: Vec<Pack>,
    pub recipe: Recipe,
}

struct Encoder<'a> {
    key: &'a str,
    raw: Vec<u8>,
    packs: Vec<Pack>,
    compressed: usize,
    total: u64,
    files: usize,
    goal: usize,
}

impl<'a> Encoder<'a> {
    fn new(recipe: &Recipe, key: &'a str) -> Result<Self> {
        recipe.validate(key)?;
        let header = serde_json::to_vec(recipe)?;
        ensure!(
            header.len() <= MAX_RECIPE && recipe.files <= MAX_FILES && recipe.bytes <= MAX_TOTAL,
            "replay limit exceeded"
        );
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&(header.len() as u32).to_be_bytes());
        raw.extend_from_slice(&header);
        // Bound both the number of packs and churn for small edits.
        let goal = (recipe.bytes.div_ceil(96) as usize).max(1 << 20);
        let mut enc = Self {
            key,
            raw,
            packs: vec![],
            compressed: 0,
            total: 0,
            files: 0,
            goal,
        };
        if recipe.bytes > 1 << 20 {
            enc.flush()?;
        }
        Ok(enc)
    }
    fn flush(&mut self) -> Result<()> {
        if self.raw.is_empty() {
            return Ok(());
        }
        ensure!(
            self.packs.len() < 256 && self.raw.len() <= MAX_RAW_PACK,
            "too many replay packs"
        );
        let data = zstd::bulk::compress(&self.raw, 1)?;
        self.compressed += data.len();
        ensure!(
            self.compressed <= 1 << 30,
            "compressed snapshot exceeds replay limit"
        );
        let sha = digest(&data);
        self.packs.push(Pack { data, sha });
        self.raw.clear();
        Ok(())
    }
    fn add(&mut self, name: &str, mode: u32, data: &[u8], expected: Option<&str>) -> Result<()> {
        safe(name)?;
        ensure!(
            data.len() as u64 <= MAX_FILE && mode <= 0o777,
            "invalid source file"
        );
        ensure!(
            !sensitive(name.as_bytes(), self.key) && !sensitive(data, self.key),
            "credential-like input"
        );
        let hash = digest(data);
        ensure!(
            expected.is_none_or(|h| hash == h),
            "source changed after sync"
        );
        if self.raw.len() + name.len() + data.len() + 74 > self.goal {
            self.flush()?;
        }
        self.raw
            .extend_from_slice(&(name.len() as u16).to_be_bytes());
        self.raw.extend_from_slice(name.as_bytes());
        self.raw.extend_from_slice(&mode.to_be_bytes());
        self.raw
            .extend_from_slice(&(data.len() as u32).to_be_bytes());
        self.raw.extend_from_slice(hash.as_bytes());
        self.raw.extend_from_slice(data);
        self.total += data.len() as u64;
        self.files += 1;
        Ok(())
    }
    fn finish(mut self, recipe: Recipe) -> Result<Bundle> {
        self.flush()?;
        ensure!(
            self.files == recipe.files && self.total == recipe.bytes,
            "source size changed"
        );
        Ok(Bundle {
            packs: self.packs,
            recipe,
        })
    }
}

pub(crate) struct Root<'a> {
    pub path: &'a Path,
    pub manifest: &'a Manifest,
    pub hashes: &'a BTreeMap<PathBuf, String>,
}

impl Bundle {
    pub(super) fn manifest(&self, key: &str) -> Result<FileList> {
        let mut files = BTreeMap::new();
        self.visit(key, |name, mode, data| {
            files.insert(name.to_owned(), (mode, data.len() as u64, digest(data)));
            Ok(())
        })?;
        Ok(files)
    }

    pub(super) fn synced(
        mut recipe: Recipe,
        cwd: &Path,
        roots: &[Root<'_>],
        key: &str,
    ) -> Result<Self> {
        let mut common = roots.first().context("missing source roots")?.path;
        for root in roots {
            ensure!(
                root.path.is_absolute() && fs::canonicalize(root.path)? == root.path,
                "invalid root"
            );
            while !root.path.starts_with(common) {
                common = common.parent().context("different source volumes")?;
            }
            recipe.files += root.manifest.len();
            for stamp in root.manifest.values() {
                ensure!(stamp.size <= MAX_FILE, "file too large");
                recipe.bytes += stamp.size;
            }
        }
        recipe.cwd = relative(common, cwd)?;
        recipe.roots = roots
            .iter()
            .map(|r| relative(common, r.path))
            .collect::<Result<_>>()?;
        let mut enc = Encoder::new(&recipe, key)?;
        for root in roots {
            for (rel, stamp) in root.manifest {
                let name = relative(common, &root.path.join(rel))?;
                let path = relative(root.path, &root.path.join(rel))?;
                let (file, mode) =
                    snapshot::working_file(root.path, &path, stamp.mode & 0o111 != 0)?
                        .context("missing input")?;
                let metadata = file.metadata()?;
                let (sec, ns) = crate::sys::mtime(&metadata);
                let expected = root.hashes.get(rel).map(String::as_str);
                ensure!(
                    mode == stamp.mode
                        && metadata.len() == stamp.size
                        && (expected.is_some()
                            || (stamp.size <= crate::remote_sync::MAX_FILE
                                && sec as i128 * 1_000_000_000 + ns as i128 == stamp.mtime_ns)),
                    "input changed since sync"
                );
                let mut data = Vec::with_capacity(stamp.size as usize);
                file.take(stamp.size + 1).read_to_end(&mut data)?;
                ensure!(data.len() as u64 == stamp.size, "input size changed");
                enc.add(&name, mode, &data, expected)?;
            }
        }
        enc.finish(recipe)
    }

    // These are the exact already filtered bytes that the Windows transport
    // sends, not a second scan or a reconstruction from a Git commit.
    pub(super) fn windows(value: &serde_json::Value, key: &str) -> Result<Self> {
        use base64::prelude::*;
        let mut recipe = Recipe::new(
            "windows",
            serde_json::from_value(value["args"].clone())?,
            serde_json::from_value(value["env"].clone())?,
        );
        recipe.cwd = value["cwd"].as_str().context("invalid Windows cwd")?.into();
        recipe.roots = vec![".".into()];
        let files = value["files"].as_array().context("missing Windows files")?;
        recipe.files = files.len();
        let mut decoded = Vec::new();
        for file in files {
            let data = BASE64_STANDARD.decode(file["data"].as_str().context("missing data")?)?;
            recipe.bytes += data.len() as u64;
            decoded.push((file["path"].as_str().context("missing path")?, data));
        }
        let mut enc = Encoder::new(&recipe, key)?;
        for (name, data) in decoded {
            enc.add(name, 0o644, &data, None)?;
        }
        enc.finish(recipe)
    }

    pub fn index(&self) -> Vec<(String, usize)> {
        self.packs
            .iter()
            .map(|p| (p.sha.clone(), p.data.len()))
            .collect()
    }

    pub(super) fn decode(packs: Vec<Pack>, key: &str, compiler: Option<&str>) -> Result<Self> {
        ensure!(compiler.is_none_or(valid_compiler), "invalid compiler");
        let raw = unpack(packs.first().context("empty replay")?)?;
        let mut input = raw.as_slice();
        let recipe = header(&mut input)?;
        recipe.validate(key)?;
        let bundle = Self { packs, recipe };
        bundle.visit(key, |_, _, _| Ok(()))?;
        Ok(bundle)
    }

    fn visit(
        &self,
        key: &str,
        mut visit: impl FnMut(&str, u32, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut paths = BTreeSet::new();
        let mut total = 0;
        for (i, pack) in self.packs.iter().enumerate() {
            let raw = unpack(pack)?;
            let mut input = raw.as_slice();
            if i == 0 {
                header(&mut input)?;
            }
            while !input.is_empty() {
                let len = u16::from_be_bytes(take(&mut input, 2)?.try_into()?) as usize;
                let name = std::str::from_utf8(take(&mut input, len)?)?;
                let mode = number(&mut input)?;
                let size = number(&mut input)? as usize;
                let sha = take(&mut input, 64)?;
                let data = take(&mut input, size)?;
                safe(name)?;
                if self.recipe.platform == "windows" {
                    crate::remote_windows::wire_path(Path::new(name))?;
                }
                total += size as u64;
                ensure!(
                    mode <= 0o777
                        && size as u64 <= MAX_FILE
                        && total <= MAX_TOTAL
                        && paths.len() < MAX_FILES
                        && under_root(&self.recipe.roots, name)
                        && paths.insert(name.to_owned())
                        && digest(data).as_bytes() == sha
                        && !sensitive(name.as_bytes(), key)
                        && !sensitive(data, key),
                    "invalid or sensitive replay input"
                );
                visit(name, mode, data)?;
            }
        }
        snapshot::check_paths(paths.iter().map(String::as_str).collect(), "replay")?;
        ensure!(
            paths.len() == self.recipe.files && total == self.recipe.bytes,
            "incomplete snapshot"
        );
        Ok(())
    }

    pub(super) fn materialize(&self, key: &str) -> Result<(TempDir, PathBuf)> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("justrust-replay-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let temp = builder.tempdir()?;
        let base = temp.path().canonicalize()?;
        for root in &self.recipe.roots {
            fs::create_dir_all(base.join(root))?;
        }
        let cwd = if self.recipe.cwd == "." {
            base.clone()
        } else {
            base.join(&self.recipe.cwd)
        };
        fs::create_dir_all(&cwd)?;
        self.visit(key, |name, mode, data| {
            let path = base.join(name);
            fs::create_dir_all(path.parent().context("missing input parent")?)?;
            let mut out = File::create_new(&path)?;
            out.write_all(data)?;
            crate::sys::set_mode(&path, mode)?;
            Ok(())
        })?;
        Ok((temp, cwd))
    }
}

fn unpack(pack: &Pack) -> Result<Vec<u8>> {
    let mut decoder = zstd::bulk::Decompressor::new()?;
    decoder.window_log_max(26)?;
    Ok(decoder.decompress(&pack.data, MAX_RAW_PACK)?)
}
fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = input.split_at_checked(n).context("truncated pack")?;
    *input = b;
    Ok(a)
}
fn number(input: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_be_bytes(take(input, 4)?.try_into()?))
}
fn header(input: &mut &[u8]) -> Result<Recipe> {
    ensure!(take(input, 4)? == MAGIC, "unknown format");
    let len = number(input)? as usize;
    ensure!(len <= MAX_RECIPE, "recipe too long");
    Ok(serde_json::from_slice(take(input, len)?)?)
}

pub(super) type FileList = BTreeMap<String, (u32, u64, String)>;

/// Client -> its private sync daemon only. Never send a credential, support
/// session, or file-list control frame across the worker boundary. A restore
/// must not reinterpret .gitignore, large file policy, or an ambient Git root.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Transfer {
    pub(super) scope: String,
    pub(super) retain: bool,
    pub(crate) cwd: String,
    pub(super) roots: Vec<String>,
    pub(super) files: FileList,
}

impl Transfer {
    pub fn parse(payload: &[u8]) -> Result<Option<Self>> {
        if payload.is_empty() || (payload.len() == 64 && payload.iter().all(u8::is_ascii_hexdigit))
        {
            return Ok(None);
        }
        ensure!(payload.len() < 100 << 20, "oversized replay manifest");
        serde_json::from_slice(payload)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("invalid replay manifest"))
    }
    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn send(
        &self,
        id: &str,
        root: &Path,
        args: &[String],
        env: &[(String, String)],
        mut send: impl FnMut(&str, u32, &[u8]) -> Result<()>,
    ) -> Result<Option<super::Capture>> {
        let client = super::api::Client::current(id)?;
        ensure!(self.scope == client.scope, "replay login changed");
        let mut recipe = Recipe::new(
            crate::hosted_worker::platform()?,
            args.to_owned(),
            env.iter().cloned().collect(),
        );
        recipe.cwd = self.cwd.clone();
        recipe.roots = self.roots.clone();
        recipe.files = self.files.len();
        for (_, bytes, _) in self.files.values() {
            ensure!(*bytes <= MAX_FILE, "oversized replay file");
            recipe.bytes += *bytes;
        }
        recipe.validate(client.key())?;
        let mut encoder = self
            .retain
            .then(|| Encoder::new(&recipe, client.key()))
            .transpose()?;
        read_files(&self.files, root, |name, mode, data| {
            ensure!(under_root(&self.roots, name), "out of scope replay input");
            if let Some(enc) = encoder.as_mut() {
                enc.add(name, mode, data, None)?;
            }
            send(name, mode, data)
        })?;
        let bundle = encoder.map(|enc| enc.finish(recipe)).transpose()?;
        Ok(bundle.map(|b| super::Capture(Ok((client, b)))))
    }
}

pub(super) fn read_files(
    files: &FileList,
    root: &Path,
    mut send: impl FnMut(&str, u32, &[u8]) -> Result<()>,
) -> Result<()> {
    ensure!(
        root.is_absolute()
            && root.canonicalize()? == root
            && root
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("justrust-replay-")),
        "expected a disposable replay root"
    );
    for (name, (mode, bytes, sha)) in files {
        safe(name)?;
        ensure!(
            *mode <= 0o777 && *bytes <= MAX_FILE,
            "invalid file metadata"
        );
        let (file, observed) = snapshot::working_file(root, name, mode & 0o111 != 0)?
            .context("missing replay file")?;
        ensure!(
            (!cfg!(unix) || observed == *mode) && file.metadata()?.len() == *bytes,
            "replay metadata changed"
        );
        let mut data = Vec::with_capacity(*bytes as usize);
        file.take(*bytes + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 == *bytes && digest(&data) == *sha,
            "replay input changed"
        );
        send(name, *mode, &data)?;
    }
    Ok(())
}
