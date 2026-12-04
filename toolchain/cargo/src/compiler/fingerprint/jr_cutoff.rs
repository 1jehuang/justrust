//! justrust: cross-crate early cutoff.
//!
//! When a library unit is dirty only because a dependency was rebuilt in this
//! build, rustc does not need to run again if every rebuilt dependency kept
//! the same *interface hash* as when this unit was last compiled.
//!
//! Contract with jr-rustc: under `-Zjr-iface-hash` it writes a sidecar
//! `<final .rmeta path>.jriface` (32 lowercase hex chars and a newline) next
//! to every `.rmeta` it emits. Two builds of a crate with the same interface
//! hash are interchangeable for dependents (body-only edits keep it), and
//! jr-rustc accepts a dependent rmeta that recorded an older crate hash of a
//! dependency whose interface hash matches. Stock rustc writes no sidecar, so
//! nothing is ever cut off and cargo behaves exactly as stock.
//!
//! Protocol:
//!
//! 1. While rustc runs for a unit, its own sidecar is removed
//!    ([`SidecarGuard`]) and only restored if rustc left the `.rmeta`
//!    untouched. A sidecar older than its `.rmeta` is ignored.
//! 2. After a non-linking lib unit (rlib/lib `build`, or `check`) compiles
//!    successfully, write `jr-dep-ifaces` into its fingerprint directory:
//!    `dep <iface> <rmeta path>` for every transitive library dependency and
//!    `out <mtime> <path>` for each own output. A dependency without a
//!    sidecar means no record.
//! 3. When the unit is next found dirty and the only reason is a stale
//!    dependency (`StaleDependency` / `StaleDepFingerprint`), its fingerprint
//!    hash, own sources and env are unchanged, every dependency without an
//!    `.rmeta` (build script runs, proc macros) is up to date, and the record
//!    matches its outputs, the decision is deferred to the job queue: once
//!    its dependencies are done, the recorded interface hashes are compared
//!    with the current sidecars. All equal: the unit is reported fresh, its
//!    outputs' (and own sidecar's) mtimes are bumped to now, contents
//!    untouched, and its fingerprint is written. Otherwise the record is
//!    deleted and rustc runs as usual.
//!
//! The `out` mtimes tie a record to the exact compile that wrote it, so a
//! rebuild by a cargo that does not know about records invalidates it.
//!
//! `JUSTRUST_CARGO_CUTOFF=0` disables recording and skipping.

use std::fs;
use std::path::{Path, PathBuf};

use cargo_util::paths;
use filetime::FileTime;
use tracing::debug;

/// File name of the record in the unit's fingerprint directory.
pub const RECORD_NAME: &str = "jr-dep-ifaces";

/// Whether cutoff is enabled (`JUSTRUST_CARGO_CUTOFF`, default on).
pub fn enabled() -> bool {
    !matches!(
        std::env::var("JUSTRUST_CARGO_CUTOFF").as_deref(),
        Ok("0") | Ok("false") | Ok("off") | Ok("no")
    )
}

/// Path of the interface-hash sidecar of an `.rmeta` file.
pub fn sidecar_path(rmeta: &Path) -> PathBuf {
    let mut s = rmeta.as_os_str().to_owned();
    s.push(".jriface");
    PathBuf::from(s)
}

/// Reads the interface hash of a crate from its `.rmeta` sidecar. A sidecar
/// older than its `.rmeta` belongs to an earlier compile (a rustc that does
/// not write sidecars rebuilt the crate) and is ignored.
pub fn read_iface(rmeta: &Path) -> Option<String> {
    let side = sidecar_path(rmeta);
    if paths::mtime(&side).ok()? < paths::mtime(rmeta).ok()? {
        return None;
    }
    let text = fs::read_to_string(side).ok()?;
    let h = text.trim_end_matches('\n');
    (h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit())).then(|| h.to_string())
}

