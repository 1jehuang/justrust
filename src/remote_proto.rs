//! Wire protocol between the local sync daemon, its clients, and the agent
//! on the remote compile machine.
//!
//! Every frame is `[u32 header len][header JSON][u32 payload len][payload]`,
//! big endian. The same framing runs over the ssh channel (daemon <-> agent)
//! and the daemon's unix socket (client <-> daemon), so a future hosted
//! backend only has to provide a byte stream.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

/// Bumped when frames change incompatibly. The daemon requires an agent
/// that answers in this version.
pub const VERSION: u32 = 5;
/// Oldest daemon protocol the agent still serves (v1 is v2 without
/// `Synced` and without write-failure reports, v2 is v3 without the
/// `Cache*` frames, v3 is v4 without `RunFiles`, v4 is v5 without
/// sync-guarded `RunSync` and client `RunState`).
pub const MIN_VERSION: u32 = 1;

/// Session bridge stderr, read by the sync daemon: the transport dropped and
/// the original session is being reattached. Here rather than with the
/// bridge because the daemon is also built where the bridge is not (Windows).
pub const INTERRUPTED: &str = "hosted: transport interrupted";
pub const RESTORED: &str = "hosted: transport restored after ";

/// Seconds without the machine, from a bridge's "restored" line.
pub fn restored_secs(line: &str) -> Option<f64> {
    line.trim()
        .strip_prefix(RESTORED)?
        .strip_suffix('s')?
        .parse()
        .ok()
        .filter(|secs: &f64| secs.is_finite() && *secs >= 0.0)
}

/// First version with the peer dependency cache (`Cache*` frames).
pub const CACHE_VERSION: u32 = 3;
/// First version whose agent sends `RunFiles` before `Exit`.
pub const RUN_FILES_VERSION: u32 = 4;
/// Daemon -> agent: older clients reject unknown run-file names.
pub const RELEASE_CAP: &str = "rustc-release-v1";

/// Run directory files a remote run ships back, so `justrust log`, `show`,
/// and every per-unit statistic work for remote runs as for local ones.
/// `summary.json` travels in `Exit` (it is rewritten locally).
pub const RUN_FILES: &[&str] = &[
    "rustc-release",
    "meta.json",
    "output.jsonl",
    "units.jsonl",
    "samples.jsonl",
    "processes.json",
    "scripts.jsonl",
    "fresh.jsonl",
];
/// Run metadata, not a Cargo environment input: caller Unix file creation mask.
pub const CLIENT_UMASK: &str = "JUSTRUST_CLIENT_UMASK";
/// Opt-in run metadata. Agents only send CPU frames to clients requesting
/// them, preserving compatibility with clients that treat all non-1 streams
/// as stderr. This flag is removed before spawning the recorded command.
pub const CLIENT_LIVE_CPU: &str = "JUSTRUST_LIVE_CPU";
pub const LIVE_CPU_STREAM: u8 = 3;

/// Per-file cap: a run log larger than this is truncated, not dropped.
const MAX_RUN_FILE: u64 = 64 << 20;

