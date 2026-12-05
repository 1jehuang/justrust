//! Hosted caches that grew without bound until 2026-12-04, when a 756 GiB
//! hosted account disk reached 97% used:
//!
//! - `~/.justrust/ws/<repo>.incr` shared incremental stores. `incr_gc` trims
//!   inside each store but never removed a store whose repo stopped building
//!   (25 GiB for one abandoned store).
//! - `~/.justrust/cache/prebuilt-mirror/v1/o` prebuilt bundles served by the
//!   loopback proxy (43 GiB, no cap). Every object is content-addressed and
//!   refetched from upstream on a miss, so deleting one only costs a download.
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Probe;

/// A whole `.incr` store with no session activity this long is removed.
pub const INCR_STORE_MAX_IDLE: Duration = Duration::from_secs(7 * 24 * 3600);
/// Prebuilt mirror object budget, least recently used evicted first.
pub const MIRROR_OBJECTS_MAX_BYTES: u64 = 20 << 30;
/// Mirror objects touched this recently are never evicted (may be mid-serve).
pub const MIRROR_OBJECT_MIN_IDLE: Duration = Duration::from_secs(3600);

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Latest of mtime and atime: a mirror hit reads without rewriting.
fn last_use(m: &std::fs::Metadata) -> u64 {
    let mt = m.modified().map_or(0, secs);
    let at = m.accessed().map_or(0, secs);
    mt.max(at)
}

fn dirs_in(p: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Newest mtime of the store, its profiles, their `incremental` dirs and the
/// session dirs inside (rustc creates a new session dir every build).
fn store_activity(store: &Path) -> u64 {
    let mt = |p: &Path| {
        std::fs::symlink_metadata(p)
            .and_then(|m| m.modified())
            .map_or(0, secs)
    };
    let mut newest = mt(store);
    for profile in dirs_in(store) {
        newest = newest.max(mt(&profile));
        let inc = profile.join("incremental");
        newest = newest.max(mt(&inc));
        for krate in dirs_in(&inc) {
            newest = newest.max(mt(&krate));
            for session in dirs_in(&krate) {
                newest = newest.max(mt(&session));
            }
        }
    }
    newest
}

/// Remove `ws/*.incr` stores idle longer than `max_idle` and not in use.
/// Returns (stores removed, bytes).
pub fn sweep_incr_stores(
    ws: &Path,
    max_idle: Duration,
    now: SystemTime,
    probe: &dyn Probe,
) -> (usize, u64) {
    let now = secs(now);
    let (mut n, mut bytes) = (0, 0);
    let Ok(rd) = std::fs::read_dir(ws) else {
        return (0, 0);
    };
    for e in rd.flatten() {
        let path = e.path();
        let Ok(m) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !m.is_dir() || path.extension().is_none_or(|x| x != "incr") {
            continue;
        }
        if now.saturating_sub(store_activity(&path)) < max_idle.as_secs()
            || probe.in_use_by_other(&path)
        {
            continue;
        }
        let size = probe.size(&path);
        if std::fs::remove_dir_all(&path).is_ok() {
            n += 1;
            bytes += size;
        }
    }
    (n, bytes)
}

/// Trim regular files directly in `dir` to `max_bytes`, least recently used
/// first, never touching temp files or anything used within `min_idle`.
/// Returns (files removed, bytes).
pub fn trim_lru(dir: &Path, max_bytes: u64, min_idle: Duration, now: SystemTime) -> (usize, u64) {
    let now = secs(now);
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut files: Vec<(u64, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = std::fs::symlink_metadata(e.path()).ok()?;
            let name = e.file_name();
            let name = name.to_str()?;
            (m.is_file() && !name.contains(".tmp.")).then(|| (last_use(&m), m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= max_bytes {
        return (0, 0);
    }
    files.sort();
    let (mut n, mut freed) = (0, 0);
    for (used, len, path) in files {
        if total <= max_bytes || now.saturating_sub(used) < min_idle.as_secs() {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            n += 1;
            freed += len;
        }
    }
    (n, freed)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct P;
    impl Probe for P {
        fn disk(&self, _: &Path) -> Option<(u64, u64)> {
            None
        }
        fn size(&self, _: &Path) -> u64 {
            1
        }
        fn in_use_by_other(&self, _: &Path) -> bool {
            false
        }
        fn now(&self) -> u64 {
            0
        }
    }

    fn set_age(p: &Path, age: u64) {
        let t = SystemTime::now() - Duration::from_secs(age);
        let f = std::fs::File::options().read(true).open(p).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(t).set_accessed(t))
            .unwrap();
    }

    #[test]
    fn removes_only_idle_incr_stores() {
        let d = super::super::tests::scratch("incr-stores");
        let old = d.join("a.incr");
        let new = d.join("b.incr");
        let other = d.join("keep");
        for s in [&old, &new, &other] {
            std::fs::create_dir_all(s.join("debug/incremental/k/s1")).unwrap();
        }
        let week = INCR_STORE_MAX_IDLE.as_secs() + 60;
        for s in [&old, &other] {
            for p in [
                s.join("debug/incremental/k/s1"),
                s.join("debug/incremental/k"),
                s.join("debug/incremental"),
                s.join("debug"),
                s.clone(),
            ] {
                set_age(&p, week);
            }
        }
        // New store: only a deep session dir is fresh.
        for p in [
            new.join("debug/incremental"),
            new.join("debug"),
            new.clone(),
        ] {
            set_age(&p, week);
        }
        let (n, _) = sweep_incr_stores(&d, INCR_STORE_MAX_IDLE, SystemTime::now(), &P);
        assert_eq!(n, 1);
        assert!(!old.exists() && new.exists() && other.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn trims_least_recently_used_over_budget() {
        let d = super::super::tests::scratch("mirror-lru");
        for (name, age) in [("a", 9000), ("b", 8000), ("c", 7000), ("d", 10)] {
            let p = d.join(name);
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            set_age(&p, age);
        }
        std::fs::write(d.join("x.tmp.1.2"), vec![0u8; 100]).unwrap();
        let (n, bytes) = trim_lru(&d, 150, MIRROR_OBJECT_MIN_IDLE, SystemTime::now());
        assert_eq!((n, bytes), (3, 300));
        assert!(d.join("d").exists() && d.join("x.tmp.1.2").exists());
        // Fresh files are kept even over budget.
        let (n, _) = trim_lru(&d, 0, MIRROR_OBJECT_MIN_IDLE, SystemTime::now());
        assert_eq!(n, 0);
        let _ = std::fs::remove_dir_all(&d);
    }
}
