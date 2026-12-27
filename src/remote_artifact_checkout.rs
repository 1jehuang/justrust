//! A compression dictionary for a fresh checkout, never a build-cache hit.
//!
//! Preview builds move the executable out of `target` and delete the checkout.
//! Keep one recent, private copy per output family. Only random tickets travel:
//! neither side can name a path on the other. A ticket is *not* a Have and must
//! never suppress a File. Only a v2 recipe, with its digest of the new output,
//! can read a different checkout's basis. A miss just takes the full stream.
use super::{
    BuildSelection, Request, build_target, delta_memory_available, exclusive_build_targets,
    prediction, stream,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAX_AGE: Duration = Duration::from_secs(24 * 3600);
const CACHE_BYTES: u64 = 4 << 30;
const STAGE_PREFIX: &str = "partial-";
const WORKER_PREFIX: &str = "checkout-v1-";

#[cfg(all(test, target_os = "linux"))]
#[path = "remote_artifact_checkout_tests.rs"]
mod tests;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(super) struct Offer {
    pub(super) name: String,
    previous: Option<String>,
    next: String,
}

fn ticket(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn selected(args: &[String]) -> Option<String> {
    if args.first()?.as_str() != "build" || build_target(args).is_some() {
        return None;
    }
    match exclusive_build_targets(args)? {
        BuildSelection::Bins(mut names) | BuildSelection::Examples(mut names)
            if names.len() == 1 =>
        {
            names.pop()
        }
        _ => None,
    }
}

impl Offer {
    /// Worker side. This is deliberately narrower than the ordinary build
    /// selection: not tests, libraries, anchors, or an existing destination.
    pub(super) fn for_file<'a>(
        req: &'a Request,
        name: &str,
        snap: &Path,
        size: u64,
    ) -> Option<&'a Self> {
        let offer = req.checkout_v1.as_ref()?;
        (cfg!(target_os = "linux")
            && req.test_run.is_none()
            && req.prediction_v1
            && req.prediction_v2
            && req.stream_full_v1
            && offer.name == name
            && ticket(&offer.next)
            && (stream::MIN_SIZE..=req.v2_limit()).contains(&size)
            && !req.have.iter().any(|h| h.name == name)
            && selected(&req.args).as_deref() == Some(name)
            && prediction::is_elf(snap))
        .then_some(offer)
    }

    fn path(&self, sent: &Path, id: &str) -> PathBuf {
        let mut hash = Sha256::new();
        hash.update(id);
        hash.update(self.name.as_bytes());
        sent.join(format!("{WORKER_PREFIX}{:x}", hash.finalize()))
    }

    /// The sent/ sweeper already ages out these files. Linking the worker's
    /// immutable snapshot uses no second copy and never replaces another ticket.
    pub(super) fn publish(&self, sent: &Path, snap: &Path) {
        if fs::hard_link(snap, self.path(sent, &self.next)).is_err() {
            return;
        }
        if let Some(old) = self.previous.as_deref().filter(|id| ticket(id))
            && old != self.next
        {
            // Keep just the newest link after the client moves a binary out
            // of the same target repeatedly. In-flight encoders own their pins.
            let _ = fs::remove_file(self.path(sent, old));
        }
        // A disconnected client, or one that cannot save its local copy,
        // may never present a previous ticket to retire.
        trim(sent, None, CACHE_BYTES);
    }

    pub(super) fn recipe(
        &self,
        sent: &Path,
        scratch: &Path,
        snap: &Path,
        size: u64,
        limit: u64,
    ) -> Option<(File, u64)> {
        let id = self.previous.as_deref().filter(|id| ticket(id))?;
        let basis = scratch.join("checkout-basis");
        // Pin the inode against concurrent expiration before checking it.
        fs::hard_link(self.path(sent, id), &basis).ok()?;
        let meta = basis.symlink_metadata().ok()?;
        if !meta.is_file()
            || meta.len() > limit
            || meta.len().abs_diff(size) > size / 8
            || !delta_memory_available(size.max(meta.len()))
            || !prediction::is_elf(&basis)
            || (size > prediction::MAX && !prediction::similar_layout(&basis, snap).ok()?)
        {
            return None;
        }
        let out = scratch.join("checkout.zst");
        // A poor match, missing encoder, or lack of memory must fall back to
        // the ordinary streamed full frame, not an unverified cross-file patch.
        prediction::compress_v2(&basis, snap, size, &out, limit).ok()?;
        let file = File::open(out).ok()?;
        let len = file.metadata().ok()?.len();
        // Large mobile debug files streamed in full cost ~17% of their
        // expanded size. Don't ship a near-full recipe after paying to pack it.
        let budget = if size > prediction::MAX {
            size / 8
        } else {
            size / 5
        };
        (len < budget).then_some((file, len))
    }
}