/// Pack the [`RUN_FILES`] present in `dir` as gzip of
/// `[u32 name len][name][u32 len][bytes]...`. Empty when none exist.
pub fn pack_run_files(dir: &std::path::Path, include_release: bool) -> Vec<u8> {
    let mut raw = Vec::new();
    for name in RUN_FILES {
        if *name == "rustc-release" && !include_release {
            continue;
        }
        let Ok(f) = std::fs::File::open(dir.join(name)) else {
            continue;
        };
        let mut data = Vec::new();
        if f.take(MAX_RUN_FILE).read_to_end(&mut data).is_err() {
            continue;
        }
        raw.extend_from_slice(&(name.len() as u32).to_be_bytes());
        raw.extend_from_slice(name.as_bytes());
        raw.extend_from_slice(&(data.len() as u32).to_be_bytes());
        raw.extend_from_slice(&data);
    }
    if raw.is_empty() {
        return raw;
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    if gz.write_all(&raw).is_err() {
        return Vec::new();
    }
    gz.finish().unwrap_or_default()
}

/// Write files packed by [`pack_run_files`] into `dir`. Only names in
/// [`RUN_FILES`] are accepted: the payload comes from another machine.
pub fn unpack_run_files(payload: &[u8], dir: &std::path::Path) -> Result<usize> {
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(payload)
        .take(RUN_FILES.len() as u64 * (MAX_RUN_FILE + 1024))
        .read_to_end(&mut raw)?;
    let mut r = &raw[..];
    let mut n = 0;
    let take = |r: &mut &[u8]| -> Result<Vec<u8>> {
        let mut len = [0u8; 4];
        r.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if len > r.len() {
            bail!("truncated run files");
        }
        let (a, b) = r.split_at(len);
        *r = b;
        Ok(a.to_vec())
    };
    while !r.is_empty() {
        let name = String::from_utf8(take(&mut r)?)?;
        let data = take(&mut r)?;
        if !RUN_FILES.contains(&name.as_str()) {
            bail!("unexpected run file {name:?}");
        }
        std::fs::write(dir.join(&name), data)?;
        n += 1;
    }
    Ok(n)
}

/// Where the sync daemon spent a run's time before the build could start.
/// Sent in `Flushed`. Milliseconds.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct SyncTiming {
    /// Waiting for the daemon's sync lock (another run was syncing).
    pub lock_ms: f64,
    /// Connecting or reconnecting to the build machine.
    pub link_ms: f64,
    /// Scanning, diffing, and sending sources (and full mirrors).
    pub push_ms: f64,
    /// Waiting for the machine to confirm it applied the sources.
    pub barrier_ms: f64,
    /// Parts of `link_ms` when this run had to connect (zero otherwise, and
    /// from older daemons). Machine ready: hosted lease or SSH master.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub link_ready_ms: f64,
    /// Checking or installing the machine's client, resolving the mirror path.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub link_install_ms: f64,
    /// Starting the session or agent and its handshake.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub link_session_ms: f64,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

/// Host-side monotonic durations, independent of the client's clock. This is
/// observational metadata only, never an input to Cargo or a cache key.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct RunTiming {
    /// Disk preflight, source activity protection, and worker scheduling.
    pub prepare_ms: f64,
    /// The complete recorder child, including setup and reporting around Cargo.
    pub execute_ms: f64,
    /// Durable activity finalization and post-build collection.
    pub finalize_ms: f64,
    /// Reading and packing run records, before sending the terminal frame.
    pub records_ms: f64,
}

/// One cache entry a peer has: enough to decide whether fetching it beats
/// compiling.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct OutInfo {
    pub out: String,
    /// Raw bytes of the entry's files (before compression).
    pub bytes: u64,
    /// Wall seconds the original compile took.
    pub wall: f64,
}

/// One entry from a peer's store journal.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct OfferItem {
    pub base: String,
    /// The depcache manifest line (`Entry` JSON).
    pub line: String,
    pub out: String,
    pub bytes: u64,
    pub wall: f64,
    /// Compiler that built it (`release` and `commit-hash` of `rustc -vV`).
    /// A peer only takes entries for compilers it has used itself.
    #[serde(default)]
    pub tc: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "t")]