/// Guards a unit's own sidecar while rustc runs for it: the sidecar is
/// removed so that a rustc that does not write one (stock rustc) can never
/// leave a stale one next to a new `.rmeta`. If rustc did not rewrite the
/// `.rmeta` at all (incremental reuse, rust-lang/rust#114669), the old
/// sidecar still describes it and is put back.
pub struct SidecarGuard {
    rmeta: PathBuf,
    old: Option<(String, FileTime)>,
}

impl SidecarGuard {
    pub fn take(rmeta: &Path) -> SidecarGuard {
        let old = match (fs::read_to_string(sidecar_path(rmeta)), paths::mtime(rmeta)) {
            (Ok(text), Ok(m)) => Some((text, m)),
            _ => None,
        };
        let _ = fs::remove_file(sidecar_path(rmeta));
        SidecarGuard {
            rmeta: rmeta.to_path_buf(),
            old,
        }
    }

    /// Call after rustc succeeded.
    pub fn finish(self) {
        let side = sidecar_path(&self.rmeta);
        if let Some((text, m)) = self.old {
            if !side.exists() && paths::mtime(&self.rmeta).ok() == Some(m) {
                let _ = paths::write(&side, text);
            }
        }
    }
}

fn mtime_str(path: &Path) -> Option<String> {
    let m = paths::mtime(path).ok()?;
    Some(format!("{}.{:09}", m.unix_seconds(), m.nanoseconds()))
}

/// Writes the record for a unit that just compiled successfully: the
/// interface hash of every (transitive) library dependency and the mtime of
/// every own output.
/// The output mtimes tie the record to this exact compilation, so a rebuild
/// by any other cargo (which does not know about the record) invalidates it.
/// Anything unreadable means no record (no cutoff next time).
pub fn write_record(record: &Path, rmeta_deps: &[PathBuf], outputs: &[PathBuf]) {
    if rmeta_deps.is_empty() {
        // Nothing to cut off against; keep the target dir as stock.
        remove_record(record);
        return;
    }
    let mut out = String::new();
    let mut any_iface = false;
    for dep in rmeta_deps {
        if let Some(svh) = read_iface(dep) {
            any_iface = true;
            out.push_str(&format!("dep {svh} {}\n", dep.to_string_lossy()));
        } else if let Some(m) = mtime_str(dep) {
            // A dependency without a `.jriface` sidecar (e.g. restored from a
            // prebuilt depcache without sidecars) falls back to its `.rmeta`
            // mtime so it does not poison early cutoff for workspace crates.
            // If that dependency is rebuilt, its mtime changes and cutoff
            // conservatively declines.
            out.push_str(&format!("mtime {m} {}\n", dep.to_string_lossy()));
        } else {
            debug!("jr-cutoff: unreadable dependency {dep:?}, not recording");
            remove_record(record);
            return;
        }
    }
    if !any_iface {
        // No dependency has an interface hash (e.g. stock rustc): keep the
        // target dir identical to stock.
        remove_record(record);
        return;
    }
    for o in outputs {
        let Some(m) = mtime_str(o) else {
            remove_record(record);
            return;
        };
        out.push_str(&format!("out {m} {}\n", o.to_string_lossy()));
    }
    if let Err(e) = paths::write_atomic(record, out.as_bytes()) {
        debug!("jr-cutoff: failed to write {record:?}: {e}");
        remove_record(record);
    }
}

pub fn remove_record(record: &Path) {
    let _ = fs::remove_file(record);
}

enum DepExpect {
    Iface(String),
    Mtime(String),
}

struct Record {
    /// `(rmeta path, expected interface hash or mtime)`
    deps: Vec<(PathBuf, DepExpect)>,
    /// `(output path, mtime)`
    outs: Vec<(PathBuf, String)>,
}