pub(super) struct Cache {
    dir: PathBuf,
    family: String,
    pub(super) offer: Offer,
    pinned: Option<Pin>,
}

#[derive(Debug)]
pub(super) struct Pin {
    file: File,
    path: PathBuf,
}

impl Pin {
    pub(super) fn expand(
        &self,
        size: u64,
        frame: io::Take<impl Read>,
        output: File,
    ) -> Result<f64> {
        prediction::expand_v2(&self.file, size, frame, output).inspect_err(|_| {
            // The name includes a unique ticket. Never unlink a replacement
            // that a concurrent fetch has just installed for this family.
            let _ = fs::remove_file(&self.path);
        })
    }
}

/// Only the pin chosen *before* the request is legal. In particular the
/// sender cannot select a local file via the name, ticket, or an anchor.
pub(super) fn validate<'a>(
    frame: &super::Frame,
    cache: Option<&'a Cache>,
) -> Result<Option<&'a Pin>> {
    let super::Frame::File {
        name,
        size,
        patch,
        prediction_v1,
        prediction_v2,
        checkout_v1: true,
        len,
        base,
        ..
    } = frame
    else {
        return Ok(None);
    };
    let cache = cache.context("unnegotiated checkout artifact (delta)")?;
    ensure!(
        cache.offer.name == *name
            && (stream::MIN_SIZE..=prediction::MAX_V2).contains(size)
            && base.is_none()
            && !prediction_v1
            && patch == prediction_v2
            && if *patch {
                *len > 0 && *len < *size / 5
            } else {
                *len == stream::TAG
            },
        "invalid checkout artifact (delta)"
    );
    if *patch {
        return Ok(Some(
            cache
                .pinned
                .as_ref()
                .context("unoffered checkout basis (delta)")?,
        ));
    }
    Ok(None)
}

fn regular(path: &Path, limit: u64) -> Option<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let m = file.metadata().ok()?;
    (m.is_file() && m.len() <= limit).then_some(file)
}

fn family(cwd: &Path, scope: &str, prefix: &str, profile: &str, name: &str) -> Option<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(scope, prefix, std::env::consts::ARCH, profile, name)).ok()?);
    for (input, limit) in [("Cargo.toml", 256 << 10), ("Cargo.lock", 4 << 20)] {
        let mut file = regular(&cwd.join(input), limit)?.take(limit + 1);
        let mut digest = Sha256::new();
        if io::copy(&mut file, &mut digest).ok()? > limit {
            return None;
        }
        hash.update(digest.finalize());
    }
    Some(format!("{:x}", hash.finalize()))
}