pub enum Msg {
    /// First frame in both directions.
    Hello {
        version: u32,
        /// Optional capabilities in either direction (`remote_checkpoint::CAP`
        /// from the agent, `RELEASE_CAP` from the daemon). Older peers omit
        /// and ignore this field.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        caps: Vec<String>,
    },
    /// Payload is the file content. Written atomically (temp file + rename).
    Write {
        path: String,
        mode: u32,
    },
    /// Remove a file or directory tree.
    Delete {
        path: String,
    },
    Mkdir {
        path: String,
    },
    /// Everything under `path` was just mirrored out of band (rsync):
    /// forget earlier write failures there.
    Synced {
        path: String,
    },
    /// Only to agents with the `checkpoint` capability: every earlier frame
    /// under `path` is applied, remember that as `token`
    /// (`remote_checkpoint`). Not answered. Refused silently while a write
    /// or delete under `path` is still failed.
    Checkpoint {
        path: String,
        token: String,
    },
    /// Whether `path` still holds checkpoint `token` and every file in the
    /// payload (`remote_checkpoint::encode`) has its listed size. On success
    /// the agent replaces the token with `next`. Answered with `Verified`.
    Verify {
        id: u64,
        path: String,
        token: String,
        next: String,
    },
    Verified {
        id: u64,
        ok: bool,
        #[serde(default)]
        why: String,
    },
    /// Answered with `BarrierAck` once every earlier frame is applied.
    Barrier {
        id: u64,
    },
    /// `failed` lists every path whose last `Write`/`Delete` failed on the
    /// agent (cleared by a later successful one). Non-empty means the tree
    /// is not what the daemon sent: the daemon must not build on it.
    BarrierAck {
        id: u64,
        #[serde(default)]
        failed: Vec<String>,
        /// At least one current failure was "No space left on device" on the
        /// agent. Older agents never set it; older daemons ignore it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        disk_full: bool,
        /// Roots whose checkpoint another connection displaced since this
        /// one took it: something else wrote there, so the tree may not be
        /// what the daemon sent. Cleared by `Synced`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lost: Vec<String>,
    },
    /// Run `justrust <args>` in `cwd`. Client -> daemon also carries the
    /// source roots that must be synced first.
    Run {
        id: u64,
        cwd: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        #[serde(default)]
        roots: Vec<String>,
        /// Client -> daemon: may start a stopped machine (explicit
        /// `justrust remote ...`), not for automatic routing.
        #[serde(default)]
        start: bool,
        /// Run id to record under, so local and remote ids match.
        #[serde(default)]
        run_id: String,
    },
    /// v5: apply all preceding source frames, acknowledge their failures,
    /// then start only if none failed. Combines Barrier + Run without a
    /// second SSH round trip. Legacy Run keeps its original semantics.
    RunSync {
        id: u64,
        cwd: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        #[serde(default)]
        roots: Vec<String>,
        #[serde(default)]
        start: bool,
        #[serde(default)]
        run_id: String,
    },
    /// v5 daemon -> client: a run may now be executing even if its sync
    /// acknowledgement has not arrived. Never rerun locally on an ambiguous
    /// disconnect. False is sent only after a confirmed rejection.
    RunState {
        id: u64,
        may_have_started: bool,
        /// Observational daemon setup stage. Older peers omit or ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    /// Output of a run: payload bytes, stream 1 = stdout, 2 = stderr.
    /// Stream 3 is LiveCpu JSON, only after CLIENT_LIVE_CPU=1 opt-in.
    Out {
        id: u64,
        stream: u8,
    },
    /// Daemon -> client: the source was flushed to the machine.
    Flushed {
        id: u64,
        files: usize,
        ms: f64,
        machine: String,
        /// Remote paths are this prefix + the local absolute path (empty
        /// when the machine mirrors the same paths).
        #[serde(default)]
        prefix: String,
        /// Something the user should know about the mirror (files too
        /// large to sync), shown before the build output.
        #[serde(default)]
        note: String,
        /// Where `ms` went (absent from older daemons).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing: Option<SyncTiming>,
    },
    /// Sent just before `Exit` (v4+). Payload: [`pack_run_files`] of the
    /// remote run directory.
    RunFiles {
        id: u64,
    },
    /// The run ended. Payload: the remote run's summary.json, if recorded.
    Exit {
        id: u64,
        code: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing: Option<RunTiming>,
    },
    Cancel {
        id: u64,
    },
    /// Daemon -> client, just before `Exit`: how long the transport to the
    /// machine was down and being reattached while this run was in flight.
    LinkOutage {
        id: u64,
        ms: f64,
    },
    /// Infrastructure failure (not a build failure).
    Error {
        id: u64,
        msg: String,
    },
    /// Client -> daemon: report state.
    Ping,
    Pong {
        roots: Vec<String>,
        machine: String,
        pushed: u64,
        connected: bool,
        /// Identity of the daemon's binary; clients restart a stale daemon.
        build: String,
        /// Runs relayed right now.
        #[serde(default)]
        active: u64,
        /// Files not mirrored because they exceed the size limit.
        #[serde(default)]
        skipped: u64,
    },
    /// Client -> daemon: exit now.
    Shutdown,
    /// Client -> daemon: connect to the machine in the background if it is
    /// known to be up (never starts it), so the peer cache is ready.
    Warm,

    // Peer dependency cache (v3, `src/peercache.rs`). Requests flow in
    // both directions between daemon and agent, and from a machine's rustc
    // shims to its daemon or agent. Ids are the requester's: replies carry
    // the request's id.
    /// Which entries do you have for this base key?
    CacheQuery {
        id: u64,
        base: String,
    },
    /// Reply: manifest lines and, for each one whose outputs are present,
    /// its size and compile time.
    CacheLines {
        id: u64,
        lines: Vec<String>,
        outs: Vec<OutInfo>,
        /// Filled in by the requester's relay: bundles already in flight
        /// from this peer, and the measured throughput from it (compressed
        /// bytes/s, 0 when unknown).
        #[serde(default)]
        busy: u32,
        #[serde(default)]
        bw: f64,
    },
    /// Send me this entry as a bundle.
    CacheFetch {
        id: u64,
        out: String,
    },
    /// Reply to `CacheFetch`: one bundle chunk (payload). `last` ends the
    /// bundle. `ok: false` means not available (or failed mid-way).
    CacheData {
        id: u64,
        last: bool,
        ok: bool,
    },
    /// Every base key you have (reply `CacheKeySet`, payload: keys, one
    /// per line). Lets a relay answer most misses without a round trip.
    CacheKeys {
        id: u64,
    },
    CacheKeySet {
        id: u64,
    },
    /// Entries you stored since journal offset `since`.
    CacheList {
        id: u64,
        since: u64,
    },
    /// Reply to `CacheList`. `next` is the offset to ask from next time.
    CacheJournal {
        id: u64,
        items: Vec<OfferItem>,
        next: u64,
    },
    /// I can send you these entries: which do you lack? (reply `CacheWant`)
    CacheOffer {
        id: u64,
        items: Vec<OfferItem>,
    },
    CacheWant {
        id: u64,
        outs: Vec<String>,
    },
    /// Install this entry: one bundle chunk (payload) per frame, in order,
    /// installed when `last` arrives. The id is the sender's.
    CachePut {
        id: u64,
        base: String,
        line: String,
        out: String,
        last: bool,
    },
    /// Client -> daemon: POST `/v1/build/runs` over the daemon's persistent
    /// keep-alive HTTPS pool so admission avoids per-build DNS/TCP/TLS setup.
    HostedAdmit {
        key: String,
        body: String,
        #[serde(default)]
        timing: bool,
    },
    /// Daemon -> client: reply to `HostedAdmit`.
    HostedAdmitResp {
        code: u16,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_timing: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default)]
        ms: f64,
    },
    /// Client -> daemon: mirror/push dirty sources over an already-connected
    /// link while hosted admission is in flight. Never wakes a stopped host
    /// and never starts a build.
    PreSync {
        roots: Vec<String>,
    },
    /// Daemon -> client: reply to `PreSync`.
    PreSyncDone {
        files: usize,
        ms: f64,
    },
    /// Client -> daemon: check whether the daemon holds a live link and a
    /// recent clean hosted admission for this key, allowing overlapped warm
    /// admission (admission still runs and gates all output and exit).
    HostedWarmReady {
        key_hash: String,
    },
    /// Daemon -> client: reply to `HostedWarmReady`.
    HostedWarmReadyResp {
        ready: bool,
    },
}