fn read_record(record: &Path) -> Option<Record> {
    let text = fs::read_to_string(record).ok()?;
    let mut r = Record {
        deps: Vec::new(),
        outs: Vec::new(),
    };
    for line in text.lines() {
        let mut it = line.splitn(3, ' ');
        let (kind, val, path) = (it.next()?, it.next()?, it.next()?);
        match kind {
            "dep" => {
                if val.len() != 32 || !val.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                r.deps
                    .push((PathBuf::from(path), DepExpect::Iface(val.to_string())));
            }
            "mtime" => {
                r.deps
                    .push((PathBuf::from(path), DepExpect::Mtime(val.to_string())));
            }
            "out" => r.outs.push((PathBuf::from(path), val.to_string())),
            _ => return None,
        }
    }
    Some(r)
}

/// Plan-time decision for a unit that may be cut off at execution time.
#[derive(Debug, Clone)]
pub struct CutoffPlan {
    pub record: PathBuf,
    /// Current `.rmeta` outputs of the (transitive) library dependencies.
    pub rmeta_deps: Vec<PathBuf>,
    /// Own outputs, whose mtimes are bumped when the unit is cut off.
    pub outputs: Vec<PathBuf>,
    /// Set by `probe` when a dependency's whole interface changed but the
    /// per-item requirements still matched (shared across clones, read by
    /// `log_skip`).
    pub per_item: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl CutoffPlan {
    /// How the last successful probe cut off: `iface` (every dependency
    /// interface hash unchanged) or `items` (an interface changed, but not
    /// in any item this unit uses).
    pub fn kind(&self) -> &'static str {
        if self.per_item.load(std::sync::atomic::Ordering::Relaxed) {
            "items"
        } else {
            "iface"
        }
    }

    /// Whether a record exists that covers exactly these dependencies and
    /// whose own outputs are still the ones it was written for.
    pub fn has_matching_record(&self) -> bool {
        let Some(r) = read_record(&self.record) else {
            return false;
        };
        self.same_shape(&r) && self.outputs_match(&r)
    }

    fn same_shape(&self, r: &Record) -> bool {
        r.deps.len() == self.rmeta_deps.len()
            && self
                .rmeta_deps
                .iter()
                .all(|d| r.deps.iter().any(|(p, _)| p == d))
            && r.outs.len() == self.outputs.len()
            && self
                .outputs
                .iter()
                .all(|o| r.outs.iter().any(|(p, _)| p == o))
    }

    fn outputs_match(&self, r: &Record) -> bool {
        r.outs
            .iter()
            .all(|(p, m)| mtime_str(p).as_deref() == Some(m.as_str()))
    }

    /// Execution-time check, after all dependencies finished. Returns true if
    /// every dependency's current SVH equals the recorded one. On false the
    /// record is removed (rustc is about to run).
    pub fn probe(&self) -> bool {
        let ok = self.probe_inner();
        if !ok {
            remove_record(&self.record);
        }
        debug!("jr-cutoff: probe {:?} -> {ok}", self.record);
        ok
    }

