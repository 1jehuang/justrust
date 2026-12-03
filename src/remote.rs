//! The remote compile machine: provisioning, power, and status.
//!
//! First step toward the remote compile service (docs/remote.md). justrust
//! owns one EC2 machine per user, created and controlled through the `aws`
//! CLI so we take no SDK dependency. The machine stops itself when idle, so
//! it costs nothing while you are not building.
//!
//! ```text
//! ~/.justrust/remote/
//!   state.json      instance id, region, type, ssh key, hourly price
//!   id_ed25519      ssh key used only for the remote machine
//!   probe-v3.json      last ssh probe (load, cores, toolchain), cached for status
//! ```

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::remote_backend::Backend;

const NAME: &str = "justrust-remote";
const DEFAULT_REGION: &str = "us-west-2";
const DEFAULT_TYPE: &str = "c7i.8xlarge";
const DEFAULT_IDLE_MINUTES: u32 = 30;
// 200 GB filled up: Desktop's warm target dirs are 30 to 37 GB each (14 to
// 19 GB of it incremental), and benchmark stacks keep one per stack. gp3
// costs about $0.08/GB-month, so 500 GB is ~$40/month while the disk exists.
const DISK_GB: u32 = 500;
pub(crate) const SSH_USER: &str = "ubuntu";
/// How long a cached probe is reused by `status` before re-probing over ssh.
const PROBE_TTL: f64 = 30.0;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct State {
    pub instance_id: String,
    pub region: String,
    pub instance_type: String,
    pub spot: bool,
    pub idle_minutes: u32,
    pub created: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Probe {
    pub at: f64,
    pub ok: bool,
    pub rtt_ms: Option<f64>,
    pub cores: Option<u32>,
    pub load1: Option<f64>,
    pub mem_total_gb: Option<f64>,
    pub mem_used_gb: Option<f64>,
    pub disk_used_pct: Option<f64>,
    pub rustc: Option<String>,
    pub ready: bool,
    pub idle_left_min: Option<f64>,
    pub uptime_s: Option<f64>,
    /// Hottest plausible sensor in degrees C. EC2 VMs expose none.
    #[serde(default)]
    pub temp_c: Option<f64>,
    pub error: Option<String>,
    /// ssh destination probed (hosted), so a cached probe of another
    /// host is never shown.
    #[serde(default)]
    pub dest: Option<String>,
    /// EC2 instance metadata from the machine itself (IMDSv2), so every
    /// backend reports what it ran on.
    #[serde(default)]
    pub instance_type: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub spot: bool,
    /// `uname -sm` of the machine (`Darwin arm64`, `Linux x86_64`).
    #[serde(default)]
    pub platform: Option<String>,
    /// What the machine would build with, in display order: the default
    /// hosted toolchain and its parts, the linkers, the C toolchain, the OS.
    /// Read from the machine itself, never assumed from this client.
    #[serde(default)]
    pub agent_binary_changed_at: Option<u64>,
    #[serde(default)]
    pub versions: Vec<Version>,
    /// The filesystem holding the build roots (`$HOME`), which on hosted is
    /// a separate data disk (`/work`), not `/`.
    #[serde(default)]
    pub build_disk: Option<BuildDisk>,
    /// Hypervisor product (`Cloud Hypervisor`, `Amazon EC2`), from DMI.
    #[serde(default)]
    pub virt: Option<String>,
    /// The machine is a slot microVM on a shared pool host.
    #[serde(default)]
    pub pool_slot: bool,
    /// Tightest cgroup v2 `memory.max` above the session, in GiB, when set.
    /// The VM's own memory (`mem_total_gb`) is the hard tenant limit.
    #[serde(default)]
    pub mem_limit_gb: Option<f64>,
    /// Memory the host's virtio balloon currently holds back from an idle
    /// slot. The pool host returns it as soon as the slot starts working.
    #[serde(default)]
    pub balloon_gb: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct BuildDisk {
    pub mount: String,
    pub total_gb: f64,
    pub free_gb: f64,
}

impl BuildDisk {
    pub fn used_pct(&self) -> f64 {
        if self.total_gb <= 0.0 {
            return 0.0;
        }
        100.0 * (1.0 - self.free_gb / self.total_gb)
    }
}

/// One named version reported by a build machine (`rustc`, `wild`, `os`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Version {
    pub name: String,
    pub value: String,
}

/// The local sync daemon, from its socket (no network).
#[derive(Serialize, Debug, Default, Clone, PartialEq)]
pub struct DaemonState {
    /// Holds a live session to the machine's agent.
    pub connected: bool,
    pub machine: String,
    /// Source roots it keeps mirrored.
    pub roots: Vec<String>,
    pub files_pushed: u64,
}

#[derive(Serialize, Debug, Default)]
pub struct Status {
    pub configured: bool,
    /// hosted or aws (legacy), or none.
    pub backend: String,
    /// hosted: the machine's address.
    pub host: Option<String>,
    pub instance_id: Option<String>,
    pub region: Option<String>,
    pub instance_type: Option<String>,
    pub spot: bool,
    /// EC2 state: pending, running, stopping, stopped, terminated, missing.
    pub state: String,
    pub public_ip: Option<String>,
    pub launch_time: Option<String>,
    pub running_s: Option<f64>,
    pub hourly_usd: Option<f64>,
    pub session_usd: Option<f64>,
    pub probe: Option<Probe>,
    pub error: Option<String>,
    /// This client: `justrust <version>`, and whether it is a published
    /// release or a source build (which a version number cannot tell apart).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client: String,
    /// None when the daemon is not running.
    pub daemon: Option<DaemonState>,
    /// JUSTRUST_REMOTE when set (auto, 0, 1).
    pub routing: Option<String>,
    /// Requested local builds must give a reason (`--local=<why>`).
    pub local_reason_required: bool,
    /// hosted backend: account, credits, server-side host state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosted: Option<crate::remote_hosted::HostedStatus>,
    /// A Jcode API key is present.
    pub signed_in: bool,
    /// `justrust login --no-wait` waiting for the user to open this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_login_url: Option<String>,
    /// Hosted builds left and the next step, from /me.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builds: Option<crate::remote_hosted::Builds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

pub(crate) fn dir() -> Result<PathBuf> {
    let d = crate::paths::home()?.join("remote");
    std::fs::create_dir_all(&d)?;
    Ok(d)
}

fn key_path() -> Result<PathBuf> {
    Ok(dir()?.join("id_ed25519"))
}

fn load_state() -> Result<Option<State>> {
    let p = dir()?.join("state.json");
    match std::fs::read(&p) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).context("state.json")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn save_state(s: &State) -> Result<()> {
    std::fs::write(dir()?.join("state.json"), serde_json::to_vec_pretty(s)?)?;
    Ok(())
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Run `aws ... --output json` in `region` and parse the result.
fn aws(region: &str, args: &[&str]) -> Result<serde_json::Value> {
    let out = Command::new("aws")
        .args(args)
        .args(["--region", region, "--output", "json"])
        .stdin(Stdio::null())
        .output()
        .context("running the aws CLI (is it installed?)")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("aws {}: {}", args.join(" "), err.trim());
    }
    if out.stdout.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(serde_json::Value::Null);
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn s(v: &serde_json::Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

struct Described {
    state: String,
    ip: Option<String>,
    launch: Option<String>,
    az: Option<String>,
}

fn describe(st: &State) -> Result<Described> {
    let v = aws(
        &st.region,
        &[
            "ec2",
            "describe-instances",
            "--instance-ids",
            &st.instance_id,
        ],
    );
    let v = match v {
        Ok(v) => v,
        Err(e) if e.to_string().contains("InvalidInstanceID") => {
            return Ok(Described {
                state: "missing".into(),
                ip: None,
                launch: None,
                az: None,
            });
        }
        Err(e) => return Err(e),
    };
    let i = &v["Reservations"][0]["Instances"][0];
    let d = Described {
        state: s(&i["State"]["Name"]).unwrap_or_else(|| "missing".into()),
        ip: s(&i["PublicIpAddress"]),
        launch: s(&i["LaunchTime"]),
        az: s(&i["Placement"]["AvailabilityZone"]),
    };
    remember_ip(&d);
    Ok(d)
}

/// Keep the cached IP (what routing and the sync daemon connect to) equal
/// to what AWS reports: the public IP changes on every start, and a stale
/// one made every remote call time out until something rewrote the file.
fn remember_ip(d: &Described) {
    let Ok(dir) = dir() else { return };
    let f = dir.join("ip");
    match (&d.ip, d.state.as_str()) {
        (Some(ip), "running") => {
            if std::fs::read_to_string(&f).ok().as_deref().map(str::trim) != Some(ip.as_str()) {
                let _ = std::fs::write(&f, ip);
            }
        }
        (_, "stopped" | "stopping" | "terminated" | "shutting-down" | "missing") => {
            let _ = std::fs::remove_file(&f);
        }
        _ => {}
    }
}

fn parse_time(t: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(t)
        .ok()
        .map(|d| d.timestamp() as f64)
}

/// Current price per hour: spot price in the instance's AZ, or a table of
/// on-demand prices. Cached for an hour.
fn hourly_price(st: &State, az: Option<&str>) -> Option<f64> {
    let cache = dir().ok()?.join("price.json");
    if let Ok(b) = std::fs::read(&cache)
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b)
        && now() - v["at"].as_f64().unwrap_or(0.0) < 3600.0
        && v["type"].as_str() == Some(&st.instance_type)
    {
        return v["usd"].as_f64();
    }
    let usd = if st.spot {
        let mut args = vec![
            "ec2",
            "describe-spot-price-history",
            "--instance-types",
            &st.instance_type,
            "--product-descriptions",
            "Linux/UNIX",
            "--max-items",
            "1",
        ];
        if let Some(az) = az {
            args.extend(["--availability-zone", az]);
        }
        aws(&st.region, &args).ok().and_then(|v| {
            v["SpotPriceHistory"][0]["SpotPrice"]
                .as_str()
                .and_then(|p| p.parse().ok())
        })
    } else {
        on_demand_price(&st.instance_type)
    }?;
    let _ = std::fs::write(
        &cache,
        serde_json::json!({"at": now(), "type": st.instance_type, "usd": usd}).to_string(),
    );
    Some(usd)
}

fn on_demand_price(t: &str) -> Option<f64> {
    // us-west-2 Linux on-demand, USD/hour.
    Some(match t {
        "c7i.4xlarge" => 0.714,
        "c7i.8xlarge" => 1.428,
        "c7i.16xlarge" => 2.856,
        "c7a.8xlarge" => 1.642,
        "c8i.8xlarge" => 1.499,
        _ => return None,
    })
}

/// Status of whichever backend is configured, plus the sync daemon.
/// `probe`: refresh a probe older than PROBE_TTL over ssh. The daemon part
/// never touches the network.
pub fn collect(probe: bool) -> Status {
    let mut out = match crate::remote_backend::load() {
        None => Status {
            state: "unconfigured".into(),
            backend: "none".into(),
            ..Default::default()
        },
        Some(Backend::Aws) => collect_aws(probe),
        Some(Backend::Hosted) => collect_hosted(probe),
        Some(Backend::Ssh { host, opts }) => collect_ssh(&host, &opts, probe),
    };
    out.client = client_identity();
    // Native Windows sessions never use the Unix sync daemon.
    out.daemon = if out.backend == "hosted" && !hosted_unix_metrics() {
        None
    } else {
        daemon_state()
    };
    out.signed_in = crate::remote_hosted::signed_in();
    out.pending_login_url = crate::account::load_pending().map(|p| p.url);
    out.builds = out.hosted.as_ref().and_then(|h| h.builds.clone());
    out.next_step = out
        .builds
        .as_ref()
        .and_then(|b| b.next_step.clone())
        .or_else(|| (!out.signed_in).then(|| "login".into()));
    out.routing = std::env::var("JUSTRUST_REMOTE")
        .ok()
        .filter(|v| !v.is_empty());
    out.local_reason_required = crate::route::require_local_reason();
    out
}

fn daemon_state() -> Option<DaemonState> {
    let (roots, machine, files_pushed, connected) = crate::remote_daemon::status()?;
    Some(DaemonState {
        connected,
        machine,
        roots,
        files_pushed,
    })
}

// Invalid selections must not expose Linux session data either.
fn hosted_unix_metrics() -> bool {
    matches!(crate::remote_windows::selected(), Ok(false))
}

/// `justrust <version> (published release)` or `(source build)`.
fn client_identity() -> String {
    format!(
        "justrust {} ({})",
        crate::update::VERSION,
        if crate::update::release_build() {
            "published release"
        } else {
            "source build"
        }
    )
}

fn collect_hosted(probe: bool) -> Status {
    let h = crate::remote_hosted::status_cached(probe);
    let mut out = Status {
        configured: true,
        backend: "hosted".into(),
        host: h.address.clone(),
        state: h
            .host_state
            .clone()
            .unwrap_or_else(|| if h.connected { "running" } else { "unknown" }.into()),
        error: h.error.clone(),
        ..Default::default()
    };
    // The legacy hosted probe cache describes Linux only. Preserve API status
    // and errors, but never substitute a previous Linux machine for Windows.
    if !hosted_unix_metrics() {
        out.hosted = Some(h);
        return out;
    }
    if h.connected
        && let Some(t) = crate::remote_hosted::cached_target()
    {
        let cached = cached_probe_file(HOSTED_PROBE).filter(|p| p.dest.as_deref() == Some(&t.dest));
        out.probe = if probe && cached.as_ref().is_none_or(|p| !probe_fresh(p)) {
            let p = run_probe_ssh(&t);
            save_probe(HOSTED_PROBE, &p);
            Some(p)
        } else {
            cached
        };
    } else {
        // Machine identity outlives the session: keep the last one seen.
        out.probe = cached_probe_file(HOSTED_PROBE).map(|mut p| {
            p.ok = false;
            p.error = Some("no session open (`justrust remote up`)".into());
            p
        });
    }
    if let Some(p) = &out.probe {
        out.instance_type = p.instance_type.clone();
        out.region = p.region.clone();
        out.spot = p.spot;
        out.public_ip = h.address.clone();
    }
    out.state = hosted_state(&out.state, &h, out.probe.as_ref());
    out.hosted = Some(h);
    out
}

/// The host endpoint reports only dedicated EC2 instances: a pool slot has
/// none, so it says `absent` while a session is open on that slot.
fn hosted_state(api: &str, h: &crate::remote_hosted::HostedStatus, p: Option<&Probe>) -> String {
    let pooled = h.pool.is_some() || p.is_some_and(|p| p.ok && p.pool_slot);
    if api == "absent" && h.connected && pooled {
        "running".into()
    } else {
        api.into()
    }
}

fn collect_aws(probe: bool) -> Status {
    let mut out = Status {
        state: "unconfigured".into(),
        backend: "aws".into(),
        ..Default::default()
    };
    let st = match load_state() {
        Ok(Some(st)) => st,
        Ok(None) => return out,
        Err(e) => {
            out.state = "error".into();
            out.error = Some(e.to_string());
            return out;
        }
    };
    out.configured = true;
    out.instance_id = Some(st.instance_id.clone());
    out.region = Some(st.region.clone());
    out.instance_type = Some(st.instance_type.clone());
    out.spot = st.spot;
    let d = match describe(&st) {
        Ok(d) => d,
        Err(e) => {
            out.state = "error".into();
            out.error = Some(first_line(&e.to_string()));
            out.probe = cached_probe();
            return out;
        }
    };
    out.state = d.state.clone();
    out.public_ip = d.ip.clone();
    out.launch_time = d.launch.clone();
    out.hourly_usd = hourly_price(&st, d.az.as_deref());
    if d.state == "running" {
        out.running_s = d.launch.as_deref().and_then(parse_time).map(|t| now() - t);
        if let (Some(r), Some(p)) = (out.running_s, out.hourly_usd) {
            out.session_usd = Some(r / 3600.0 * p);
        }
        if let Some(ip) = &d.ip {
            out.probe = match cached_probe() {
                Some(p) if !probe || probe_fresh(&p) => Some(p),
                _ if probe => {
                    let p = run_probe(ip);
                    // A timeout usually means our public IP changed (new
                    // network) and the security group no longer admits it.
                    if !p.ok
                        && p.error.as_deref().is_some_and(|e| e.contains("timed out"))
                        && ensure_security_group(&st.region).is_ok()
                    {
                        Some(run_probe(ip))
                    } else {
                        Some(p)
                    }
                }
                other => other,
            };
        }
    }
    out
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

// Bump the suffix when Probe gains fields: long-running status bars on the
// previous release keep rewriting the old file without them (v3: build disk,
// pool slot, VM and cgroup memory limits).
const AWS_PROBE: &str = "probe-v3.json";
const HOSTED_PROBE: &str = "probe-hosted-v3.json";
const SSH_PROBE: &str = "probe-ssh-v3.json";

/// This host as `uname -sm` prints it (`Linux x86_64`, `Darwin arm64`).
pub fn local_platform() -> String {
    let os = match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        other => other,
    };
    let arch = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        (_, arch) => arch,
    };
    format!("{os} {arch}")
}

/// Whether a machine reporting `uname -sm` as `remote` runs other code than
/// this host: its executables do not run here. Linux names 64-bit Arm
/// `aarch64`, macOS `arm64`.
pub fn platform_differs(remote: &str, local: &str) -> bool {
    let norm = |s: &str| s.trim().replace("arm64", "aarch64");
    norm(remote) != norm(local)
}

/// `uname -sm` of the ssh backend's machine: from the last probe of this
/// host, else probed now (one ssh, then cached).
pub fn ssh_platform(host: &str, opts: &[String]) -> Option<String> {
    if let Some(p) = cached_probe_file(SSH_PROBE)
        .filter(|p| p.ok && p.dest.as_deref() == Some(host))
        .and_then(|p| p.platform)
    {
        return Some(p);
    }
    let t = crate::remote_backend::ssh_target(host, opts).ok()?;
    let p = run_probe_ssh(&t);
    save_probe(SSH_PROBE, &p);
    p.platform.filter(|_| p.ok)
}

fn collect_ssh(host: &str, opts: &[String], probe: bool) -> Status {
    let mut out = Status {
        configured: true,
        backend: "ssh".into(),
        host: Some(host.to_owned()),
        state: "running".into(),
        ..Default::default()
    };
    let cached = cached_probe_file(SSH_PROBE).filter(|p| p.dest.as_deref() == Some(host));
    let p = match cached {
        Some(p) if !probe || probe_fresh(&p) => Some(p),
        _ if probe => match crate::remote_backend::ssh_target(host, opts) {
            Ok(t) => {
                let p = run_probe_ssh(&t);
                save_probe(SSH_PROBE, &p);
                Some(p)
            }
            Err(e) => {
                out.state = "error".into();
                out.error = Some(e.to_string());
                None
            }
        },
        other => other,
    };
    if let Some(p) = &p {
        if !p.ok {
            out.state = "unreachable".into();
            out.error = p.error.clone();
        }
        out.instance_type = p.instance_type.clone();
        out.region = p.region.clone();
        out.spot = p.spot;
    }
    out.probe = p;
    out
}

/// A cached probe this client can show as is. One written by an older
/// client (a status bar still on the previous release) has no versions:
/// every successful probe from this client reports at least the kernel.
fn probe_fresh(p: &Probe) -> bool {
    now() - p.at < PROBE_TTL && !(p.ok && p.versions.is_empty())
}

fn cached_probe() -> Option<Probe> {
    cached_probe_file(AWS_PROBE)
}

fn cached_probe_file(name: &str) -> Option<Probe> {
    let b = std::fs::read(dir().ok()?.join(name)).ok()?;
    serde_json::from_slice(&b).ok()
}

/// ssh options shared by every connection to the machine. ControlMaster
/// keeps one authenticated connection open for 10 minutes, so each later
/// ssh or rsync costs one round trip instead of a full handshake.
pub(crate) fn ssh_opts() -> Result<Vec<String>> {
    let d = dir()?;
    Ok(vec![
        "-i".into(),
        key_path()?.display().to_string(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", d.join("known_hosts").display()),
        "-o".into(),
        "ConnectTimeout=5".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "LogLevel=ERROR".into(),
        "-o".into(),
        "ControlMaster=auto".into(),
        "-o".into(),
        format!("ControlPath={}", crate::remote_backend::control_path(&d)),
        "-o".into(),
        "ControlPersist=600".into(),
        "-o".into(),
        "ServerAliveInterval=15".into(),
    ])
}

pub(crate) fn ssh_base(ip: &str) -> Result<Command> {
    let mut c = Command::new("ssh");
    c.args(ssh_opts()?).arg(format!("{SSH_USER}@{ip}"));
    Ok(c)
}

/// Last known IP of a running machine (no network). Cleared on stop.
pub(crate) fn cached_ip() -> Option<String> {
    let ip = std::fs::read_to_string(dir().ok()?.join("ip")).ok()?;
    let ip = ip.trim();
    (!ip.is_empty()).then(|| ip.to_string())
}

/// Append a line to ~/.justrust/remote/events.log.
pub(crate) fn log_event(msg: &str) {
    if let Ok(d) = dir() {
        let _ = crate::paths::append_line(
            &d.join("events.log"),
            &format!("{} {msg}", chrono::Local::now().format("%F %T")),
        );
    }
}

pub(crate) fn instance_id() -> Option<String> {
    load_state().ok().flatten().map(|s| s.instance_id)
}

pub(crate) fn describe_short() -> Option<String> {
    let st = load_state().ok().flatten()?;
    Some(format!("{} {}", st.instance_type, st.region))
}

/// The machine's IP, starting it first if it is stopped. Fast path: the
/// last known IP answers over the shared ssh connection (no aws call).
pub(crate) fn ensure_running() -> Result<String> {
    let ip_file = dir()?.join("ip");
    if let Ok(ip) = std::fs::read_to_string(&ip_file) {
        let ip = ip.trim().to_string();
        if !ip.is_empty() && ssh_ready(&ip) {
            return Ok(ip);
        }
    }
    let st = load_state()?.context("no remote machine yet: run `justrust remote up`")?;
    let mut d = describe(&st)?;
    if d.state != "running" || d.ip.is_none() {
        eprintln!("justrust remote: machine is {}, starting it...", d.state);
        up(UpOptions {
            region: None,
            instance_type: None,
            on_demand: false,
            idle_minutes: None,
        })?;
        d = describe(&st)?;
    }
    let ip = d.ip.context("machine has no public IP")?;
    // Wait for sshd and first-boot setup.
    for i in 0..100 {
        if ssh_ready(&ip) {
            std::fs::write(&ip_file, &ip)?;
            return Ok(ip);
        }
        if i == 0 {
            eprintln!("justrust remote: waiting for the machine to be ready...");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    bail!("remote machine at {ip} did not become ready")
}

fn ssh_ready(ip: &str) -> bool {
    ssh_base(ip)
        .and_then(|mut c| {
            Ok(c.arg("test -f /var/lib/justrust/ready")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .status()?)
        })
        .map(|s| s.success())
        .unwrap_or(false)
}

fn tcp_rtt(ip: &str) -> Option<f64> {
    let addr: std::net::SocketAddr = format!("{ip}:22").parse().ok()?;
    let mut best: Option<f64> = None;
    for _ in 0..3 {
        let t = Instant::now();
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok() {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            best = Some(best.map_or(ms, |b: f64| b.min(ms)));
        }
    }
    best
}

const PROBE_SCRIPT: &str = r#"
PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$HOME/.homebrew/bin:/usr/local/bin:$PATH"
os=$(uname -s 2>/dev/null)
if [ "$os" = "Darwin" ]; then
  sysctl -n hw.logicalcpu 2>/dev/null || echo 0
  sysctl -n vm.loadavg 2>/dev/null | awk '{gsub(/[{}]/,""); print $1}'
  total=$(sysctl -n hw.memsize 2>/dev/null || echo 0)
  psize=$(sysctl -n hw.pagesize 2>/dev/null || echo 16384)
  vm_stat 2>/dev/null | awk -v t="$total" -v p="$psize" '
    /Pages active:/{a=$3}
    /Pages wired down:/{w=$4}
    /Pages occupied by compressor:/{c=$5}
    END{
      gsub(/\./,"",a); gsub(/\./,"",w); gsub(/\./,"",c);
      used=(a+w+c)*p;
      printf "%.2f %.2f\n", t/1073741824, used/1073741824
    }'
  df -Pk "$HOME" 2>/dev/null | tail -1 | awk '{gsub(/%/,"",$5); print $5}'
  (rustc --version 2>/dev/null || echo none)
  echo ready
  echo -
  boot=$(sysctl -n kern.boottime 2>/dev/null | sed -n 's/.*{ sec = \([0-9]*\).*/\1/p')
  if [ -n "$boot" ]; then echo $(( $(date +%s) - boot )); else echo -; fi
  echo -
  chip=$(sysctl -n machdep.cpu.brand_string 2>/dev/null)
  arch=$(uname -m 2>/dev/null)
  echo "${chip:-macOS} ($arch)"
  sw_vers -productVersion 2>/dev/null | awk '{print "macOS "$1}'
  echo on-demand
else
  nproc
  cut -d' ' -f1 /proc/loadavg
  awk '/MemTotal/{t=$2}/MemAvailable/{a=$2}END{printf "%.2f %.2f\n", t/1048576, (t-a)/1048576}' /proc/meminfo
  df --output=pcent "$HOME" | tail -1 | tr -dc 0-9; echo
  (~/.cargo/bin/rustc --version 2>/dev/null || rustc --version 2>/dev/null || echo none)
  test -f /var/lib/justrust/ready -o -f /opt/jcode-build/ready && echo ready || echo setup
  if [ -f /var/lib/justrust/idle-left ]; then cat /var/lib/justrust/idle-left
  elif [ -x /opt/jcode-build/idle.sh ]; then s=$(cat /run/jcode-build-idle-since 2>/dev/null || date +%s); echo $(( (1800 - $(date +%s) + s) / 60 ))
  else echo -; fi
  cut -d' ' -f1 /proc/uptime
  cat /sys/class/thermal/thermal_zone*/temp /sys/class/hwmon/hwmon*/temp*_input 2>/dev/null | awk '$1>1000&&$1<150000{if($1>m)m=$1}END{if(m)printf "%.1f\n",m/1000; else print "-"}'
  t=$(curl -sf -m 1 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token 2>/dev/null)
  m() { [ -n "$t" ] && curl -sf -m 1 -H "X-aws-ec2-metadata-token: $t" "http://169.254.169.254/latest/meta-data/$1" 2>/dev/null; echo; }
  m instance-type
  m placement/region
  m instance-life-cycle
fi
uname -sm
v() { [ -n "$2" ] && printf 'v\t%s\t%s\n' "$1" "$2"; }
a=$(ls -t "$HOME"/.justrust/remote/session-executables/*/justrust 2>/dev/null | head -1)
if [ -n "$JR_TC" ]; then
  root="${JUSTRUST_HOME:-$HOME/.justrust}/toolchains"
  layout=$([ -n "$a" ] && "$a" __probe-toolchain "$JR_TC" 2>/dev/null)
  tc=
  case "$layout" in
    managed/staged|managed|staged) tc="$root/$layout/$JR_TC";;
    legacy) tc="$root/$JR_TC";;
    public) tc="/opt/justrust-public-toolchains/$JR_TC";;
    absent) v toolchain "$JR_TC (not installed)";;
    *) # Older or non-hosted agents cannot resolve managed state. Preserve
       # useful legacy version information without claiming it was selected.
       if [ -x "$root/$JR_TC/bin/rustc" ]; then
         layout='legacy installed, selection unverified'; tc="$root/$JR_TC"
       else v toolchain "$JR_TC (selection unverified: no resolver on agent)"; fi;;
  esac
  if [ -n "$tc" ]; then
    v toolchain "$JR_TC ($layout)"
    v rustc "$("$tc/bin/rustc" -V 2>/dev/null)"
    v llvm "$("$tc/bin/rustc" -vV 2>/dev/null | sed -n 's/^LLVM version: //p')"
    v cargo "$("$tc/bin/cargo" -V 2>/dev/null)"
    [ -x "$tc/bin/jr-cargo" ] && v jr-cargo "$("$tc/bin/jr-cargo" -V 2>/dev/null | sed -n 's/.*(jr-cargo \([0-9a-f]*\)).*/\1/p')"
  fi
fi
w=$(ls -d "$HOME"/.justrust/toolchains/linkers/wild-*/wild 2>/dev/null | tail -1)
[ -n "$w" ] && v wild "$("$w" --version 2>/dev/null | head -1)"
if [ -n "$a" ]; then
  v agent "$("$a" --version 2>/dev/null | head -1)"
  case $(uname -s) in Darwin) mt=$(stat -f %m "$a");; *) mt=$(stat -Lc %Y "$a");; esac
  printf 'agent-mtime\t%s\n' "$mt"
fi
for t in cc clang mold ld.lld ld; do
  command -v $t >/dev/null 2>&1 && v $t "$($t --version 2>/dev/null | head -1)"
done
df -Pk "$HOME" 2>/dev/null | awk 'NR==2{printf "build-disk\t%s\t%s\t%s\n",$6,$2,$4}'
if [ "$(uname -s)" = Linux ]; then
  grep -qw pool-slot /proc/cmdline 2>/dev/null && printf 'pool-slot\t1\n'
  vt=$(cat /sys/class/dmi/id/product_name 2>/dev/null); [ -n "$vt" ] && printf 'virt\t%s\n' "$vt"
  cg=$(sed -n 's/^0:://p' /proc/self/cgroup 2>/dev/null); d="/sys/fs/cgroup$cg"; lim=
  while [ -n "$cg" ] && [ "${#d}" -ge 14 ]; do
    if [ -r "$d/memory.max" ]; then x=$(cat "$d/memory.max"); case "$x" in ''|max) ;; *) if [ -z "$lim" ] || [ "$x" -lt "$lim" ]; then lim=$x; fi;; esac; fi
    [ "$d" = /sys/fs/cgroup ] && break; d=${d%/*}
  done
  [ -n "$lim" ] && printf 'mem-limit\t%s\n' "$lim"
  bp=$(sed -n 's/^nr_balloon_pages //p' /proc/vmstat 2>/dev/null); [ -n "$bp" ] && printf 'balloon\t%s\n' "$((bp * 4096))"
fi
if [ -r /etc/os-release ]; then v os "$(. /etc/os-release; echo "$PRETTY_NAME")"
else v os "$(sw_vers -productName 2>/dev/null) $(sw_vers -productVersion 2>/dev/null)"; fi
v kernel "$(uname -r)"
true
"#;

/// The probe, told which toolchain builds default to on a remote machine
/// (`store_toolchain` in the agent) so it reports that one, not `rustc` on PATH.
/// That is the control plane's choice once known, as on the machine.
fn probe_script() -> String {
    let active = crate::toolchain_policy::known()
        .map(|p| p.toolchain)
        .unwrap_or_else(|| crate::depcache_prebuilt::HOSTED_TOOLCHAIN.into());
    format!("JR_TC='{active}'{PROBE_SCRIPT}")
}

fn run_probe(ip: &str) -> Probe {
    let mut p = Probe {
        at: now(),
        rtt_ms: tcp_rtt(ip),
        ..Default::default()
    };
    let res = ssh_base(ip).and_then(|mut c| {
        Ok(c.arg(probe_script())
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()?)
    });
    fill_probe(&mut p, res);
    save_probe(AWS_PROBE, &p);
    p
}

/// Probe the hosted machine. The round trip is one `ssh true` over the
/// shared connection the probe just opened (one network round trip plus ssh
/// process startup).
fn run_probe_ssh(t: &crate::remote_backend::Target) -> Probe {
    let mut p = Probe {
        at: now(),
        dest: Some(t.dest.clone()),
        ..Default::default()
    };
    let res = t
        .command()
        .arg(probe_script())
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(anyhow::Error::from);
    fill_probe(&mut p, res);
    // The fleet hands out a session only once the host is ready.
    p.ready = p.ok;
    if p.ok {
        let t0 = Instant::now();
        let ok = t
            .command()
            .arg("true")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            p.rtt_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    p
}

fn save_probe(name: &str, p: &Probe) {
    if let Ok(d) = dir() {
        let _ = std::fs::write(d.join(name), serde_json::to_vec(p).unwrap_or_default());
    }
}

fn fill_probe(p: &mut Probe, res: Result<std::process::Output>) {
    match res {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            let l: Vec<&str> = text.lines().map(str::trim).collect();
            let get = |i: usize| l.get(i).copied().unwrap_or("");
            p.ok = true;
            p.cores = get(0).parse().ok();
            p.load1 = get(1).parse().ok();
            let mut m = get(2).split_whitespace();
            p.mem_total_gb = m.next().and_then(|x| x.parse().ok());
            p.mem_used_gb = m.next().and_then(|x| x.parse().ok());
            p.disk_used_pct = get(3).parse().ok();
            p.rustc = Some(get(4).to_string()).filter(|r| r != "none" && !r.is_empty());
            p.ready = get(5) == "ready";
            p.idle_left_min = get(6).parse().ok();
            p.uptime_s = get(7).parse().ok();
            p.temp_c = get(8).parse().ok();
            let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
            p.instance_type = some(get(9));
            p.region = some(get(10));
            p.spot = get(11) == "spot";
            p.platform = some(get(12));
            p.agent_binary_changed_at = l
                .iter()
                .skip(13)
                .find_map(|line| line.strip_prefix("agent-mtime\t")?.parse().ok());
            p.versions = l.iter().skip(13).filter_map(|l| version_line(l)).collect();
            parse_tagged(p, &l);
        }
        Ok(o) => p.error = Some(first_line(&String::from_utf8_lossy(&o.stderr))),
        Err(e) => p.error = Some(first_line(&e.to_string())),
    }
}

/// Tagged probe lines after the fixed ones: build disk, VM kind, limits.
fn parse_tagged(p: &mut Probe, lines: &[&str]) {
    const KIB_PER_GIB: f64 = 1024.0 * 1024.0;
    for line in lines.iter().skip(13) {
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["build-disk", mount, total, free] => {
                if let (Ok(t), Ok(fr)) = (total.parse::<f64>(), free.parse::<f64>()) {
                    p.build_disk = Some(BuildDisk {
                        mount: mount
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(256)
                            .collect(),
                        total_gb: t / KIB_PER_GIB,
                        free_gb: fr / KIB_PER_GIB,
                    });
                }
            }
            ["pool-slot", "1"] => p.pool_slot = true,
            ["virt", v] => {
                p.virt = Some(v.chars().filter(|c| !c.is_control()).take(64).collect())
                    .filter(|v: &String| !v.trim().is_empty());
            }
            ["balloon", b] => {
                p.balloon_gb = b.parse::<f64>().ok().map(|b| b / (1u64 << 30) as f64);
            }
            ["mem-limit", b] => {
                p.mem_limit_gb = b.parse::<f64>().ok().map(|b| b / (1u64 << 30) as f64);
            }
            _ => {}
        }
    }
}

/// `v<TAB>name<TAB>value` from the probe. Linkers add a compatibility note
/// (`Wild 0.10.0 (compatible with GNU linkers)`) that says nothing here.
fn version_line(line: &str) -> Option<Version> {
    let mut parts = line.splitn(3, '\t');
    if parts.next() != Some("v") {
        return None;
    }
    let name = parts.next()?.trim();
    let value = parts.next()?.trim();
    let value = value.split(" (compatible with").next().unwrap_or(value);
    (!name.is_empty() && !value.is_empty()).then(|| Version {
        name: name.into(),
        value: value.into(),
    })
}

// ---------------------------------------------------------------- rendering

fn dur(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

pub fn render_text(s: &Status) -> String {
    let mut o = String::new();
    if let Some(u) = &s.pending_login_url {
        let _ = writeln!(
            o,
            "sign-in pending: ask your user to open this link, builds go remote once approved:\n  {u}"
        );
    }
    match s.backend.as_str() {
        "hosted" => render_hosted(&mut o, s),
        "ssh" => render_ssh_header(&mut o, s),
        _ if !s.configured => {
            let _ = writeln!(o, "remote builds: not set up (every build runs locally)");
            let _ = writeln!(
                o,
                "  justrust login                      a Jcode subscription build machine"
            );
        }
        _ => render_aws_header(&mut o, s),
    }
    if let Some(p) = &s.probe
        && (s.state == "running" || s.backend == "hosted")
    {
        render_probe(&mut o, s, p);
    }
    if let Some(e) = &s.error {
        let _ = writeln!(o, "  error: {e}");
    }
    if !s.client.is_empty() {
        let _ = writeln!(o, "client: {}", s.client);
    }
    render_daemon(&mut o, s);
    o
}

fn render_hosted(o: &mut String, s: &Status) {
    let h = s.hosted.clone().unwrap_or_default();
    let _ = writeln!(
        o,
        "remote builds: hosted (Jcode subscription), machine {}{}",
        s.state,
        if h.connected { ", session open" } else { "" }
    );
    if let Some(m) = &h.me {
        let _ = writeln!(
            o,
            "  account: {} ({}{})",
            m.email.as_deref().unwrap_or("?"),
            m.tier.as_deref().unwrap_or("?"),
            m.status
                .as_deref()
                .map(|st| format!(", {st}"))
                .unwrap_or_default()
        );
    }
    if let Some(b) = &h.builds {
        let _ = writeln!(o, "  builds: {}", b.describe());
    } else if let Some(hrs) = h.hours_left {
        let _ = writeln!(o, "  credits: {hrs:.1} h of build-machine runtime left");
    }
    if let Some(a) = &s.host {
        let _ = writeln!(o, "  address: {a}");
    }
    let pool_vm = s.probe.as_ref().is_some_and(|p| p.pool_slot);
    if h.pool.is_some() || pool_vm {
        let vm = s
            .probe
            .as_ref()
            .and_then(|p| p.virt.as_deref())
            .map(|v| format!(", {v} microVM"))
            .unwrap_or_else(|| ", microVM".into());
        match &h.pool {
            Some(p) => {
                let _ = writeln!(
                    o,
                    "  machine: shared pool slot {} on host {} ({} vCPU billed share{vm})",
                    p.slot, p.host_id, p.vcpus
                );
            }
            None => {
                let _ = writeln!(o, "  machine: shared pool slot{vm}");
            }
        }
    }
    if let Some(t) = &s.instance_type {
        let _ = writeln!(
            o,
            "  machine: {t} in {}{}",
            s.region.as_deref().unwrap_or("?"),
            if s.spot { " (spot)" } else { "" }
        );
    }
}

fn render_daemon(o: &mut String, s: &Status) {
    match &s.daemon {
        Some(d) => {
            let _ = writeln!(
                o,
                "sync daemon: {} to {}, {} root{} mirrored, {} file{} pushed",
                if d.connected { "connected" } else { "idle" },
                d.machine,
                d.roots.len(),
                if d.roots.len() == 1 { "" } else { "s" },
                d.files_pushed,
                if d.files_pushed == 1 { "" } else { "s" },
            );
            for r in &d.roots {
                let _ = writeln!(o, "  {r}");
            }
        }
        None if s.configured => {
            let _ = writeln!(
                o,
                "sync daemon: not running (starts with the next remote build)"
            );
        }
        None => {}
    }
    if let Some(r) = &s.routing {
        let _ = writeln!(o, "routing: JUSTRUST_REMOTE={r}");
    }
    if s.configured {
        let _ = writeln!(
            o,
            "local builds require a reason: {}",
            s.local_reason_required
        );
    }
}

fn render_ssh_header(o: &mut String, s: &Status) {
    let _ = writeln!(
        o,
        "remote compile machine: ssh ({}), {}",
        s.host.as_deref().unwrap_or("?"),
        s.state
    );
    let platform = s.probe.as_ref().and_then(|p| p.platform.as_ref());
    if let Some(t) = s.instance_type.as_ref().or(platform) {
        let _ = writeln!(
            o,
            "  {t}{}",
            s.region
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        );
    }
}

fn render_aws_header(o: &mut String, s: &Status) {
    let _ = writeln!(
        o,
        "remote compile machine: {}",
        match s.state.as_str() {
            "running" if s.probe.as_ref().is_some_and(|p| p.ok && !p.ready) =>
                "running (setting up)",
            other => other,
        }
    );
    if s.signed_in {
        let _ = writeln!(
            o,
            "  (legacy own-AWS backend. Signed in to Jcode: `justrust remote use hosted` for hosted builds)"
        );
    }
    if !s.configured {
        return;
    }
    let _ = writeln!(
        o,
        "  {} {} in {}{}",
        s.instance_id.as_deref().unwrap_or("?"),
        s.instance_type.as_deref().unwrap_or("?"),
        s.region.as_deref().unwrap_or("?"),
        if s.spot { " (spot)" } else { "" }
    );
    if let Some(ip) = &s.public_ip {
        let _ = writeln!(o, "  ip {ip}");
    }
    if let Some(p) = s.hourly_usd {
        let _ = write!(o, "  ${p:.3}/h");
        if let (Some(r), Some(c)) = (s.running_s, s.session_usd) {
            let _ = write!(o, ", up {} (${c:.2} this session)", dur(r));
        }
        let _ = writeln!(o);
    }
}

/// Used and usable memory. On a pool slot the VM size is the tenant limit
/// (fixed by the hypervisor); a cgroup cap below it is shown too.
fn memory_line(p: &Probe, used: f64, total: f64) -> String {
    let mut line = format!("memory {used:.1} / {total:.1} GiB");
    if p.pool_slot {
        line.push_str(" (this slot's VM limit, not the pool host's RAM)");
    }
    if let Some(b) = p.balloon_gb.filter(|b| *b >= 0.05) {
        let _ = write!(
            line,
            ", {b:.1} GiB more held by the host balloon while idle, returned when a build starts"
        );
    }
    if let Some(l) = p.mem_limit_gb.filter(|l| *l < total) {
        let _ = write!(line, ", cgroup limit {l:.1} GiB");
    }
    line
}

fn render_probe(o: &mut String, s: &Status, p: &Probe) {
    {
        if p.ok {
            if let Some(r) = p.rtt_ms {
                let _ = writeln!(o, "  round trip {r:.0} ms");
            }
            if let (Some(c), Some(l)) = (p.cores, p.load1) {
                let _ = writeln!(o, "  {c} cores, load {l:.2}");
            }
            if let (Some(u), Some(t)) = (p.mem_used_gb, p.mem_total_gb) {
                let _ = writeln!(o, "  {}", memory_line(p, u, t));
            }
            if let Some(b) = &p.build_disk {
                let _ = writeln!(
                    o,
                    "  disk {:.0}% used, {:.0} of {:.0} GiB free on {} (build roots)",
                    b.used_pct(),
                    b.free_gb,
                    b.total_gb,
                    b.mount
                );
            } else if let Some(d) = p.disk_used_pct {
                let _ = writeln!(o, "  disk {d:.0}% used");
            }
            match p.temp_c {
                Some(t) => {
                    let _ = writeln!(o, "  temperature {t:.0}°C");
                }
                None => {
                    let _ = writeln!(o, "  temperature not exposed by the VM");
                }
            }
            // The AWS header already shows uptime from the launch time.
            if s.running_s.is_none()
                && let Some(u) = p.uptime_s
            {
                let _ = writeln!(o, "  up {}", dur(u));
            }
            if p.versions.is_empty() {
                let _ = writeln!(
                    o,
                    "  toolchain {}",
                    p.rustc.as_deref().unwrap_or("not installed yet")
                );
            } else {
                // `rustc` on PATH is only the fallback: builds use the
                // toolchain listed first below.
                let _ = writeln!(o, "  versions on the machine");
                for v in &p.versions {
                    let _ = writeln!(o, "    {:<10} {}", v.name, v.value);
                }
                if let Some(r) = &p.rustc {
                    let _ = writeln!(o, "    {:<10} {r}", "system");
                }
            }
            // idle-left can be stale right after a wake (written before the
            // last shutdown, before the first timer tick of this boot).
            if let Some(m) = p.idle_left_min.filter(|m| *m >= 0.0) {
                let _ = writeln!(o, "  stops itself in {m:.0} min if idle");
            }
            let _ = writeln!(o, "  probed {} ago", dur(now() - p.at));
        } else {
            let _ = writeln!(
                o,
                "  ssh not reachable yet: {}",
                p.error.as_deref().unwrap_or("?")
            );
        }
    }
}

/// Compact bar text: latency, temperature, cpu, ram, disk, uptime, probe age.
/// Temperature is left out when the machine exposes no sensor (EC2 VMs).
fn metrics_line(p: &Probe, running_s: Option<f64>, at: f64) -> String {
    let mut parts = Vec::new();
    if let Some(r) = p.rtt_ms {
        parts.push(format!("{r:.0}ms"));
    }
    if let Some(t) = p.temp_c {
        parts.push(format!("{t:.0}°C"));
    }
    if let (Some(l), Some(c)) = (p.load1, p.cores)
        && c > 0
    {
        parts.push(format!("cpu {:.0}%", l / c as f64 * 100.0));
    }
    if let (Some(u), Some(t)) = (p.mem_used_gb, p.mem_total_gb)
        && t > 0.0
    {
        parts.push(format!("ram {:.0}%", u / t * 100.0));
    }
    if let Some(d) = p.disk_used_pct {
        parts.push(format!("disk {d:.0}%"));
    }
    if let Some(r) = running_s.or(p.uptime_s) {
        parts.push(format!("up {}", dur(r)));
    }
    parts.push(format!("{} ago", dur(at - p.at)));
    parts.join(" · ")
}

pub fn render_waybar(s: &Status) -> String {
    let icon = "\u{f233}"; // server
    let (mut text, class) = if !s.configured {
        (String::new(), "unconfigured")
    } else if s.backend == "hosted" {
        let left = s
            .hosted
            .as_ref()
            .and_then(|h| match (&h.builds, h.hours_left) {
                (Some(b), _) => Some(format!(" {}b", b.left())),
                (None, Some(h)) => Some(format!(" {h:.0}h")),
                _ => None,
            })
            .unwrap_or_default();
        match (&s.probe, s.state.as_str()) {
            _ if s.error.is_some() => (format!("{icon} hosted ?"), "error"),
            (Some(p), _) if p.ok => (
                format!("{icon} hosted {}{left}", metrics_line(p, None, now())),
                busy_class(p),
            ),
            (_, "running") => (format!("{icon} hosted on{left}"), "running"),
            (_, "provisioning" | "starting" | "booting") => {
                (format!("{icon} hosted starting"), "pending")
            }
            _ => (format!("{icon} hosted off{left}"), "stopped"),
        }
    } else {
        match s.state.as_str() {
            "running" => match &s.probe {
                Some(p) if p.ok && !p.ready => (format!("{icon} setup"), "setup"),
                Some(p) if p.ok => {
                    let text = format!("{icon} {}", metrics_line(p, s.running_s, now()));
                    (text, busy_class(p))
                }
                _ => (format!("{icon} booting"), "pending"),
            },
            "pending" => (format!("{icon} starting"), "pending"),
            "stopping" => (format!("{icon} stopping"), "pending"),
            "stopped" => (format!("{icon} off"), "stopped"),
            "error" => (format!("{icon} ?"), "error"),
            other => (format!("{icon} {other}"), "error"),
        }
    };
    if !text.is_empty()
        && let Some(d) = &s.daemon
    {
        text.push_str(" · ");
        text.push_str(&sync_badge(d));
    }
    let tip = render_text(s);
    format!(
        "{{\"text\": {}, \"tooltip\": {}, \"class\": \"{class}\"}}",
        serde_json::to_string(&text).unwrap_or_default(),
        serde_json::to_string(tip.trim_end()).unwrap_or_default()
    )
}

fn busy_class(p: &Probe) -> &'static str {
    let busy = match (p.load1, p.cores) {
        (Some(l), Some(c)) if c > 0 => (l / c as f64 * 100.0).round(),
        _ => 0.0,
    };
    if busy >= 10.0 { "busy" } else { "running" }
}

/// Bar badge for the sync daemon: `sync 2r 14↑` while it holds a session
/// (roots mirrored, files pushed), `sync idle` when it has none.
fn sync_badge(d: &DaemonState) -> String {
    if d.connected {
        format!("sync {}r {}↑", d.roots.len(), d.files_pushed)
    } else {
        "sync idle".into()
    }
}

pub fn status(json: bool, waybar: bool, watch: Option<f64>) -> Result<()> {
    let Some(secs) = watch else {
        println!(
            "{}",
            status_output(&collect(true), json, waybar)?.trim_end()
        );
        return Ok(());
    };
    use crate::remote_status_watch::{AUTH, CLOSED, HOSTED, LOCAL, ONLINE, RemoteStatusWatch};
    let mut events = RemoteStatusWatch::new();
    let tick = Duration::from_secs_f64(secs.max(1.0));
    let fallback = tick.max(Duration::from_secs(60));
    let mut api_error = false;
    let mut api_due: Option<Instant> = None;
    let mut fallback_due = Instant::now() + fallback;
    let mut metrics_due = Instant::now() + tick;
    let mut st = collect(true);
    let mut last = String::new();
    loop {
        let out = status_output(&st, json, waybar)?;
        if out != last {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            let clear = if !waybar && !json {
                "\x1b[H\x1b[2J"
            } else {
                ""
            };
            if writeln!(stdout, "{clear}{}", out.trim_end())
                .and_then(|_| stdout.flush())
                .is_err()
            {
                return Ok(());
            }
            last = out;
        }

        // Quantities (CPU/RAM/latency) still need sampling over SSH. They do
        // not cause hosted account/credit/host-status requests. A disconnected
        // hosted watcher with working push has no periodic status tick.
        let hosted = st.backend == "hosted";
        let measure = !hosted || st.hosted.as_ref().is_some_and(|h| h.connected);
        let needs_fallback = !events.has_files() || (hosted && (!events.online() || api_error));
        let mut deadline = api_due;
        if measure {
            deadline = Some(deadline.map_or(metrics_due, |d| d.min(metrics_due)));
        }
        if needs_fallback {
            deadline = Some(deadline.map_or(fallback_due, |d| d.min(fallback_due)));
        }
        let bits = events.wait(deadline.map(|d| d.saturating_duration_since(Instant::now())));
        if bits & CLOSED != 0 {
            return Ok(());
        }
        let now = Instant::now();
        if bits & AUTH != 0 {
            events.restart_hosted();
        }
        if bits & (HOSTED | ONLINE | AUTH) != 0 && api_due.is_none() {
            // Bound burst debounce, never postpone a queued refresh forever.
            api_due = Some(now + Duration::from_millis(150));
        }
        let refresh_api =
            api_due.is_some_and(|d| now >= d) || (needs_fallback && now >= fallback_due);
        let measure_now = measure && now >= metrics_due;
        if refresh_api {
            if matches!(crate::remote_backend::load(), Some(Backend::Hosted)) {
                api_error = crate::remote_hosted::refresh_status_cache()
                    .map_or(true, |s| s.error.is_some());
            }
            api_due = None;
            fallback_due = Instant::now() + fallback;
        }
        if measure_now {
            metrics_due = Instant::now() + tick;
        }
        if bits & LOCAL != 0 || refresh_api || measure_now {
            // Cached host state plus live local daemon/session state. Never
            // let a local file event trigger an account API request.
            st = collect(measure_now && !hosted);
            if measure_now
                && hosted
                && let Some(h) = &st.hosted
            {
                // Only refresh the SSH metrics, not the hosted API cache.
                if h.connected {
                    update_hosted_metrics(&mut st);
                }
            }
        }
    }
}

fn update_hosted_metrics(st: &mut Status) {
    if !hosted_unix_metrics() {
        st.probe = None;
        return;
    }
    if let Some(t) = crate::remote_hosted::cached_target() {
        let cached = cached_probe_file(HOSTED_PROBE)
            .filter(|p| p.dest.as_deref() == Some(&t.dest) && now() - p.at < PROBE_TTL);
        st.probe = Some(cached.unwrap_or_else(|| {
            let p = run_probe_ssh(&t);
            save_probe(HOSTED_PROBE, &p);
            p
        }));
    }
}

fn status_output(st: &Status, json: bool, waybar: bool) -> Result<String> {
    Ok(if waybar {
        render_waybar(st)
    } else if json {
        serde_json::to_string(st)?
    } else {
        render_text(st)
    })
}

// ---------------------------------------------------------------- lifecycle

pub struct UpOptions {
    pub region: Option<String>,
    pub instance_type: Option<String>,
    pub on_demand: bool,
    pub idle_minutes: Option<u32>,
}

fn ensure_key() -> Result<String> {
    let key = key_path()?;
    if !key.exists() {
        let ok = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", NAME, "-f"])
            .arg(&key)
            .status()?
            .success();
        if !ok {
            bail!("ssh-keygen failed");
        }
    }
    Ok(std::fs::read_to_string(key.with_extension("pub"))?
        .trim()
        .to_string())
}

fn my_ip() -> Result<String> {
    let out = Command::new("curl")
        .args(["-fsS", "--max-time", "5", "https://checkip.amazonaws.com"])
        .output()
        .context("curl")?;
    let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if ip.parse::<std::net::Ipv4Addr>().is_err() {
        bail!("could not determine this machine's public IP");
    }
    Ok(ip)
}

fn ensure_key_pair(region: &str, pubkey: &str) -> Result<()> {
    if aws(region, &["ec2", "describe-key-pairs", "--key-names", NAME]).is_ok() {
        return Ok(());
    }
    let file = dir()?.join("id_ed25519.pub");
    std::fs::write(&file, pubkey)?;
    aws(
        region,
        &[
            "ec2",
            "import-key-pair",
            "--key-name",
            NAME,
            "--public-key-material",
            &format!("fileb://{}", file.display()),
        ],
    )?;
    Ok(())
}

/// Security group allowing ssh only from this machine's current IP.
fn ensure_security_group(region: &str) -> Result<String> {
    let v = aws(
        region,
        &[
            "ec2",
            "describe-security-groups",
            "--filters",
            &format!("Name=group-name,Values={NAME}"),
        ],
    )?;
    let id = match s(&v["SecurityGroups"][0]["GroupId"]) {
        Some(id) => id,
        None => {
            let v = aws(
                region,
                &[
                    "ec2",
                    "create-security-group",
                    "--group-name",
                    NAME,
                    "--description",
                    "justrust remote compile machine, ssh from the owner IP only",
                ],
            )?;
            s(&v["GroupId"]).context("create-security-group returned no id")?
        }
    };
    allow_my_ip(region, &id)?;
    Ok(id)
}

fn allow_my_ip(region: &str, sg: &str) -> Result<()> {
    let ip = my_ip()?;
    let r = aws(
        region,
        &[
            "ec2",
            "authorize-security-group-ingress",
            "--group-id",
            sg,
            "--protocol",
            "tcp",
            "--port",
            "22",
            "--cidr",
            &format!("{ip}/32"),
        ],
    );
    match r {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("Duplicate") => Ok(()),
        Err(e) => Err(e),
    }
}

/// Make `/bin/sh` bash on the build machine. Ubuntu's dash drops environment
/// variables whose names are not shell identifiers, such as cargo's
/// `CARGO_BIN_EXE_<bin-name>` for a bin with a `-`. A `#!/bin/sh` rustc
/// wrapper (Jcode Desktop's `scripts/rustc-parallel-frontend`) then hides it
/// from rustc and `env!("CARGO_BIN_EXE_jcode-desktop")` fails to compile on
/// the machine while it builds on the laptop, where /bin/sh is bash
/// (FINDINGS 41). Idempotent; run at provisioning and on every justrust
/// install, so existing machines get it too.
pub(crate) const SH_IS_BASH: &str = "if [ \"$(readlink -f /bin/sh)\" != /usr/bin/bash ] && [ -x /usr/bin/bash ]; then ln -sfn bash /bin/sh.justrust && mv -f /bin/sh.justrust /bin/sh; fi";

/// Cloud-init: build tools, rustup with the stable toolchain, mold, and an
/// idle watchdog that powers the machine off (stop, not terminate) after
/// `idle` minutes with no ssh session and low load.
fn user_data(idle: u32) -> String {
    format!(
        r#"#!/bin/bash
set -eux
if ! command -v nft >/dev/null; then
  DEBIAN_FRONTEND=noninteractive apt-get update
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends nftables
fi
{ipv4_tcp_mitigation}
mkdir -p /var/lib/justrust
cat >/usr/local/bin/justrust-idle-check <<'EOF'
#!/bin/bash
# Stops the machine after IDLE minutes without an interactive login or CPU
# load. Status probes are short non-tty ssh commands, so they do not count.
IDLE={idle}
f=/var/lib/justrust/last-active
[[ "$(cat $f 2>/dev/null)" =~ ^[0-9]+$ ]] || date +%s >$f
load=$(cut -d' ' -f1 /proc/loadavg)
if who | grep -q . || awk "BEGIN{{exit !($load > 1.0)}}"; then
  date +%s >$f
fi
left=$(( IDLE*60 - ($(date +%s) - $(cat $f)) ))
echo $(( left / 60 )) >/var/lib/justrust/idle-left
[ $left -le 0 ] && /sbin/shutdown -h now "justrust: idle"
exit 0
EOF
chmod +x /usr/local/bin/justrust-idle-check
cat >/etc/systemd/system/justrust-idle.service <<'EOF'
[Service]
Type=oneshot
ExecStart=/usr/local/bin/justrust-idle-check
EOF
cat >/etc/systemd/system/justrust-idle.timer <<'EOF'
[Timer]
OnBootSec=1min
OnUnitActiveSec=1min
[Install]
WantedBy=timers.target
EOF
cat >/etc/systemd/system/justrust-boot.service <<'EOF'
[Unit]
Before=justrust-idle.timer
[Service]
Type=oneshot
ExecStart=/bin/sh -c 'date +%%s >/var/lib/justrust/last-active; rm -f /var/lib/justrust/idle-left'
[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable --now justrust-boot.service justrust-idle.timer
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y nftables build-essential clang lld mold pkg-config libssl-dev cmake git rsync \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libasound2-dev libfontconfig1-dev libfreetype-dev \
  libxcb1-dev libx11-dev libx11-xcb-dev libdbus-1-dev libegl-dev libgl-dev libvulkan-dev protobuf-compiler \
  poppler-utils xvfb
{SH_IS_BASH}
sudo -u {SSH_USER} -H bash -c 'curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable -c clippy,rustfmt'
touch /var/lib/justrust/ready
"#,
        ipv4_tcp_mitigation = include_str!("linux_security.sh"),
    )
}

pub fn up(opts: UpOptions) -> Result<()> {
    match crate::remote_backend::load() {
        Some(Backend::Hosted) => return crate::remote_hosted::up(),
        Some(Backend::Ssh { host, opts }) => return up_ssh(&host, &opts),
        _ => {}
    }
    if let Some(st) = load_state()? {
        let d = describe(&st)?;
        match d.state.as_str() {
            "running" | "pending" => {
                println!("{} is already {}", st.instance_id, d.state);
                return Ok(());
            }
            "stopped" | "stopping" => {
                // Our public IP may have changed since the last start.
                ensure_security_group(&st.region)?;
                if d.state == "stopping" {
                    println!("waiting for {} to finish stopping...", st.instance_id);
                    aws(
                        &st.region,
                        &[
                            "ec2",
                            "wait",
                            "instance-stopped",
                            "--instance-ids",
                            &st.instance_id,
                        ],
                    )?;
                }
                aws(
                    &st.region,
                    &["ec2", "start-instances", "--instance-ids", &st.instance_id],
                )?;
                println!("starting {}", st.instance_id);
                return wait_running(&st);
            }
            _ => {
                println!("{} is {}, creating a new machine", st.instance_id, d.state);
            }
        }
    }
    let region = opts.region.unwrap_or_else(|| DEFAULT_REGION.into());
    let itype = opts.instance_type.unwrap_or_else(|| DEFAULT_TYPE.into());
    let idle = opts.idle_minutes.unwrap_or(DEFAULT_IDLE_MINUTES);
    let pubkey = ensure_key()?;
    ensure_key_pair(&region, &pubkey)?;
    let sg = ensure_security_group(&region)?;
    let ami = aws(
        &region,
        &[
            "ssm",
            "get-parameter",
            "--name",
            "/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id",
        ],
    )?;
    let ami = s(&ami["Parameter"]["Value"]).context("no Ubuntu AMI id")?;
    let ud_file = dir()?.join("user-data.sh");
    std::fs::write(&ud_file, user_data(idle))?;
    let bdm = format!(
        "DeviceName=/dev/sda1,Ebs={{VolumeSize={DISK_GB},VolumeType=gp3,Iops=6000,Throughput=500,DeleteOnTermination=true}}"
    );
    let tags = format!(
        "ResourceType=instance,Tags=[{{Key=Name,Value={NAME}}},{{Key=justrust,Value=remote}}]"
    );
    let ud_arg = format!("file://{}", ud_file.display());
    let mut args = vec![
        "ec2",
        "run-instances",
        "--image-id",
        &ami,
        "--instance-type",
        &itype,
        "--key-name",
        NAME,
        "--security-group-ids",
        &sg,
        "--block-device-mappings",
        &bdm,
        "--tag-specifications",
        &tags,
        "--user-data",
        &ud_arg,
        "--instance-initiated-shutdown-behavior",
        "stop",
        "--metadata-options",
        "HttpTokens=required",
    ];
    let spot = !opts.on_demand;
    let market = "MarketType=spot,SpotOptions={SpotInstanceType=persistent,InstanceInterruptionBehavior=stop}";
    if spot {
        args.extend(["--instance-market-options", market]);
    }
    println!(
        "creating {itype}{} in {region}...",
        if spot { " (spot)" } else { "" }
    );
    let v = aws(&region, &args)?;
    let id = s(&v["Instances"][0]["InstanceId"]).context("run-instances returned no id")?;
    let st = State {
        instance_id: id.clone(),
        region,
        instance_type: itype,
        spot,
        idle_minutes: idle,
        created: chrono::Utc::now().to_rfc3339(),
    };
    save_state(&st)?;
    let _ = std::fs::remove_file(dir()?.join(AWS_PROBE));
    let _ = std::fs::remove_file(dir()?.join("known_hosts"));
    println!("created {id}");
    wait_running(&st)
}

fn wait_running(st: &State) -> Result<()> {
    aws(
        &st.region,
        &[
            "ec2",
            "wait",
            "instance-running",
            "--instance-ids",
            &st.instance_id,
        ],
    )?;
    let d = describe(st)?;
    println!(
        "{} running at {}",
        st.instance_id,
        d.ip.as_deref().unwrap_or("?")
    );
    println!(
        "first boot installs the toolchain (a few minutes). Watch: justrust remote status --watch 5"
    );
    Ok(())
}

fn up_ssh(host: &str, opts: &[String]) -> Result<()> {
    let t = crate::remote_backend::ssh_target(host, opts)?;
    let setup = r#"
set -e
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$HOME/.homebrew/bin:/usr/local/bin:$PATH"
if ! command -v rustc >/dev/null 2>&1; then
  curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable -c clippy,rustfmt
  export PATH="$HOME/.cargo/bin:$PATH"
fi
if ! command -v zstd >/dev/null 2>&1; then
  if [ "$(uname -s)" = "Darwin" ] && command -v brew >/dev/null 2>&1; then
    brew install zstd
  fi
fi
# Checks, lints and tests work without zstd. Only returning executables
# from `build` and `test --no-run` needs it.
if ! command -v zstd >/dev/null 2>&1; then
  echo "justrust remote: zstd is not installed on this machine: check, clippy and test work, but remote build cannot return executables. Install it (macOS: brew install zstd, Debian/Ubuntu: sudo apt-get install zstd)" >&2
fi
"#;
    let status = t.command().arg(setup).status()?;
    if !status.success() {
        bail!("failed to verify or set up remote SSH host {host}");
    }
    let p = run_probe_ssh(&t);
    save_probe(SSH_PROBE, &p);
    println!(
        "ssh:{host} ready ({}, {})",
        p.instance_type.as_deref().unwrap_or("remote"),
        p.rustc.as_deref().unwrap_or("rustc")
    );
    Ok(())
}

/// Explains why an aws-only command has nothing to do for this backend.
fn not_aws_note(cmd: &str) -> Option<String> {
    match crate::remote_backend::load()? {
        Backend::Aws => None,
        Backend::Hosted => Some(format!(
            "`remote {cmd}` applies to the AWS machine (`justrust remote up`). Remote builds use the hosted machine: `justrust remote down` stops it, and it is never destroyed from here"
        )),
        Backend::Ssh { host, .. } => Some(format!(
            "`remote {cmd}` applies to the AWS machine (`justrust remote up`). Remote builds use ssh:{host} (`justrust remote use off` to disable)"
        )),
    }
}

pub fn down() -> Result<()> {
    match crate::remote_backend::load() {
        Some(Backend::Hosted) => {
            crate::remote_daemon::stop();
            return crate::remote_hosted::down();
        }
        Some(Backend::Ssh { host, .. }) => {
            crate::remote_daemon::stop();
            println!("stopped sync daemon for ssh:{host}");
            return Ok(());
        }
        _ => {}
    }
    let note = not_aws_note("down");
    let Some(st) = load_state()? else {
        match note {
            Some(n) => {
                println!("{n}");
                return Ok(());
            }
            None => bail!("no remote machine (justrust remote up)"),
        }
    };
    if let Some(n) = &note {
        println!("{n}");
    }
    aws(
        &st.region,
        &["ec2", "stop-instances", "--instance-ids", &st.instance_id],
    )?;
    println!("stopping {}", st.instance_id);
    // Routing must not think a stopped machine is up.
    let _ = std::fs::remove_file(dir()?.join("ip"));
    if note.is_none() {
        crate::remote_daemon::stop();
    }
    Ok(())
}

pub fn destroy() -> Result<()> {
    let note = not_aws_note("destroy");
    let Some(st) = load_state()? else {
        match note {
            Some(n) => {
                println!("{n}");
                return Ok(());
            }
            None => bail!("no remote machine"),
        }
    };
    if let Some(n) = &note {
        println!("{n}");
    }
    if st.spot {
        // A persistent spot request would relaunch the instance.
        let v = aws(
            &st.region,
            &[
                "ec2",
                "describe-instances",
                "--instance-ids",
                &st.instance_id,
            ],
        )?;
        if let Some(req) = s(&v["Reservations"][0]["Instances"][0]["SpotInstanceRequestId"]) {
            aws(
                &st.region,
                &[
                    "ec2",
                    "cancel-spot-instance-requests",
                    "--spot-instance-request-ids",
                    &req,
                ],
            )?;
        }
    }
    aws(
        &st.region,
        &[
            "ec2",
            "terminate-instances",
            "--instance-ids",
            &st.instance_id,
        ],
    )?;
    std::fs::remove_file(dir()?.join("state.json"))?;
    let _ = std::fs::remove_file(dir()?.join(AWS_PROBE));
    let _ = std::fs::remove_file(dir()?.join("ip"));
    if note.is_none() {
        crate::remote_daemon::stop();
        let _ = crate::remote_backend::clear();
    }
    println!("terminated {}", st.instance_id);
    Ok(())
}

pub fn ssh(cmd: Vec<String>) -> Result<()> {
    let mut c = match crate::remote_backend::load() {
        Some(Backend::Hosted) => {
            if cmd.is_empty() {
                // Native exec preserves byte streams, not terminal/PTY control.
                // Renew SSH compatibility admission explicitly, even after a
                // previous native-only lease acknowledgement.
                crate::remote_hosted::ensure_ready_for_ssh()?.ssh_command()
            } else {
                crate::remote_hosted::ensure_ready()?.command()
            }
        }
        Some(Backend::Ssh { host, opts }) => {
            crate::remote_backend::ssh_target(&host, &opts)?.command()
        }
        _ => aws_ssh_command()?,
    };
    if cmd.is_empty() {
        c.arg("-t");
    }
    c.args(cmd);
    let status = c.status()?;
    std::process::exit(status.code().unwrap_or(1));
}

fn aws_ssh_command() -> Result<Command> {
    let st = load_state()?
        .context("no remote machine: sign in to hosted builds with `justrust login`")?;
    let d = describe(&st)?;
    let ip = d.ip.with_context(|| {
        format!(
            "{} is {}, start it with justrust remote up",
            st.instance_id, d.state
        )
    })?;
    ssh_base(&ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waybar_unconfigured_is_empty() {
        let s = Status {
            state: "unconfigured".into(),
            ..Default::default()
        };
        let w = render_waybar(&s);
        assert!(w.contains("\"text\": \"\""));
        assert!(w.contains("unconfigured"));
    }

    #[test]
    fn waybar_running_shows_load_and_rtt() {
        let s = Status {
            configured: true,
            state: "running".into(),
            probe: Some(Probe {
                ok: true,
                ready: true,
                cores: Some(32),
                load1: Some(16.0),
                rtt_ms: Some(42.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let w = render_waybar(&s);
        assert!(w.contains("42ms") && w.contains("cpu 50%"), "{w}");
        assert!(w.contains("\"busy\""));
    }

    #[test]
    fn metrics_line_shows_every_field() {
        let p = Probe {
            at: 100.0,
            ok: true,
            rtt_ms: Some(29.0),
            temp_c: Some(54.4),
            cores: Some(32),
            load1: Some(8.0),
            mem_total_gb: Some(64.0),
            mem_used_gb: Some(16.0),
            disk_used_pct: Some(7.0),
            ..Default::default()
        };
        assert_eq!(
            metrics_line(&p, Some(2280.0), 118.0),
            "29ms · 54°C · cpu 25% · ram 25% · disk 7% · up 38m · 18s ago"
        );
        let no_temp = Probe { temp_c: None, ..p };
        assert!(!metrics_line(&no_temp, None, 118.0).contains('°'));
    }

    #[test]
    fn waybar_stopped() {
        let s = Status {
            configured: true,
            state: "stopped".into(),
            ..Default::default()
        };
        assert!(render_waybar(&s).contains(" off"));
    }

    fn ok_probe() -> Probe {
        Probe {
            at: now(),
            ok: true,
            ready: true,
            rtt_ms: Some(12.0),
            cores: Some(16),
            load1: Some(0.5),
            rustc: Some("rustc 1.90.0".into()),
            uptime_s: Some(7200.0),
            ..Default::default()
        }
    }

    fn daemon(connected: bool) -> DaemonState {
        DaemonState {
            connected,
            machine: "box".into(),
            roots: vec!["/home/me/a".into(), "/home/me/b".into()],
            files_pushed: 14,
        }
    }

    #[test]
    fn text_unconfigured_explains_setup() {
        let s = Status {
            backend: "none".into(),
            state: "unconfigured".into(),
            ..Default::default()
        };
        let t = render_text(&s);
        assert!(t.contains("not set up"), "{t}");
        assert!(t.contains("justrust login"), "{t}");
        assert!(!t.contains("ssh"), "{t}");
        assert!(!t.contains("sync daemon"), "{t}");
    }

    #[test]
    fn text_hosted_shows_account_and_credits() {
        let s = Status {
            configured: true,
            backend: "hosted".into(),
            state: "running".into(),
            host: Some("203.0.113.7".into()),
            hosted: Some(crate::remote_hosted::HostedStatus {
                me: Some(crate::remote_hosted::Me {
                    email: Some("a@b.c".into()),
                    tier: Some("pro".into()),
                    status: Some("active".into()),
                    build_hosts: true,
                    builds: None,
                    plan: None,
                }),
                hours_left: Some(12.5),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let t = render_text(&s);
        assert!(
            t.contains("hosted (Jcode subscription), machine running, session open"),
            "{t}"
        );
        assert!(t.contains("a@b.c (pro, active)"), "{t}");
        assert!(t.contains("12.5 h"), "{t}");
        assert!(t.contains("sync daemon: not running"), "{t}");
        assert!(render_waybar(&s).contains("hosted on 12h"));
        let e = Status {
            error: Some(crate::remote_hosted::SIGNED_OUT.into()),
            ..s
        };
        assert!(render_text(&e).contains("error: not signed in"));
        assert!(render_waybar(&e).contains("hosted ?"));
    }

    #[test]
    fn hosted_probe_waybar_shows_metrics_builds_and_sync_badge() {
        let s = Status {
            configured: true,
            backend: "hosted".into(),
            state: "running".into(),
            probe: Some(ok_probe()),
            daemon: Some(daemon(true)),
            hosted: Some(crate::remote_hosted::HostedStatus {
                builds: Some(crate::remote_hosted::Builds {
                    included: Some(5000),
                    included_used: Some(10),
                    can_build: true,
                    ..Default::default()
                }),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::from_str(&render_waybar(&s)).unwrap();
        let text = v["text"].as_str().unwrap();
        assert!(text.contains("hosted 12ms"), "{text}");
        assert!(text.contains("4990b"), "{text}");
        assert!(text.ends_with("sync 2r 14↑"), "{text}");
        assert_eq!(v["class"], "running");
        let t = render_text(&s);
        assert!(t.contains("round trip 12 ms"), "{t}");
        assert!(t.contains("16 cores, load 0.50"), "{t}");
        assert!(t.contains("up 2h00m"), "{t}");
        assert!(t.contains("sync daemon: connected to box"), "{t}");
        let s = Status {
            instance_type: Some("c7i.8xlarge".into()),
            region: Some("us-west-2".into()),
            ..s
        };
        assert!(render_text(&s).contains("machine: c7i.8xlarge in us-west-2\n"));
    }

    #[test]
    fn pool_slot_probe_reports_vm_limit_build_disk_and_running_state() {
        // Real hosted pool slot output (2026-12-03): no IMDS, /work data disk.
        let out = "96\n8.0\n28.88 2.10\n86\nrustc 1.99.1\nready\n-\n11700\n-\n\n\n\nLinux x86_64\n\
                   v\tos\tUbuntu 24.04 LTS\n\
                   build-disk\t/work\t792856576\t125829120\n\
                   pool-slot\t1\n\
                   virt\tCloud Hypervisor\n\
                   mem-limit\t17179869184\n\
                   balloon\t25232932864\n";
        let mut p = Probe::default();
        fill_probe(
            &mut p,
            Ok(std::process::Output {
                status: std::process::ExitStatus::default(),
                stdout: out.into(),
                stderr: vec![],
            }),
        );
        assert!(p.pool_slot);
        assert_eq!(p.virt.as_deref(), Some("Cloud Hypervisor"));
        assert_eq!(p.mem_limit_gb, Some(16.0));
        assert_eq!(p.balloon_gb.map(f64::round), Some(24.0));
        let b = p.build_disk.clone().unwrap();
        assert_eq!(b.mount, "/work");
        assert_eq!(b.free_gb.round(), 120.0);
        assert_eq!(b.used_pct().round(), 84.0);
        assert_eq!(p.instance_type, None);

        let mut h = crate::remote_hosted::HostedStatus {
            connected: true,
            ..Default::default()
        };
        assert_eq!(hosted_state("absent", &h, Some(&p)), "running");
        assert_eq!(hosted_state("absent", &h, None), "absent");
        h.pool = Some(crate::remote_hosted::PoolSlot {
            host_id: "i-0957661b96bb76672".into(),
            slot: 3,
            vcpus: 16,
        });
        assert_eq!(hosted_state("absent", &h, None), "running");
        h.connected = false;
        assert_eq!(hosted_state("absent", &h, Some(&p)), "absent");
        h.connected = true;

        let s = Status {
            configured: true,
            backend: "hosted".into(),
            state: "running".into(),
            probe: Some(p),
            hosted: Some(h),
            ..Default::default()
        };
        let t = render_text(&s);
        assert!(t.contains("machine running"), "{t}");
        assert!(
            t.contains("machine: shared pool slot 3 on host i-0957661b96bb76672 (16 vCPU billed share, Cloud Hypervisor microVM)"),
            "{t}"
        );
        assert!(
            t.contains("memory 2.1 / 28.9 GiB (this slot's VM limit"),
            "{t}"
        );
        assert!(t.contains("23.5 GiB more held by the host balloon"), "{t}");
        assert!(t.contains("cgroup limit 16.0 GiB"), "{t}");
        assert!(
            t.contains("disk 84% used, 120 of 756 GiB free on /work (build roots)"),
            "{t}"
        );
    }

    #[test]
    fn pool_slot_parse_rejects_malformed_values() {
        let ok = serde_json::json!({"host_id": "i-0abc", "slot": 2, "vcpus": 16});
        assert_eq!(
            crate::remote_hosted::PoolSlot::parse(&ok).map(|p| (p.slot, p.vcpus)),
            Some((2, 16))
        );
        for bad in [
            serde_json::json!(null),
            serde_json::json!({"host_id": "i-0\u{1b}[2J", "slot": 2, "vcpus": 16}),
            serde_json::json!({"host_id": "i-0abc", "slot": 0, "vcpus": 16}),
            serde_json::json!({"host_id": "i-0abc", "slot": 2}),
        ] {
            assert_eq!(crate::remote_hosted::PoolSlot::parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn probe_parses_instance_metadata() {
        let out = "32\n1.5\n61.77 2.00\n55\nrustc 1.90.0\nready\n29\n100.5\n-\nc7i.8xlarge\nus-west-2\nspot\n";
        let mut p = Probe::default();
        fill_probe(
            &mut p,
            Ok(std::process::Output {
                status: std::process::ExitStatus::default(),
                stdout: out.into(),
                stderr: vec![],
            }),
        );
        assert!(p.ok && p.ready);
        assert_eq!(p.idle_left_min, Some(29.0));
        assert_eq!(p.instance_type.as_deref(), Some("c7i.8xlarge"));
        assert_eq!(p.region.as_deref(), Some("us-west-2"));
        assert!(p.spot);
        // No metadata service (not EC2): empty lines.
        let mut q = Probe::default();
        fill_probe(
            &mut q,
            Ok(std::process::Output {
                status: std::process::ExitStatus::default(),
                stdout: "4\n0.1\n8 1\n10\nnone\nsetup\n-\n5\n-\n\n\n\n".into(),
                stderr: vec![],
            }),
        );
        assert_eq!(q.instance_type, None);
        assert!(!q.spot && !q.ready);
    }

    #[test]
    fn text_aws_keeps_machine_details_and_daemon() {
        let s = Status {
            configured: true,
            backend: "aws".into(),
            state: "stopped".into(),
            instance_id: Some("i-123".into()),
            instance_type: Some("c7i.8xlarge".into()),
            region: Some("us-west-2".into()),
            spot: true,
            daemon: Some(daemon(false)),
            routing: Some("auto".into()),
            ..Default::default()
        };
        let t = render_text(&s);
        assert!(t.contains("remote compile machine: stopped"), "{t}");
        assert!(t.contains("i-123 c7i.8xlarge in us-west-2 (spot)"), "{t}");
        assert!(t.contains("sync daemon: idle to box"), "{t}");
        assert!(t.contains("routing: JUSTRUST_REMOTE=auto"), "{t}");
        let r = Status {
            configured: true,
            local_reason_required: true,
            ..Default::default()
        };
        assert!(render_text(&r).contains("local builds require a reason: true"));
    }

    #[test]
    fn waybar_unconfigured_ignores_daemon() {
        let s = Status {
            backend: "none".into(),
            state: "unconfigured".into(),
            daemon: Some(daemon(true)),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::from_str(&render_waybar(&s)).unwrap();
        assert_eq!(v["text"], "");
    }

    #[test]
    fn user_data_ipv4_tcp_guard_precedes_ready() {
        let ud = user_data(30);
        assert!(ud.contains("nftables build-essential"));
        assert!(ud.contains("ip protocol tcp ip hdrlength > 5 counter drop"));
        assert!(ud.contains("-net.mptcp.enabled = 0"));
        assert!(ud.contains("if [ -e /proc/sys/net/mptcp/enabled ]; then"));
        assert!(ud.contains("Requires=justrust-ipv4-tcp-guard.service"));
        assert!(!ud.contains("flush ruleset"));
        assert!(
            ud.find("systemctl start justrust-ipv4-tcp-guard.service")
                .unwrap()
                < ud.find("touch /var/lib/justrust/ready").unwrap()
        );
    }

    #[test]
    fn user_data_has_idle_minutes() {
        assert!(user_data(17).contains("IDLE=17"));
    }

    /// systemd expands `%s` in unit files to the user's shell.
    #[test]
    fn unit_files_escape_percent() {
        let ud = user_data(30);
        let unit = ud
            .split("justrust-boot.service <<'EOF'")
            .nth(1)
            .and_then(|r| r.split("\nEOF").next())
            .unwrap();
        assert!(unit.contains("%%s") && !unit.replace("%%", "").contains('%'));
    }

    /// The boot unit must clear the previous boot's idle countdown.
    #[test]
    fn boot_unit_resets_idle_left() {
        let ud = user_data(30);
        let unit = ud
            .split("justrust-boot.service <<'EOF'")
            .nth(1)
            .and_then(|r| r.split("\nEOF").next())
            .unwrap();
        assert!(unit.contains("rm -f /var/lib/justrust/idle-left"), "{unit}");
    }

    #[test]
    fn fill_probe_darwin_arm64() {
        let out = "10\n1.92\n16.00 10.00\n11\nrustc 1.99.1\nready\n-\n472440\n-\nApple M4 (arm64)\nmacOS 27.2\non-demand\nDarwin arm64\n";
        let mut p = Probe::default();
        fill_probe(
            &mut p,
            Ok(std::process::Output {
                status: std::process::ExitStatus::default(),
                stdout: out.into(),
                stderr: vec![],
            }),
        );
        assert!(p.ok && p.ready);
        assert_eq!(p.cores, Some(10));
        assert_eq!(p.instance_type.as_deref(), Some("Apple M4 (arm64)"));
        assert_eq!(p.region.as_deref(), Some("macOS 27.2"));
        assert!(!p.spot);
        assert_eq!(p.uptime_s, Some(472440.0));
        assert_eq!(p.platform.as_deref(), Some("Darwin arm64"));
    }

    #[test]
    fn platform_comparison_decides_whether_binaries_run_here() {
        assert!(platform_differs("Darwin arm64", "Linux x86_64"));
        assert!(platform_differs("Linux aarch64", "Linux x86_64"));
        assert!(platform_differs("Linux aarch64", "Darwin arm64"));
        assert!(!platform_differs("Linux x86_64\n", "Linux x86_64"));
        assert!(!platform_differs("Darwin arm64", "Darwin arm64"));
        assert!(!platform_differs(&local_platform(), &local_platform()));
    }

    // Runs the real probe script through `sh`: every line the parser reads
    // must come out on this host, and `uname -sm` must be the last.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn probe_script_runs_on_this_host() {
        let out = Command::new("sh")
            .arg("-c")
            .arg(PROBE_SCRIPT)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        let mut p = Probe::default();
        fill_probe(&mut p, Ok(out));
        assert!(p.ok, "{p:?}");
        assert!(p.cores.is_some_and(|c| c > 0), "{p:?}");
        assert!(p.mem_total_gb.is_some_and(|m| m > 0.0), "{p:?}");
        assert!(p.mem_used_gb.is_some(), "{p:?}");
        assert!(p.uptime_s.is_some_and(|u| u > 0.0), "{p:?}");
        assert_eq!(p.platform, Some(local_platform()), "{p:?}");
    }

    #[test]
    fn text_ssh_renders_darwin_machine_details() {
        let s = Status {
            configured: true,
            backend: "ssh".into(),
            state: "running".into(),
            host: Some("wayamac".into()),
            instance_type: Some("Apple M4 (arm64)".into()),
            region: Some("macOS 27.2".into()),
            probe: Some(Probe {
                ok: true,
                ready: true,
                cores: Some(10),
                load1: Some(1.92),
                mem_total_gb: Some(16.0),
                mem_used_gb: Some(10.0),
                rustc: Some("rustc 1.99.1".into()),
                uptime_s: Some(472440.0),
                ..Default::default()
            }),
            daemon: Some(daemon(true)),
            routing: Some("default".into()),
            ..Default::default()
        };
        let t = render_text(&s);
        assert!(
            t.contains("remote compile machine: ssh (wayamac), running"),
            "{t}"
        );
        assert!(t.contains("Apple M4 (arm64) (macOS 27.2)"), "{t}");
        assert!(t.contains("up 131h14m"), "{t}");
    }

    #[test]
    fn probe_reports_the_default_toolchain_not_path_rustc() {
        let out = "16\n1.0\n28.9 20.4\n28\nrustc 1.99.1 (58cf8f9c3 2026-10-13)\nready\n-\n9.0\n-\n\n\n\nLinux x86_64\n\
                   v\ttoolchain\tjr-ac20de5e7921\n\
                   v\trustc\trustc 1.101.0-nightly (ac20de5e7 2026-10-11)\n\
                   v\twild\tWild 0.10.0 (compatible with GNU linkers)\n\
                   v\tkernel\t\nnot a version line\n";
        let mut p = Probe::default();
        fill_probe(
            &mut p,
            Ok(std::process::Output {
                status: std::process::ExitStatus::default(),
                stdout: out.into(),
                stderr: vec![],
            }),
        );
        let got: Vec<(&str, &str)> = p
            .versions
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("toolchain", "jr-ac20de5e7921"),
                ("rustc", "rustc 1.101.0-nightly (ac20de5e7 2026-10-11)"),
                ("wild", "Wild 0.10.0"),
            ]
        );
        assert_eq!(p.platform.as_deref(), Some("Linux x86_64"));
        let s = Status {
            configured: true,
            backend: "hosted".into(),
            state: "running".into(),
            client: "justrust 9.9.9 (source build)".into(),
            probe: Some(p),
            ..Default::default()
        };
        let t = render_text(&s);
        assert!(t.contains("    toolchain  jr-ac20de5e7921\n"), "{t}");
        assert!(t.contains("    system     rustc 1.99.1"), "{t}");
        assert!(!t.contains("  toolchain rustc 1.99.1"), "{t}");
        assert!(t.contains("client: justrust 9.9.9 (source build)\n"), "{t}");
    }

    #[test]
    fn a_probe_cached_by_an_older_client_is_refreshed() {
        let mut p = Probe {
            at: now(),
            ok: true,
            ..Default::default()
        };
        assert!(!probe_fresh(&p), "no versions: written by an old client");
        p.versions = vec![Version {
            name: "kernel".into(),
            value: "6.1".into(),
        }];
        assert!(probe_fresh(&p));
        p.at -= PROBE_TTL + 1.0;
        assert!(!probe_fresh(&p));
        // A failed probe has nothing to add: do not hammer an unreachable host.
        let failed = Probe {
            at: now(),
            ..Default::default()
        };
        assert!(probe_fresh(&failed));
    }

    // The version lines come after everything the positional parser reads.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn probe_script_reports_versions_on_this_host() {
        let out = Command::new("sh")
            .arg("-c")
            .arg(probe_script())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        let mut p = Probe::default();
        fill_probe(&mut p, Ok(out));
        assert!(p.ok, "{p:?}");
        assert_eq!(p.platform, Some(local_platform()), "{p:?}");
        let names: Vec<&str> = p.versions.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names.first(), Some(&"toolchain"), "{p:?}");
        assert!(names.contains(&"kernel"), "{p:?}");
    }

    #[test]
    fn probe_script_matches_kern_boottime_sec_not_usec() {
        assert!(
            PROBE_SCRIPT.contains(r"sed -n 's/.*{ sec = \([0-9]*\).*/\1/p'"),
            "PROBE_SCRIPT must anchor on '{{ sec = ' so usec is not matched"
        );
    }
}