pub fn write_frame<W: Write>(w: &mut W, msg: &Msg, payload: &[u8]) -> Result<()> {
    let h = serde_json::to_vec(msg)?;
    let mut buf = Vec::with_capacity(8 + h.len() + payload.len());
    buf.extend_from_slice(&(h.len() as u32).to_be_bytes());
    buf.extend_from_slice(&h);
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

/// `Ok(None)` on a clean end of stream.
pub fn read_frame<R: Read>(r: &mut R) -> Result<Option<(Msg, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let hl = u32::from_be_bytes(len) as usize;
    if hl > 64 << 20 {
        bail!("frame header too large ({hl} bytes): not a justrust stream");
    }
    let mut h = vec![0u8; hl];
    r.read_exact(&mut h)?;
    r.read_exact(&mut len)?;
    let pl = u32::from_be_bytes(len) as usize;
    let mut p = vec![0u8; pl];
    r.read_exact(&mut p)?;
    Ok(Some((serde_json::from_slice(&h)?, p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_timing_is_optional_and_old_receivers_ignore_it() {
        let old = br#"{"t":"Exit","id":7,"code":101}"#;
        let msg: Msg = serde_json::from_slice(old).unwrap();
        assert!(matches!(
            msg,
            Msg::Exit {
                id: 7,
                code: 101,
                timing: None
            }
        ));
        let timed = Msg::Exit {
            id: 7,
            code: 101,
            timing: Some(RunTiming {
                prepare_ms: 1.0,
                execute_ms: 20.0,
                finalize_ms: 2.0,
                records_ms: 3.0,
            }),
        };
        #[derive(Deserialize)]
        #[serde(tag = "t")]
        enum Legacy {
            Exit { id: u64, code: i32 },
        }
        let bytes = serde_json::to_vec(&timed).unwrap();
        assert!(matches!(
            serde_json::from_slice::<Legacy>(&bytes).unwrap(),
            Legacy::Exit { id: 7, code: 101 }
        ));
        let parsed: Msg = serde_json::from_slice(&bytes).unwrap();
        assert!(matches!(parsed, Msg::Exit { timing: Some(t), .. } if t.execute_ms == 20.0));
    }

    #[test]
    fn flushed_sync_timing_is_compatible_both_ways() {
        // An old daemon's Flushed (no timing) still parses.
        let old: Msg = serde_json::from_value(serde_json::json!({
            "t":"Flushed", "id":1, "files":2, "ms":3.5, "machine":"m"
        }))
        .unwrap();
        assert!(matches!(old, Msg::Flushed { timing: None, .. }));
        let t = SyncTiming {
            lock_ms: 1.0,
            link_ms: 2.0,
            push_ms: 3.0,
            barrier_ms: 4.0,
            ..Default::default()
        };
        let new = Msg::Flushed {
            id: 1,
            files: 2,
            ms: 10.0,
            machine: "m".into(),
            prefix: String::new(),
            note: String::new(),
            timing: Some(t),
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &new, &[]).unwrap();
        let (back, _) = read_frame(&mut &buf[..]).unwrap().unwrap();
        assert_eq!(back, new);
    }
    #[test]
    fn hello_capabilities_are_invisible_to_older_peers() {
        let plain = serde_json::to_value(Msg::Hello {
            version: VERSION,
            caps: vec![],
        })
        .unwrap();
        assert_eq!(plain, serde_json::json!({"t":"Hello","version":VERSION}));
        let old: Msg = serde_json::from_value(plain).unwrap();
        assert_eq!(
            old,
            Msg::Hello {
                version: VERSION,
                caps: vec![]
            }
        );
    }

    #[test]
    fn barrier_ack_disk_full_is_compatible_both_ways() {
        // An old agent's ack (no field) reads as not disk-full.
        let old: Msg = serde_json::from_value(serde_json::json!({
            "t":"BarrierAck", "id":3, "failed":["/w/a.rs"]
        }))
        .unwrap();
        assert_eq!(
            old,
            Msg::BarrierAck {
                id: 3,
                failed: vec!["/w/a.rs".into()],
                disk_full: false,
                lost: vec![],
            }
        );
        // A healthy ack omits the field, so it is byte-identical for old daemons.
        let healthy = serde_json::to_value(Msg::BarrierAck {
            id: 4,
            failed: vec![],
            disk_full: false,
            lost: vec![],
        })
        .unwrap();
        assert!(healthy.get("disk_full").is_none(), "{healthy}");
        assert!(healthy.get("lost").is_none(), "{healthy}");
        // A disk-full ack carries it and round-trips.
        let full = Msg::BarrierAck {
            id: 5,
            failed: vec!["/w/b.rs".into()],
            disk_full: true,
            lost: vec!["/w".into()],
        };
        let v = serde_json::to_value(&full).unwrap();
        assert_eq!(v["disk_full"], serde_json::json!(true));
        assert_eq!(serde_json::from_value::<Msg>(v).unwrap(), full);
    }

    #[test]
    fn submission_phase_is_optional_and_does_not_imply_launch() {
        let legacy: Msg = serde_json::from_value(serde_json::json!({
            "t": "RunState", "id": 10, "may_have_started": false
        }))
        .unwrap();
        assert_eq!(
            legacy,
            Msg::RunState {
                id: 10,
                may_have_started: false,
                phase: None
            }
        );
        let progress = Msg::RunState {
            id: 10,
            may_have_started: false,
            phase: Some("waiting for sync lock".into()),
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &progress, &[]).unwrap();
        assert_eq!(read_frame(&mut &buf[..]).unwrap().unwrap().0, progress);
    }

    #[test]
    fn guarded_run_and_submission_state_roundtrip_without_changing_legacy_run() {
        let legacy: Msg = serde_json::from_value(serde_json::json!({
            "t":"Run", "id":9, "cwd":"/proj", "args":["check"], "env":[]
        }))
        .unwrap();
        assert!(matches!(legacy, Msg::Run { id: 9, .. }));
        let guarded: Msg = serde_json::from_value(serde_json::json!({
            "t":"RunSync", "id":10, "cwd":"/proj", "args":["check"], "env":[]
        }))
        .unwrap();
        let mut buf = Vec::new();
        write_frame(&mut buf, &guarded, &[]).unwrap();
        for state in [true, false] {
            write_frame(
                &mut buf,
                &Msg::RunState {
                    id: 10,
                    may_have_started: state,
                    phase: None,
                },
                &[],
            )
            .unwrap();
        }
        let mut input = &buf[..];
        assert_eq!(read_frame(&mut input).unwrap().unwrap().0, guarded);
        for state in [true, false] {
            assert_eq!(
                read_frame(&mut input).unwrap().unwrap().0,
                Msg::RunState {
                    id: 10,
                    may_have_started: state,
                    phase: None,
                }
            );
        }
        assert!(read_frame(&mut input).unwrap().is_none());
    }

    #[test]
    fn roundtrip() {
        let mut buf = Vec::new();
        let m = Msg::Write {
            path: "/a/b.rs".into(),
            mode: 0o644,
        };
        write_frame(&mut buf, &m, b"fn main() {}").unwrap();
        write_frame(&mut buf, &Msg::Barrier { id: 7 }, &[]).unwrap();
        let mut r = &buf[..];
        let (a, p) = read_frame(&mut r).unwrap().unwrap();
        assert_eq!(a, m);
        assert_eq!(p, b"fn main() {}");
        let (b, p) = read_frame(&mut r).unwrap().unwrap();
        assert_eq!(b, Msg::Barrier { id: 7 });
        assert!(p.is_empty());
        assert!(read_frame(&mut r).unwrap().is_none());
    }

    #[test]
    fn run_files_roundtrip_and_reject_foreign_names() {
        let base = std::env::temp_dir().join(format!("jr-runfiles-{}", std::process::id()));
        let (src, dst) = (base.join("src"), base.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("output.jsonl"), b"{\"l\":\"error\"}\n").unwrap();
        std::fs::write(src.join("units.jsonl"), b"{}\n").unwrap();
        std::fs::write(src.join("secret"), b"no").unwrap();
        std::fs::write(src.join("rustc-release"), b"1.101.0").unwrap();
        let p = pack_run_files(&src, false);
        assert_eq!(unpack_run_files(&p, &dst).unwrap(), 2);
        assert!(!dst.join("rustc-release").exists());
        assert_eq!(
            unpack_run_files(&pack_run_files(&src, true), &dst).unwrap(),
            3
        );
        assert_eq!(
            std::fs::read(dst.join("rustc-release")).unwrap(),
            b"1.101.0"
        );
        assert_eq!(
            std::fs::read(dst.join("output.jsonl")).unwrap(),
            b"{\"l\":\"error\"}\n"
        );
        assert!(!dst.join("secret").exists());
        assert!(pack_run_files(&base.join("none"), true).is_empty());

        // A hostile payload naming a path outside the allow-list is refused.
        let mut raw = Vec::new();
        for part in [&b"../x"[..], b"data"] {
            raw.extend_from_slice(&(part.len() as u32).to_be_bytes());
            raw.extend_from_slice(part);
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw).unwrap();
        assert!(unpack_run_files(&gz.finish().unwrap(), &dst).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_garbage() {
        let mut r = &b"\xff\xff\xff\xffnope"[..];
        assert!(read_frame(&mut r).is_err());
    }

    #[test]
    fn hosted_warm_ready_round_trip() {
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &Msg::HostedWarmReady {
                key_hash: "abc123".into(),
            },
            &[],
        )
        .unwrap();
        write_frame(&mut buf, &Msg::HostedWarmReadyResp { ready: true }, &[]).unwrap();
        let mut cur = buf.as_slice();
        let (req, p1) = read_frame(&mut cur).unwrap().unwrap();
        let (resp, p2) = read_frame(&mut cur).unwrap().unwrap();
        assert!(p1.is_empty() && p2.is_empty());
        assert!(matches!(req, Msg::HostedWarmReady { key_hash } if key_hash == "abc123"));
        assert!(matches!(resp, Msg::HostedWarmReadyResp { ready: true }));
    }
}