    fn probe_inner(&self) -> bool {
        let Some(r) = read_record(&self.record) else {
            debug!("jr-cutoff: no readable record");
            return false;
        };
        if !self.same_shape(&r) {
            debug!("jr-cutoff: record shape differs (deps or outputs changed)");
            return false;
        }
        if !self.outputs_match(&r) {
            debug!("jr-cutoff: own outputs changed since the record");
            return false;
        }
        // Lazily loaded per-item dependency requirements from our own `.rmeta.jrdeps`.
        let mut jrdeps: Option<Option<std::collections::HashMap<String, Option<DepItemReqs>>>> =
            None;
        for (p, expect) in &r.deps {
            match expect {
                DepExpect::Iface(h) => {
                    let now = read_iface(p);
                    if now.as_deref() != Some(h.as_str()) {
                        let reqs_map = jrdeps.get_or_insert_with(|| {
                            self.outputs
                                .iter()
                                .find(|o| o.extension().is_some_and(|e| e == "rmeta"))
                                .and_then(|o| read_jrdeps(o))
                        });
                        if let Some(map) = reqs_map
                            && per_item_dep_matches(p, map)
                        {
                            debug!(
                                "jr-cutoff: whole interface of {p:?} changed ({h} -> {now:?}), but per-item reqs still match"
                            );
                            self.per_item
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                            continue;
                        }
                        debug!("jr-cutoff: interface of {p:?} changed: {h} -> {now:?}");
                        return false;
                    }
                }
                DepExpect::Mtime(m) => {
                    let now = mtime_str(p);
                    if now.as_deref() != Some(m.as_str()) {
                        debug!("jr-cutoff: mtime of sidecarless dep {p:?} changed: {m} -> {now:?}");
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Cut off: marks the outputs as produced now, so the next cargo run sees
    /// them as newer than the rebuilt dependencies, and re-records (same
    /// SVHs, new output mtimes).
    pub fn commit(&self) {
        // Take "now" from the filesystem like rustc invocations do
        // (`set_invocation_time`): `FileTime::now()` is a precise clock while
        // file mtimes use the kernel's coarse cached time, so a precise
        // timestamp can be newer than the invocation time of a dependent
        // that starts right after us, making it look stale on the next run.
        let now = self
            .record
            .parent()
            .and_then(|dir| paths::set_invocation_time(dir).ok())
            .unwrap_or_else(FileTime::now);
        for o in &self.outputs {
            paths::set_file_time_no_err(o, now);
            // Keep the own sidecars (contents untouched) not older than the
            // `.rmeta`, so dependents still trust them.
            for side in [sidecar_path(o), items_sidecar_path(o), deps_sidecar_path(o)] {
                if side.exists() {
                    paths::set_file_time_no_err(&side, now);
                }
            }
        }
        write_record(&self.record, &self.rmeta_deps, &self.outputs);
    }
}

/// Counts cut-off units in this process, for `JUSTRUST_CARGO_CUTOFF_LOG`.
///
/// Line format: `skip <package> <mode> <target>\t<iface|items>`.
pub fn log_skip(unit_desc: &str, kind: &str) {
    if let Some(path) = std::env::var_os("JUSTRUST_CARGO_CUTOFF_LOG") {
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "skip {unit_desc}\t{kind}");
        }
    }
}

fn sidecar_with_suffix(rmeta: &Path, suffix: &str) -> PathBuf {
    let mut s = rmeta.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn items_sidecar_path(rmeta: &Path) -> PathBuf {
    sidecar_with_suffix(rmeta, ".jritems")
}

fn deps_sidecar_path(rmeta: &Path) -> PathBuf {
    sidecar_with_suffix(rmeta, ".jrdeps")
}

struct DepItemReqs {
    read_crate_level: bool,
    crate_iface_hash: [u8; 16],
    items: Vec<([u8; 16], [u8; 16])>,
}

struct CrateItemHashes {
    crate_iface_hash: [u8; 16],
    items: Vec<([u8; 16], [u8; 16])>,
}

fn read_u32_le(bytes: &[u8], off: &mut usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let arr: [u8; 4] = bytes.get(*off..end)?.try_into().ok()?;
    *off = end;
    Some(u32::from_le_bytes(arr))
}

fn read_16(bytes: &[u8], off: &mut usize) -> Option<[u8; 16]> {
    let end = off.checked_add(16)?;
    let arr: [u8; 16] = bytes.get(*off..end)?.try_into().ok()?;
    *off = end;
    Some(arr)
}

fn sidecar_is_fresh(rmeta: &Path, sidecar: &Path) -> bool {
    let (Ok(rm), Ok(sm)) = (fs::metadata(rmeta), fs::metadata(sidecar)) else {
        return false;
    };
    FileTime::from_last_modification_time(&sm) >= FileTime::from_last_modification_time(&rm)
}

fn read_jritems(rmeta: &Path) -> Option<CrateItemHashes> {
    let sidecar = items_sidecar_path(rmeta);
    if !sidecar_is_fresh(rmeta, &sidecar) {
        return None;
    }
    let bytes = fs::read(&sidecar).ok()?;
    if bytes.get(0..8) != Some(b"JRIT0001") {
        return None;
    }
    let mut off = 8;
    let crate_iface_hash = read_16(&bytes, &mut off)?;
    let count = read_u32_le(&bytes, &mut off)? as usize;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let dph = read_16(&bytes, &mut off)?;
        let h = read_16(&bytes, &mut off)?;
        items.push((dph, h));
    }
    items.sort_unstable_by_key(|&(k, _)| k);
    Some(CrateItemHashes {
        crate_iface_hash,
        items,
    })
}

fn read_jrdeps(rmeta: &Path) -> Option<std::collections::HashMap<String, Option<DepItemReqs>>> {
    let sidecar = deps_sidecar_path(rmeta);
    if !sidecar_is_fresh(rmeta, &sidecar) {
        return None;
    }
    let bytes = fs::read(&sidecar).ok()?;
    if bytes.get(0..8) != Some(b"JRDP0001") {
        return None;
    }
    let mut off = 8;
    let dep_count = read_u32_le(&bytes, &mut off)? as usize;
    let mut map = std::collections::HashMap::with_capacity(dep_count);
    for _ in 0..dep_count {
        let name_len = read_u32_le(&bytes, &mut off)? as usize;
        let name_end = off.checked_add(name_len)?;
        let name = std::str::from_utf8(bytes.get(off..name_end)?)
            .ok()?
            .to_string();
        off = name_end;
        let has_reqs = *bytes.get(off)?;
        off += 1;
        let reqs = if has_reqs == 1 {
            let read_crate_level = *bytes.get(off)? != 0;
            off += 1;
            let crate_iface_hash = read_16(&bytes, &mut off)?;
            let item_count = read_u32_le(&bytes, &mut off)? as usize;
            let mut items = Vec::with_capacity(item_count);
            for _ in 0..item_count {
                let dph = read_16(&bytes, &mut off)?;
                let h = read_16(&bytes, &mut off)?;
                items.push((dph, h));
            }
            Some(DepItemReqs {
                read_crate_level,
                crate_iface_hash,
                items,
            })
        } else {
            None
        };
        if !name.is_empty() {
            map.insert(name, reqs);
        }
    }
    Some(map)
}

fn per_item_dep_matches(
    dep_rmeta: &Path,
    jrdeps: &std::collections::HashMap<String, Option<DepItemReqs>>,
) -> bool {
    let Some(fname) = dep_rmeta.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    match jrdeps.get(fname) {
        // rustc never loaded this transitive dependency at all!
        None => true,
        // rustc loaded it, but it had no per-item hashes -> fail closed.
        Some(None) => false,
        Some(Some(reqs)) => {
            let Some(now) = read_jritems(dep_rmeta) else {
                return false;
            };
            if reqs.read_crate_level && reqs.crate_iface_hash != now.crate_iface_hash {
                return false;
            }
            for &(dph, expected) in &reqs.items {
                match now.items.binary_search_by_key(&dph, |&(k, _)| k) {
                    Ok(idx) if now.items[idx].1 == expected => {}
                    _ => return false,
                }
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_rmeta(dir: &Path, name: &str, iface: u8) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, b"rust").unwrap();
        fs::write(
            sidecar_path(&p),
            format!("{}\n", format!("{iface:02x}").repeat(16)),
        )
        .unwrap();
        p
    }

    #[test]
    fn record_roundtrip_and_probe() {
        let dir = std::env::temp_dir().join(format!("jr-cutoff-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let a = fake_rmeta(&dir, "liba.rmeta", 1);
        let b = fake_rmeta(&dir, "libb.rmeta", 2);
        let out = dir.join("libme.rmeta");
        fs::write(&out, b"x").unwrap();
        let record = dir.join(RECORD_NAME);
        assert_eq!(read_iface(&a).unwrap(), "01".repeat(16));
        write_record(&record, &[a.clone(), b.clone()], &[out.clone()]);
        let plan = CutoffPlan {
            record: record.clone(),
            rmeta_deps: vec![b.clone(), a.clone()],
            outputs: vec![out.clone()],
            per_item: Default::default(),
        };
        assert!(plan.has_matching_record());
        assert!(plan.probe());
        plan.commit();
        assert!(plan.has_matching_record(), "commit re-records");
        // An output rewritten behind our back (stock cargo) invalidates it.
        filetime::set_file_mtime(&out, FileTime::from_unix_time(1, 0)).unwrap();
        assert!(!plan.has_matching_record());
        plan.commit();
        fake_rmeta(&dir, "libb.rmeta", 3);
        assert!(!plan.probe());
        assert!(!record.exists(), "failed probe removes the record");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_or_stale_sidecar() {
        let dir = std::env::temp_dir().join(format!("jr-cutoff-n-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("libx.rmeta");
        fs::write(&p, b"rust").unwrap();
        assert!(read_iface(&p).is_none());
        fs::write(sidecar_path(&p), "zz\n").unwrap();
        assert!(read_iface(&p).is_none(), "malformed");
        fs::write(sidecar_path(&p), format!("{}\n", "ab".repeat(16))).unwrap();
        assert!(read_iface(&p).is_some());
        // rmeta rewritten after the sidecar (by a rustc without sidecars)
        filetime::set_file_mtime(sidecar_path(&p), FileTime::from_unix_time(1, 0)).unwrap();
        assert!(read_iface(&p).is_none(), "stale");
        // guard: removed while rustc runs, restored when rmeta untouched
        fs::write(sidecar_path(&p), format!("{}\n", "ab".repeat(16))).unwrap();
        let g = SidecarGuard::take(&p);
        assert!(!sidecar_path(&p).exists());
        g.finish();
        assert!(read_iface(&p).is_some(), "restored");
        let g = SidecarGuard::take(&p);
        filetime::set_file_mtime(&p, FileTime::from_unix_time(2, 0)).unwrap();
        g.finish();
        assert!(!sidecar_path(&p).exists(), "rmeta rewritten, not restored");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mixed_sidecar_and_mtime_deps_cut_off_cleanly() {
        let dir = std::env::temp_dir().join(format!("jr-cutoff-mix-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Workspace dep has a .jriface sidecar; third-party depcache dep does not.
        let ws = fake_rmeta(&dir, "libws.rmeta", 7);
        let third_party = dir.join("libserde.rmeta");
        fs::write(&third_party, b"serde").unwrap();
        let out = dir.join("libme.rmeta");
        fs::write(&out, b"me").unwrap();
        let record = dir.join(RECORD_NAME);

        // Zero sidecars anywhere -> no record written (stock behavior).
        write_record(&record, &[third_party.clone()], &[out.clone()]);
        assert!(!record.exists());

        // Mixed: ws has sidecar, third_party falls back to mtime.
        write_record(&record, &[ws.clone(), third_party.clone()], &[out.clone()]);
        assert!(record.exists());
        let plan = CutoffPlan {
            record: record.clone(),
            rmeta_deps: vec![ws.clone(), third_party.clone()],
            outputs: vec![out.clone()],
            per_item: Default::default(),
        };
        assert!(plan.has_matching_record());
        // Workspace dep rebuilt with same interface hash, third-party untouched -> cut off!
        fake_rmeta(&dir, "libws.rmeta", 7);
        assert!(plan.probe());
        plan.commit();
        // Third-party sidecarless dep rebuilt (mtime changed) -> conservative rebuild!
        filetime::set_file_mtime(&third_party, FileTime::from_unix_time(123, 0)).unwrap();
        assert!(!plan.probe());
        assert!(!record.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    fn write_fake_jritems(rmeta: &Path, crate_hash: [u8; 16], items: &[([u8; 16], [u8; 16])]) {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"JRIT0001");
        buf.extend_from_slice(&crate_hash);
        buf.extend_from_slice(&(items.len() as u32).to_le_bytes());
        for &(dph, h) in items {
            buf.extend_from_slice(&dph);
            buf.extend_from_slice(&h);
        }
        fs::write(items_sidecar_path(rmeta), buf).unwrap();
    }

    fn write_fake_jrdeps(
        rmeta: &Path,
        deps: &[(&str, Option<(bool, [u8; 16], &[([u8; 16], [u8; 16])])>)],
    ) {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"JRDP0001");
        buf.extend_from_slice(&(deps.len() as u32).to_le_bytes());
        for (name, reqs) in deps {
            buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
            buf.extend_from_slice(name.as_bytes());
            if let Some((read_crate_level, crate_hash, items)) = reqs {
                buf.push(1);
                buf.push(u8::from(*read_crate_level));
                buf.extend_from_slice(crate_hash);
                buf.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for &(dph, h) in *items {
                    buf.extend_from_slice(&dph);
                    buf.extend_from_slice(&h);
                }
            } else {
                buf.push(0);
            }
        }
        fs::write(deps_sidecar_path(rmeta), buf).unwrap();
    }

    #[test]
    fn per_item_cutoff_and_unused_dep() {
        let dir = std::env::temp_dir().join(format!("jr-cutoff-item-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let dep_used = fake_rmeta(&dir, "libused.rmeta", 1);
        let dep_unused = fake_rmeta(&dir, "libunused.rmeta", 10);
        let out = dir.join("libme.rmeta");
        fs::write(&out, b"me").unwrap();
        let record = dir.join(RECORD_NAME);

        let crate_h = [0xAA; 16];
        let item_used = ([0x01; 16], [0x11; 16]);
        let item_other = ([0x02; 16], [0x22; 16]);
        write_fake_jritems(&dep_used, crate_h, &[item_used, item_other]);
        // `libme` only loaded `libused` (reading `item_used`, plus crate-level) and never loaded `libunused`.
        write_fake_jrdeps(
            &out,
            &[("libused.rmeta", Some((true, crate_h, &[item_used])))],
        );

        write_record(
            &record,
            &[dep_used.clone(), dep_unused.clone()],
            &[out.clone()],
        );
        let plan = CutoffPlan {
            record: record.clone(),
            rmeta_deps: vec![dep_used.clone(), dep_unused.clone()],
            outputs: vec![out.clone()],
            per_item: Default::default(),
        };

        // 1. Unused transitive dep changes whole-crate iface -> CUT OFF!
        fake_rmeta(&dir, "libunused.rmeta", 99);
        assert!(plan.probe(), "unused transitive dep must not invalidate");
        plan.commit();

        // 2. Used dep changes an UNUSED public item (whole-crate iface changes, item_used unchanged) -> CUT OFF!
        fake_rmeta(&dir, "libused.rmeta", 2);
        let item_other_v2 = ([0x02; 16], [0x99; 16]);
        write_fake_jritems(&dep_used, crate_h, &[item_used, item_other_v2]);
        assert!(plan.probe(), "unused public item change must cut off");
        assert_eq!(plan.kind(), "items");
        plan.commit();

        // 3. Used dep changes the USED item -> MUST REBUILD!
        fake_rmeta(&dir, "libused.rmeta", 3);
        let item_used_v2 = ([0x01; 16], [0x77; 16]);
        write_fake_jritems(&dep_used, crate_h, &[item_used_v2, item_other_v2]);
        assert!(!plan.probe(), "used item change must rebuild");

        // 4. Re-record, then change crate_iface_hash (e.g. new trait impl) -> MUST REBUILD!
        write_fake_jritems(&dep_used, crate_h, &[item_used, item_other]);
        write_record(
            &record,
            &[dep_used.clone(), dep_unused.clone()],
            &[out.clone()],
        );
        fake_rmeta(&dir, "libused.rmeta", 4);
        write_fake_jritems(&dep_used, [0xBB; 16], &[item_used, item_other]);
        assert!(
            !plan.probe(),
            "crate-level hash change must rebuild when read_crate_level=true"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