impl Cache {
    pub(super) fn begin(cwd: &Path, dir: &Path, req: &Request) -> Option<Self> {
        if !cfg!(target_os = "linux")
            || !req.large_prediction_v2
            || !req.prediction_v1
            || req.test_run.is_some()
            || crate::support::active()
            || crate::paths::cache_namespace().ok()?.is_some()
            || crate::hosted_worker::platform().ok()? != "linux"
        {
            return None;
        }
        let name = selected(&req.args)?;
        if req.have.iter().any(|h| h.name == name) || dir.join(&name).try_exists().ok()? {
            return None;
        }
        // Keep the exact login, service endpoints and run's mirror namespace
        // private. No account, workspace or source fingerprint goes on the wire.
        let scope = crate::remote_hosted::native_scope().ok()?;
        let prefix = req.cwd.strip_suffix(cwd.to_str()?)?;
        let family = family(cwd, &scope, prefix, dir.file_name()?.to_str()?, &name)?;
        let cache = crate::remote::dir().ok()?.join("checkout-bases-v1");
        Self::open(cache, family, name)
    }

    fn open(dir: PathBuf, family: String, name: String) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};
            if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return None;
            }
            let m = dir.symlink_metadata().ok()?;
            // SAFETY: geteuid has no arguments or preconditions.
            if !m.is_dir() || m.mode() & 0o077 != 0 || m.uid() != unsafe { libc::geteuid() } {
                return None;
            }
        }
        let mut bytes = [0u8; 16];
        rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut bytes)
            .ok()?;
        let next = format!("{:032x}", u128::from_be_bytes(bytes));
        let mut cache = Self {
            dir,
            family,
            offer: Offer {
                name,
                previous: None,
                next,
            },
            pinned: None,
        };
        if let Some((path, id)) = trim(&cache.dir, Some(&cache.family), CACHE_BYTES)
            && let Some(file) = regular(&path, prediction::MAX_V2)
        {
            cache.offer.previous = Some(id);
            cache.pinned = Some(Pin { file, path });
        }
        Some(cache)
    }

    // Never link a user-writable executable into the private cache. A private
    // copy can share extents on copy-on-write filesystems, but not mutations.
    pub(super) fn remember(&self, output: File, size: u64) -> Option<()> {
        let (free, _) = crate::sys::disk_space(&self.dir)?;
        if free < size + (2 << 30) {
            return None;
        }
        let mut source = output.take(size + 1);
        let mut temp = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .tempfile_in(&self.dir)
            .ok()?;
        if io::copy(&mut source, temp.as_file_mut()).ok()? != size {
            return None;
        }
        let path = self
            .dir
            .join(format!("{}-{}", self.family, self.offer.next));
        temp.persist_noclobber(path).ok()?;
        trim(&self.dir, Some(&self.family), CACHE_BYTES);
        Some(())
    }
}

/// Budget only our regular files, newest first. On the worker (`None`),
/// sent/ also holds unrelated same-path and selected-test snapshots.
fn trim(dir: &Path, family: Option<&str>, mut budget: u64) -> Option<(PathBuf, String)> {
    let now = SystemTime::now();
    let mut entries: Vec<_> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let (key, candidate) = if let Some(family) = family {
                if name.starts_with(STAGE_PREFIX) {
                    let m = e.metadata().ok()?;
                    if m.is_file() && now.duration_since(m.modified().ok()?).ok()? > MAX_AGE {
                        let _ = fs::remove_file(e.path());
                    }
                    return None;
                }
                let (key, id) = name.split_once('-')?;
                if !ticket(id) {
                    return None;
                }
                (key, (key == family).then(|| id.to_owned()))
            } else {
                (name.strip_prefix(WORKER_PREFIX)?, None)
            };
            if key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let m = e.metadata().ok()?;
            m.is_file()
                .then_some((m.modified().ok()?, e.path(), m.len(), candidate))
        })
        .collect();
    entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.0));
    let mut previous = None;
    for (modified, path, size, candidate) in entries {
        if now.duration_since(modified).unwrap_or_default() > MAX_AGE
            || !(stream::MIN_SIZE..=prediction::MAX_V2).contains(&size)
            || size > budget
            || (candidate.is_some() && previous.is_some())
        {
            let _ = fs::remove_file(path);
            continue;
        }
        budget -= size;
        if let Some(id) = candidate {
            previous = Some((path, id));
        }
    }
    previous
}
