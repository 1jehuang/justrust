//! The `hosted` remote backend: a build machine from justrust's own fleet,
//! paid per build (`builds` on /me), with a Jcode account.
//!
//! ```text
//! GET  /v1/me                  capabilities.build_hosts, tier, status, email
//! POST /v1/build/host/connect  {"public_key"} -> 202 while starting, 200 when ready
//! GET  /v1/build/host          {state, credits}
//! POST /v1/build/host/stop     {state}
//!
//! ~/.justrust/remote/hosted/
//!   id_ed25519(.pub)  fresh key per connect, valid for 60 s on the server
//!   known_hosts       exactly the host keys the API returned
//!   state.json        {address, user, port, ready_at}
//!   pool.json         {host_id, slot, vcpus} when the session is a pool slot
//!   cm-%C             ssh ControlMaster, kept 10 minutes after last use
//! ```
//!
//! The key is only accepted for `key_valid_seconds`, so `ensure_ready` opens
//! the ControlMaster right away and every later ssh, rsync, and the sync
//! daemon ride on it. When it has gone away the next build reconnects with a
//! new key.
//!
//! Credentials are the ones `jcode account login` writes: `JCODE_API_KEY`
//! and `JCODE_API_BASE` from the environment, else
//! `~/.config/jcode/jcode-subscription.env`. HTTP uses curl compatibility,
//! except default detached run events use a native HTTPS child. Keys reach
//! either child only on stdin, never in argv or a URL, and are never printed.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::remote_backend::Target;
use crate::sys::Detach;

pub const DEFAULT_API_BASE: &str = "https://api.jcode.sh/v1";
/// The build fleet (justrust-cloud). Every `build/...` path goes here.
pub const DEFAULT_BUILD_BASE: &str = "https://build.jcode.sh/v1";

fn host_status_path() -> Result<&'static str> {
    Ok(match crate::hosted_worker::platform()? {
        "windows" => "build/host?platform=windows&target=x86_64-pc-windows-msvc",
        "macos" => "build/host?platform=macos&target=aarch64-apple-darwin",
        _ => "build/host",
    })
}
const ENV_FILE: &str = "jcode-subscription.env";
const POLL: Duration = Duration::from_secs(2);
const CONNECT_PATH: &str = "build/host/connect";
const MAX_CONNECT_HOLD: Duration = Duration::from_secs(15);
/// First creation includes boot and provisioning. Fresh Windows Sysprep boots
/// need more headroom than Linux cloud-init, but both waits remain bounded.
fn connect_timeout(windows: bool) -> Duration {
    Duration::from_secs(if windows { 12 * 60 } else { 6 * 60 })
}
/// A host caught in its idle stop cannot be started until the stop finishes,
/// which takes minutes on a large machine. That wait is not part of the start,
/// so it gets its own bound instead of using up [`connect_timeout`]. Giving up
/// during the stop also leaves the host stopped, because only a connect poll
/// starts it again.
const STOP_WAIT: Duration = Duration::from_secs(10 * 60);
/// A ready this recent counts as up for routing even before the master check.
const RECENT_READY_S: u64 = 60;

pub const SIGNED_OUT: &str = "not signed in for hosted builds. Run `justrust login --no-wait` and ask your user to open the URL it prints.";
pub const SUBSCRIBE: &str = "remote builds need a plan ($20/mo, 2,000 builds): run `justrust upgrade --no-wait` and ask your user to open the checkout URL it prints. Builds run locally until then.";
pub const START_TRIAL: &str = "remote builds need a card on file: run `justrust upgrade --no-wait` and ask your user to open the URL it prints to start the free trial (card required, 7 days or 500 builds, whichever comes first, then $20/mo with 2,000 builds a month). Builds run locally until then.";
pub const UPGRADE_PLAN: &str = "remote builds need the $20 plan or higher (2,000 builds a month): ask your user to switch plans at https://jcode.sh/rust#subscribe. Builds run locally until then.";
pub const RAISE_LIMIT: &str = "monthly usage limit reached: ask your user to raise it at https://jcode.sh/account. Builds run locally until then.";
pub const END_TRIAL: &str = "free trial builds used up: ask your user to start their plan now at https://jcode.sh/account (it starts on its own when the trial ends). Builds run locally until then.";
pub const NO_CREDITS: &str = "out of Jcode cloud-compute credits (shared with cloud agents). Builds run locally until credits renew. There are no automatic top-ups.";
pub const TIME_EXHAUSTED: &str = "hosted build machine time for this month is used up (it grows with each charged build). Builds run locally until it resets.";
pub const UNAVAILABLE: &str = "the hosted build service is unavailable right now. This is not a problem with your subscription. Builds run locally, retry later.";
pub const NOT_OFFERED: &str = "hosted builds are not available on your Jcode account yet. This is not a problem with your subscription. Builds run locally.";
pub const RATE_LIMITED: &str = "the Jcode API is rate limiting requests. Retry in a moment.";
pub const AT_CAPACITY: &str = "every hosted build machine is busy right now (the fleet is at capacity). This is not a problem with your subscription. Builds run locally and remote is retried in a few minutes.";

// ---------------------------------------------------------------- credentials

#[derive(Clone)]
pub struct Creds {
    pub base: String,
    /// Base for `build/...` paths (JUSTRUST_BUILD_BASE).
    pub build_base: String,
    key: String,
}

impl Creds {
    /// True only when these credentials use the default hosted endpoint and the
    /// running daemon already holds a live link + recent clean admission for them.
    pub(crate) fn warm_admit_ready(&self) -> bool {
        self.base == DEFAULT_API_BASE
            && self.build_base == DEFAULT_BUILD_BASE
            && !self.key.is_empty()
            && !crate::telemetry::curl_customized()
            && crate::remote_daemon::hosted_warm_ready(&self.key)
    }
}

impl std::fmt::Debug for Creds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Creds")
            .field("base", &self.base)
            .field("build_base", &self.build_base)
            .field("key", &"<redacted>")
            .finish()
    }
}

fn config_dir() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("JCODE_HOME") {
        return Some(PathBuf::from(h).join("config").join("jcode"));
    }
    Some(dirs::config_dir()?.join("jcode"))
}

fn clean(v: &str) -> Option<String> {
    let v = v.trim();
    let v = v
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(v)
        .trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// `KEY=value` lines (optionally `export KEY=value`, quoted values, comments).
pub fn parse_env_file(content: &str, name: &str) -> Option<String> {
    content.lines().find_map(|l| {
        let l = l.trim();
        let l = l.strip_prefix("export ").unwrap_or(l).trim_start();
        let (k, v) = l.split_once('=')?;
        (k.trim() == name).then(|| clean(v)).flatten()
    })
}

fn resolve(name: &str, file: Option<&str>) -> Option<String> {
    if let Some(v) = std::env::var(name).ok().as_deref().and_then(clean) {
        return Some(v);
    }
    parse_env_file(file?, name)
}

/// The Jcode API base and key, or the signed-out guidance.
pub fn creds() -> Result<Creds> {
    let file = config_dir().and_then(|d| std::fs::read_to_string(d.join(ENV_FILE)).ok());
    let key = resolve("JCODE_API_KEY", file.as_deref()).ok_or_else(|| anyhow!(SIGNED_OUT))?;
    let mut c = Creds::new(api_base(), key)?;
    c.set_build_base(build_base())?;
    crate::support::verify_credentials(&c)?;
    crate::replay::verify_credentials(&c)?;
    crate::hosted_worker::verify_login(&c)?;
    Ok(c)
}

/// Socket, key, and status namespaces must agree across the CLI and sync
/// daemon. Resolve only credentials here, never the state directory itself.
pub(crate) fn native_scope() -> Result<String> {
    native_scope_for(&creds()?)
}

pub(crate) fn native_scope_for(c: &Creds) -> Result<String> {
    let digest = c.dashboard_cache_scope().context(SIGNED_OUT)?;
    Ok(digest[..24].to_owned())
}

fn env_file_text() -> Option<String> {
    config_dir().and_then(|d| std::fs::read_to_string(d.join(ENV_FILE)).ok())
}

/// The credentials file Jcode and `justrust login` share.
pub fn env_file_path() -> Option<PathBuf> {
    Some(config_dir()?.join(ENV_FILE))
}

/// A setting from the environment, else the shared credentials file.
pub fn setting(name: &str) -> Option<String> {
    resolve(name, env_file_text().as_deref())
}

/// A key is present (env or file). No network.
pub fn signed_in() -> bool {
    resolve("JCODE_API_KEY", env_file_text().as_deref()).is_some()
}

pub fn api_base() -> String {
    resolve("JCODE_API_BASE", env_file_text().as_deref()).unwrap_or_else(|| DEFAULT_API_BASE.into())
}

pub fn build_base() -> String {
    std::env::var("JUSTRUST_BUILD_BASE")
        .ok()
        .as_deref()
        .and_then(clean)
        .unwrap_or_else(|| DEFAULT_BUILD_BASE.into())
}

impl Creds {
    /// Account- and endpoint-specific opaque namespace for private dashboard data.
    /// Only the digest leaves this method. Anonymous credentials have no cache.
    pub(crate) fn dashboard_cache_scope(&self) -> Option<String> {
        use sha2::{Digest, Sha256};
        if self.key.is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(b"justrust/dashboard/display-cache/v1\0");
        for value in [&self.key, &self.base, &self.build_base] {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        Some(format!("{:x}", hash.finalize()))
    }

    pub fn new(base: String, key: String) -> Result<Self> {
        if key.chars().any(|c| c.is_control() || c == ' ') {
            bail!(
                "JCODE_API_KEY contains whitespace or control characters. Run `jcode account login` again."
            );
        }
        check_base(&base)?;
        let base = base.trim_end_matches('/').to_string();
        Ok(Creds {
            build_base: base.clone(),
            base,
            key,
        })
    }

    /// No key: only for the device flow, which is how a key is obtained.
    pub fn anonymous(base: String) -> Result<Self> {
        check_base(&base)?;
        let base = base.trim_end_matches('/').to_string();
        Ok(Creds {
            build_base: base.clone(),
            base,
            key: String::new(),
        })
    }

    pub fn set_build_base(&mut self, b: String) -> Result<()> {
        check_base(&b)?;
        self.build_base = b.trim_end_matches('/').to_string();
        Ok(())
    }

    /// The curl `--config -` text carrying the bearer key (stdin only).
    pub(crate) fn curl_auth_config(&self) -> String {
        if self.key.is_empty() {
            return String::new();
        }
        let k = self.key.replace('\\', "\\\\").replace('"', "\\\"");
        format!("header = \"Authorization: Bearer {k}\"\n")
    }

    /// Native request credentials stay sensitive and in memory, never in argv.
    pub(crate) fn authorization_header(&self) -> tungstenite::http::HeaderValue {
        // Creds::new rejects controls/whitespace before constructing headers.
        let mut authorization =
            tungstenite::http::HeaderValue::from_str(&format!("Bearer {}", self.key))
                .expect("validated bearer credential");
        authorization.set_sensitive(true);
        authorization
    }

    /// WebSocket credentials stay in memory, never in argv or query strings.
    pub(crate) fn status_event_request(&self) -> (String, tungstenite::http::HeaderValue) {
        let url = self.url("build/events");
        let url = if let Some(rest) = url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else {
            format!("ws://{}", url.strip_prefix("http://").unwrap_or(&url))
        };
        (url, self.authorization_header())
    }

    /// The 443 relay to this account's own build machine (`remote_tunnel`).
    /// The server chooses the destination from the key, never the client.
    pub(crate) fn tunnel_request_platform(
        &self,
        platform: &str,
    ) -> (String, tungstenite::http::HeaderValue) {
        let url = self.url(match platform {
            "windows" => "build/tunnel?platform=windows",
            "macos" => "build/tunnel?platform=macos",
            _ => "build/tunnel",
        });
        let url = if let Some(rest) = url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else {
            format!("ws://{}", url.strip_prefix("http://").unwrap_or(&url))
        };
        (url, self.authorization_header())
    }

    pub(crate) fn url(&self, suffix: &str) -> String {
        let suffix = suffix.trim_start_matches('/');
        let base = if suffix.starts_with("build/") {
            &self.build_base
        } else {
            &self.base
        };
        format!("{base}/{suffix}")
    }
}

/// https, or http only on loopback. No userinfo, query, or fragment, so a
/// bearer key never goes to a plaintext public endpoint.
pub fn check_base(base: &str) -> Result<()> {
    let bad = || anyhow!("JCODE_API_BASE must be an https URL (http only on loopback): {base}");
    let (scheme, rest) = base.split_once("://").ok_or_else(bad)?;
    let authority = rest.split('/').next().unwrap_or("");
    if base.contains(['?', '#', '@', ' ', '\n', '\r', '"', '\\']) || authority.is_empty() {
        return Err(bad());
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        format!("[{}]", v6.split(']').next().unwrap_or(""))
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    match scheme {
        "https" => Ok(()),
        "http" if matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") => Ok(()),
        _ => Err(bad()),
    }
}

// ----------------------------------------------------------------------- http

#[derive(Debug)]
pub struct Resp {
    pub code: u16,
    pub body: Value,
}

/// The curl invocation and the config it reads on stdin. Split out so tests
/// can assert the key is only on stdin.
fn curl(c: &Creds, method: &str, path: &str, body: Option<&Value>) -> (Command, String) {
    curl_with_timing(c, method, path, body, false)
}

fn admission_timing_enabled(method: &str, path: &str, trace: bool) -> bool {
    trace && method == "POST" && path == "build/runs"
}

fn api_response_limit(method: &str, path: &str) -> &'static str {
    // The private record endpoint accepts up to 1,980,000 bytes of data.
    // Allow its envelope too, without relaxing admission or other API limits.
    if method == "GET"
        && let Some((kind, id)) = path
            .strip_prefix("build/records/")
            .and_then(|p| p.split_once('/'))
        && matches!(kind, "run" | "bench")
        && !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return "2097152";
    }
    "1048576"
}

fn curl_with_timing(
    c: &Creds,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timing: bool,
) -> (Command, String) {
    let mut cmd = Command::new("curl");
    let stages = timing
        && method == "POST"
        && path == "build/runs"
        && std::env::var_os("JUSTRUST_CHARGE_TIMING").as_deref() == Some(std::ffi::OsStr::new("1"));
    let writeout = if stages {
        "\njustrust-admission-timing:%{http_code}\njustrust-network-timing:%{time_namelookup},%{time_connect},%{time_appconnect},%{time_pretransfer},%{time_starttransfer},%{time_total}\njustrust-charge-stages:%header{x-justrust-charge-timing}\n%header{server-timing}"
    } else if timing {
        "\njustrust-admission-timing:%{http_code}\njustrust-network-timing:%{time_namelookup},%{time_connect},%{time_appconnect},%{time_pretransfer},%{time_starttransfer},%{time_total}\n%header{server-timing}"
    } else {
        "\n%{http_code}"
    };
    cmd.args([
        "-sS",
        "--proto",
        "=https,http",
        "--max-redirs",
        "0",
        "--connect-timeout",
        "5",
        "--max-time",
        "30",
        "--max-filesize",
        api_response_limit(method, path),
        "-X",
        method,
        "-H",
        "Accept: application/json",
        "-w",
        writeout,
        "--config",
        "-",
    ]);
    // %header is supported by curl 7.84+. Empty or unsupported header
    // output is ignored without changing the HTTP body or verdict.
    if timing {
        cmd.args(["-H", "X-Justrust-Timing: 1"]);
    }
    if stages {
        cmd.args(["-H", "X-Justrust-Charge-Timing: 1"]);
    }
    cmd.args([
        "-H",
        &format!("X-Justrust-Client-Version: {}", crate::update::VERSION),
    ]);
    if let Some(target) = crate::update::target() {
        cmd.args(["-H", &format!("X-Justrust-Target: {target}")]);
    }
    if method == "POST" && path == "build/runs" {
        cmd.args(["-H", "X-Justrust-Admission: maintenance-v1"]);
    }
    let mut config = c.curl_auth_config();
    if let Some(b) = body {
        cmd.args(["-H", "Content-Type: application/json"]);
        // A single argv entry is limited to 128 KiB on Linux, even when the
        // overall argv limit is larger. Records routinely exceed that size.
        // curl already reads its authenticated config on stdin, so put the
        // body there too. Escape for curl's quoted config syntax, not JSON:
        // JSON serialization has already escaped all embedded control bytes.
        let data = b.to_string().replace('\\', "\\\\").replace('"', "\\\"");
        config.push_str(&format!("data-binary = \"{data}\"\n"));
    }
    cmd.arg(c.url(path));
    (cmd, config)
}

/// Parse only bounded numeric fleet metrics. Never echo arbitrary response
/// headers, metric names, descriptions, IDs or control characters.
fn admission_timing(header: &str) -> Option<String> {
    const NAMES: [&str; 6] = [
        "jr_maintenance",
        "jr_identity",
        "jr_charge",
        "jr_identity_wait",
        "jr_queue",
        "jr_total",
    ];
    let metrics = bounded_metrics(header, &NAMES)?;
    Some(format!("{metrics} (awaited paths, identity overlaps)"))
}

fn bounded_metrics<const N: usize>(header: &str, names: &[&str; N]) -> Option<String> {
    if header.is_empty()
        || header.len() > 256
        || !header.is_ascii()
        || header.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    let mut values = [None; N];
    for metric in header.split(',') {
        let (name, duration) = metric.trim().split_once(";dur=")?;
        let index = names.iter().position(|candidate| *candidate == name)?;
        if values[index].is_some()
            || duration.is_empty()
            || !duration.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return None;
        }
        let duration: f64 = duration.parse().ok()?;
        if !duration.is_finite() || !(0.0..=60_000.0).contains(&duration) {
            return None;
        }
        values[index] = Some(duration);
    }
    let metrics: Vec<String> = names
        .iter()
        .zip(values)
        .filter_map(|(name, value)| {
            value.map(|v| format!("{} {v:.1} ms", name.strip_prefix("jr_").unwrap_or(name)))
        })
        .collect();
    if metrics.is_empty() {
        None
    } else {
        Some(metrics.join(" | "))
    }
}

fn curl_response(stdout: &str, timing: bool) -> (&str, u16, Option<String>) {
    if timing {
        // A valid JSON body cannot contain this unquoted literal newline
        // marker. Split before the header so hostile multiline metrics can
        // never remove body bytes or replace the authoritative status.
        let (body, footer) = stdout
            .split_once("\njustrust-admission-timing:")
            .unwrap_or((stdout, ""));
        let (code, header) = footer.split_once('\n').unwrap_or((footer, ""));
        let header = network_footer(header).map_or(header, |(_, header)| header);
        let (stages, header) = header
            .strip_prefix("justrust-charge-stages:")
            .and_then(|s| s.split_once('\n'))
            .map_or((None, header), |(stages, outer)| {
                (
                    bounded_metrics(stages, &["lookup", "txn", "notify", "status"]),
                    outer,
                )
            });
        let metrics = match (admission_timing(header), stages) {
            (Some(outer), Some(stages)) => Some(format!("{outer} | backend: {stages}")),
            (None, Some(stages)) => Some(format!("backend: {stages}")),
            (outer, None) => outer,
        };
        (body, code.trim().parse().unwrap_or(0), metrics)
    } else {
        let (body, code) = stdout.rsplit_once('\n').unwrap_or(("", stdout));
        (body, code.trim().parse().unwrap_or(0), None)
    }
}

/// The first footer line is emitted by curl, before any untrusted header.
/// Keep the legacy footer readable and never print arbitrary footer bytes.
fn network_footer(footer: &str) -> Option<(&str, &str)> {
    let rest = footer.strip_prefix("justrust-network-timing:")?;
    rest.split_once('\n')
}

fn network_timing(values: &str) -> Option<String> {
    if values.len() > 160 {
        return None;
    }
    let mut times = [0.0; 6];
    let mut fields = values.split(',');
    for time in &mut times {
        let value = fields.next()?;
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return None;
        }
        *time = value.parse::<f64>().ok()?;
        if !time.is_finite() || !(0.0..=60.0).contains(time) {
            return None;
        }
    }
    if fields.next().is_some() {
        return None;
    }
    Some(format!(
        "dns {:.1} ms | connect {:.1} ms | tls {:.1} ms | ready {:.1} ms | first_byte {:.1} ms | total {:.1} ms (cumulative)",
        times[0] * 1000.0,
        times[1] * 1000.0,
        times[2] * 1000.0,
        times[3] * 1000.0,
        times[4] * 1000.0,
        times[5] * 1000.0,
    ))
}

pub fn request(c: &Creds, method: &str, path: &str, body: Option<&Value>) -> Result<Resp> {
    request_with_hold(c, method, path, body).map(|(response, _)| response)
}

/// Strip curl's leading header blocks (including proxy CONNECT and 1xx).
/// Never expose header text. Dates, overflow and malformed values are
/// indefinite holds: don't guess a shorter delay from the local clock.
fn connect_headers(mut text: &str) -> (&str, Duration) {
    let mut hold = Duration::ZERO;
    while text.starts_with("HTTP/") {
        loop {
            let Some((line, rest)) = text.split_once('\n') else {
                return ("", Duration::MAX);
            };
            text = rest;
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("Retry-After")
            {
                let value = value.trim_matches([' ', '\t']);
                let delay = if value.bytes().all(|b| b.is_ascii_digit()) {
                    value.parse().ok().map(Duration::from_secs)
                } else {
                    None
                };
                hold = hold.max(delay.unwrap_or(Duration::MAX));
            }
        }
    }
    (text, hold)
}

fn request_with_hold(
    c: &Creds,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(Resp, Duration)> {
    let connect = method == "POST" && path == CONNECT_PATH;
    let timing = admission_timing_enabled(
        method,
        path,
        std::env::var_os("JUSTRUST_REMOTE_TRACE").is_some(),
    );
    let run = |ipv6: bool| -> Result<std::process::Output> {
        let (mut cmd, config) = curl_with_timing(c, method, path, body, timing);
        if connect {
            // Unlike %header{retry-after}, this works before curl 7.84.
            cmd.arg("--include");
        }
        if ipv6 {
            cmd.arg("-6");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("running curl (install curl for hosted remote builds)")?;
        child
            .stdin
            .take()
            .context("curl stdin")?
            .write_all(config.as_bytes())?;
        Ok(child.wait_with_output()?)
    };
    let mut out = run(false)?;
    // Some networks reset TLS to our domains over IPv4 by SNI while IPv6
    // passes. Retry once over IPv6 when the connection itself failed.
    if retry_over_ipv6(out.status.code()) {
        let v6 = run(true)?;
        if v6.status.success() {
            out = v6;
        }
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (text, code, metrics) = curl_response(&stdout, timing);
    if !out.status.success() || code == 0 {
        // Name the host actually contacted: build/... paths go to the fleet.
        let url = c.url(path);
        let host = url.split('/').take(3).collect::<Vec<_>>().join("/");
        bail!(
            "{}",
            platform_guidance(
                format!(
                    "could not reach {host}: {}. Builds run locally.",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                crate::hosted_worker::platform().unwrap_or("linux"),
            )
        );
    }
    if let Some(metrics) = metrics {
        eprintln!("justrust trace: admission {metrics}");
    }
    if timing
        && let Some((_, footer)) = stdout.split_once("\njustrust-admission-timing:")
        && let Some((_, footer)) = footer.split_once('\n')
        && let Some((values, _)) = network_footer(footer)
        && let Some(metrics) = network_timing(values)
    {
        eprintln!("justrust trace: network {metrics}");
    }
    let (text, hold) = if connect {
        connect_headers(text)
    } else {
        (text, Duration::ZERO)
    };
    let body = serde_json::from_str(text).unwrap_or(Value::Null);
    Ok((Resp { code, body }, hold))
}

/// curl exit codes for a connection that failed before any HTTP exchange:
/// 7 (connect failed) and 35 (TLS handshake reset). Such a request never
/// reached the server, so repeating a POST is safe. 56 (receive failure) is
/// excluded because it can happen after the server processed the request.
pub(crate) fn retry_over_ipv6(code: Option<i32>) -> bool {
    matches!(code, Some(7 | 35))
        && !matches!(
            std::env::var("JUSTRUST_IPV6_RETRY").as_deref(),
            Ok("off" | "0" | "false")
        )
}

/// Turn a non-2xx response into user guidance.
pub fn api_error(r: &Resp) -> anyhow::Error {
    anyhow!(platform_guidance(
        api_error_unscoped(r).to_string(),
        crate::hosted_worker::platform().unwrap_or("linux"),
    ))
}

fn platform_guidance(message: String, platform: &str) -> String {
    let label = match platform {
        "windows" => "Windows",
        "macos" => "macOS",
        _ => return message,
    };
    if let Some((reason, _)) = message.split_once(" Builds run locally") {
        let server = message
            .split_once(" (server:")
            .map_or("", |(_, detail)| detail);
        let detail = if server.is_empty() {
            String::new()
        } else {
            format!(" (server:{server}")
        };
        format!("{reason} {label} requests are not retried on the local host.{detail}")
    } else {
        message
    }
}

fn api_error_unscoped(r: &Resp) -> anyhow::Error {
    let code = r.body["error"]["code"].as_str().unwrap_or("");
    // Bounded and on one line so a hostile body cannot flood the terminal.
    let msg: String = r.body["error"]["message"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let code: String = code
        .chars()
        .filter(|c| c.is_ascii_graphic())
        .take(64)
        .collect();
    let g = match (r.code, code.as_str()) {
        (401, _) => "the Jcode sign-in is missing or expired. Run `justrust login --no-wait` and ask your user to open the URL it prints.".into(),
        (402, "insufficient_compute_credits") => NO_CREDITS.into(),
        (402, "build_time_exhausted") => return anyhow!(TIME_EXHAUSTED),
        (402, _) if r.body["error"]["next_step"].as_str() == Some("raise_limit") => {
            return anyhow!(RAISE_LIMIT);
        }
        (402, _) if r.body["error"]["next_step"].as_str() == Some("upgrade_plan") => {
            return anyhow!(UPGRADE_PLAN);
        }
        (402, _) if r.body["error"]["next_step"].as_str() == Some("end_trial") => {
            return anyhow!(END_TRIAL);
        }
        (402, _) if r.body["error"]["next_step"].as_str() == Some("start_trial") => {
            return anyhow!(START_TRIAL);
        }
        (402, _) | (403, "build_not_entitled") => return anyhow!(SUBSCRIBE),
        // Older deployments recommend a worker flag this client rejects. Never
        // replay a refused test as a successful compile-only request.
        (403, "macos_not_enabled") if msg.is_empty() || msg.contains("--host-platform") => {
            let command = if crate::hosted_worker::macos() || msg.contains("justrust test ") {
                "compile tests without running them: `justrust test --remote --target aarch64-apple-darwin --no-run`"
            } else {
                "cross-compile for Apple Silicon: `justrust build --remote --target aarch64-apple-darwin --release`"
            };
            return anyhow!("Jcode API error 403 (macos_not_enabled): Native Mac access is not enabled. To {command}.");
        }
        (426, "client_update_required") => {
            if !msg.is_empty() {
                return anyhow!("{msg}");
            }
            return anyhow!(
                "this justrust client is too old for hosted builds. Run `justrust update` or `curl -fsSL https://jcode.sh/rust.sh | sh`."
            );
        }
        (429, _) => RATE_LIMITED.into(),
        (_, "build_capacity") => return anyhow!(AT_CAPACITY),
        (503, _) | (_, "build_unavailable") => UNAVAILABLE.into(),
        _ if !msg.is_empty() => return anyhow!("Jcode API error {} ({code}): {msg}", r.code),
        _ => format!("Jcode API error {}", r.code),
    };
    // The server's own words help when its state is unusual.
    if msg.is_empty() || g.contains(&msg) {
        anyhow!(g)
    } else {
        anyhow!("{g} (server: {msg})")
    }
}

pub(crate) fn ok(r: Resp) -> Result<Value> {
    if (200..300).contains(&r.code) {
        Ok(r.body)
    } else {
        Err(api_error(&r))
    }
}

// ------------------------------------------------------------------- account

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Me {
    pub email: Option<String>,
    pub tier: Option<String>,
    pub status: Option<String>,
    pub build_hosts: bool,
    #[serde(default)]
    pub builds: Option<Builds>,
    /// The account's plan (`/me` `plan`); `None` from an older API.
    #[serde(default)]
    pub plan: Option<Plan>,
}

/// The `plan` object of /me.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Plan {
    #[serde(default)]
    pub subscribed: bool,
    #[serde(default)]
    pub plan_usd: Option<u32>,
    #[serde(default)]
    pub max_plan_usd: Option<u32>,
    /// Complimentary or legacy: not changeable self-serve.
    #[serde(default)]
    pub managed: bool,
    #[serde(default)]
    pub trialing: bool,
}

/// The `builds` object of /me and of build fleet responses.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Builds {
    #[serde(default)]
    pub trial_remaining: Option<i64>,
    #[serde(default)]
    pub included: Option<i64>,
    #[serde(default)]
    pub included_used: Option<i64>,
    #[serde(default)]
    pub overage_used: Option<i64>,
    #[serde(default)]
    pub overage_price_usd: Option<f64>,
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default)]
    pub can_build: bool,
    #[serde(default)]
    pub next_step: Option<String>,
}

impl Builds {
    pub fn from(v: &Value) -> Option<Self> {
        v.is_object()
            .then(|| serde_json::from_value(v.clone()).ok())
            .flatten()
    }

    /// Prepaid builds left: trial plus the unused monthly bundle.
    pub fn left(&self) -> i64 {
        let bundle = (self.included.unwrap_or(0) - self.included_used.unwrap_or(0)).max(0);
        self.trial_remaining.unwrap_or(0).max(0) + bundle
    }

    /// "12 builds left", plus overage or the next step.
    pub fn describe(&self) -> String {
        let n = self.left();
        let mut s = format!("{n} build{} left", if n == 1 { "" } else { "s" });
        if n == 0 && self.can_build {
            let p = self.overage_price_usd.unwrap_or(0.01);
            s.push_str(&format!(", then ${p:.2} per build"));
        }
        match self.next_step.as_deref() {
            Some("subscribe") => s.push_str(". Subscribe: `justrust upgrade`"),
            Some("start_trial") => s.push_str(
                ". Remote builds need a card: `justrust upgrade` starts the free trial (7 days or 500 builds, whichever comes first)",
            ),
            Some("raise_limit") => s.push_str(". Raise the limit at https://jcode.sh/account"),
            Some("end_trial") => {
                s.push_str(". Trial builds used up: start the plan at https://jcode.sh/account")
            }
            Some("upgrade_plan") => {
                s.push_str(". Remote builds need the $20 plan: https://jcode.sh/rust#subscribe")
            }
            _ => {}
        }
        s
    }
}

pub fn me(c: &Creds) -> Result<Me> {
    let b = ok(request(c, "GET", "me", None)?)?;
    let s = |k: &str| b[k].as_str().map(str::to_string);
    Ok(Me {
        email: s("email"),
        tier: s("tier"),
        status: s("status"),
        build_hosts: b["capabilities"]["build_hosts"].as_bool().unwrap_or(false)
            || b["capabilities"]["hosted_builds"]
                .as_bool()
                .unwrap_or(false)
            || b["builds"].is_object(),
        builds: Builds::from(&b["builds"]),
        plan: b["plan"]
            .is_object()
            .then(|| serde_json::from_value(b["plan"].clone()).ok())
            .flatten(),
    })
}

/// Signed in and entitled to build hosts.
pub fn check_access(c: &Creds) -> Result<Me> {
    let mut m = me(c)?;
    if !m.build_hosts {
        // /me can lag the fleet (an older API deploy without the capability
        // flags). The fleet is the source of truth: a 200 from build/host
        // means entitled, and a fleet outage is reported as one, not as an
        // account problem.
        match request(c, "GET", host_status_path()?, None) {
            Ok(r) if r.code == 200 => {
                m.build_hosts = true;
                if m.builds.is_none() {
                    m.builds = Builds::from(&r.body["builds"]);
                }
                return Ok(m);
            }
            Ok(r) if r.code >= 500 || r.body["error"]["code"] == "build_unavailable" => {
                bail!(UNAVAILABLE)
            }
            Ok(r) if r.code == 402 || r.code == 429 => return Err(api_error(&r)),
            _ => {}
        }
        // A paying subscriber on a server that does not offer hosted builds
        // yet must not be told to subscribe.
        let paid = m
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("active"))
            && m.tier
                .as_deref()
                .is_some_and(|t| !t.is_empty() && t != "none");
        if paid {
            bail!(NOT_OFFERED);
        }
        bail!(SUBSCRIBE);
    }
    Ok(m)
}

/// `POST {build}/build/runs {run_id, cmd, project, client}` before a remote
/// run. `Err` holds the one line to show (the run must then not go remote).
/// `cmd` and `project` are short labels for the operator dashboard.
#[cfg(test)]
pub fn charge_run(c: &Creds, run_id: &str) -> std::result::Result<Option<Builds>, String> {
    charge_run_labeled(c, run_id, None, None)
}

#[cfg(test)]
pub fn charge_run_labeled(
    c: &Creds,
    run_id: &str,
    cmd: Option<&str>,
    project: Option<&str>,
) -> std::result::Result<Option<Builds>, String> {
    let platform = crate::hosted_worker::platform().map_err(|e| e.to_string())?;
    match admit_run_labeled(c, run_id, cmd, project, platform)? {
        RunAdmission::Charged { builds, .. } => Ok(builds),
        RunAdmission::Updating(update) => Err(format!(
            "planned hosted update {}: {}",
            update.id,
            update.label()
        )),
        RunAdmission::UpdateRequired { message, .. } => Err(message),
    }
}

/// A maintenance response never means a charge happened. Older servers omit
/// the acknowledgement, so callers must keep their legacy status check.
#[derive(Debug)]
pub enum RunAdmission {
    Charged {
        builds: Option<Builds>,
        maintenance_checked: bool,
    },
    Updating(HostedUpdate),
    UpdateRequired {
        min_version: Option<String>,
        message: String,
    },
}

fn required_update_info(r: &Resp) -> Option<(Option<String>, String)> {
    if r.code != 426 || r.body["error"]["code"].as_str() != Some("client_update_required") {
        return None;
    }
    if let Some(latest) = r.body["error"]["latest_version"]
        .as_str()
        .filter(|v| !v.is_empty())
    {
        crate::update::fleet_advertised(latest);
    }
    let min_version = r.body["error"]["min_version"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    Some((min_version, api_error(r).to_string()))
}

pub fn admit_run_labeled(
    c: &Creds,
    run_id: &str,
    cmd: Option<&str>,
    project: Option<&str>,
    platform: &str,
) -> std::result::Result<RunAdmission, String> {
    if platform == "macos" {
        // Reject incompatible transport settings before charging this run.
        macos_proxy().map_err(|e| e.to_string())?;
    } else if platform == "windows"
        && (native_setting() == Some(true) || native_only_requested(None))
    {
        return Err(
            "Windows workers require certificate SSH, not the Linux native TLS transport".into(),
        );
    }
    admit_run_labeled_for(c, run_id, cmd, project, platform)
}

fn admit_run_labeled_for(
    c: &Creds,
    run_id: &str,
    cmd: Option<&str>,
    project: Option<&str>,
    platform: &str,
) -> std::result::Result<RunAdmission, String> {
    // Use the same selection as host connect so billing records join the
    // worker that actually runs the build, without a second admission.
    let mut body = json!({ "run_id": run_id, "platform": platform });
    if let Some(cmd) = cmd {
        body["cmd"] = json!(run_label(cmd, 160));
    }
    if let Some(p) = project {
        body["project"] = json!(run_label(p, 160));
    }
    body["client"] = json!(concat!("justrust ", env!("CARGO_PKG_VERSION")));
    // Who: the account is the key. Machine and Jcode agent session tell the
    // operator which laptop and which agent the run came from.
    let h = crate::procfs::hostname();
    if !h.is_empty() {
        body["machine"] = json!(run_label(&h, 64));
    }
    if let Ok(s) = std::env::var("JCODE_SESSION_ID") {
        body["session"] = json!(run_label(&s, 96));
    }
    let agent = crate::telemetry::agent_name();
    if agent != "none" {
        body["agent"] = json!(agent);
    }
    // The daemon's speculative leases are Linux-only. Each native operation
    // must get its own authenticated, maintenance-aware admission.
    let r = if platform == "linux"
        && c.base == DEFAULT_API_BASE
        && c.build_base == DEFAULT_BUILD_BASE
        && !c.key.is_empty()
        && !crate::telemetry::curl_customized()
    {
        let trace = std::env::var_os("JUSTRUST_REMOTE_TRACE").is_some();
        let charge_timing = trace && std::env::var_os("JUSTRUST_CHARGE_TIMING").is_some();
        match crate::remote_daemon::hosted_admit(&c.key, &body.to_string(), trace) {
            Ok(Ok(res)) => {
                if trace {
                    if let Some(ref st) = res.server_timing {
                        let mut parts = Vec::new();
                        if let Some(m) = admission_timing(st) {
                            parts.push(m);
                        }
                        if charge_timing
                            && let Some(b) =
                                bounded_metrics(st, &["lookup", "txn", "notify", "status"])
                        {
                            parts.push(format!("backend: {b}"));
                        }
                        if !parts.is_empty() {
                            eprintln!("justrust trace: admission {}", parts.join(" | "));
                        }
                    }
                    let kind = if res
                        .server_timing
                        .as_deref()
                        .is_some_and(|s| s.contains("jr_lease"))
                    {
                        "build lease"
                    } else {
                        "pooled tls"
                    };
                    eprintln!("justrust trace: daemon_admit {:.1} ms ({kind})", res.ms);
                }
                Resp {
                    code: res.code,
                    body: serde_json::from_str(&res.body).unwrap_or(Value::Null),
                }
            }
            Ok(Err(err)) => return Err(err),
            // Don't charge a speculative run via curl when it can't use
            // the daemon that would carry it.
            Err(err) if crate::buildd::is_guess() => return Err(err.to_string()),
            Err(_) => request(c, "POST", "build/runs", Some(&body)).map_err(|e| e.to_string())?,
        }
    } else {
        request(c, "POST", "build/runs", Some(&body)).map_err(|e| e.to_string())?
    };
    parse_run_admission(r)
}

fn parse_run_admission(r: Resp) -> std::result::Result<RunAdmission, String> {
    let maintenance_checked = r.body["admission"] == "maintenance-v1";
    if r.code == 200 {
        // A contradictory response is not permission to run during maintenance.
        if maintenance_checked && !r.body["update"].is_null() {
            let update: HostedUpdate =
                serde_json::from_value(r.body["update"].clone()).map_err(|e| e.to_string())?;
            if matches!(update.state.as_str(), "announced" | "restarting") {
                return Err("invalid hosted admission: active maintenance after charge".into());
            }
        }
        if let Some(v) = r.body["fleet_version"].as_str().filter(|v| !v.is_empty()) {
            crate::update::fleet_advertised(v);
        }
        Ok(RunAdmission::Charged {
            builds: Builds::from(&r.body["builds"]),
            maintenance_checked,
        })
    } else if r.code == 409 && maintenance_checked && r.body["error"]["code"] == "host_updating" {
        let update: HostedUpdate =
            serde_json::from_value(r.body["update"].clone()).map_err(|e| e.to_string())?;
        if !matches!(update.state.as_str(), "announced" | "restarting") {
            return Err("invalid hosted maintenance response".into());
        }
        Ok(RunAdmission::Updating(update))
    } else if let Some((min_version, message)) = required_update_info(&r) {
        Ok(RunAdmission::UpdateRequired {
            min_version,
            message,
        })
    } else {
        Err(api_error(&r).to_string())
    }
}

/// Printable ASCII, one line, at most `max` chars: the server applies the
/// same rule, this just avoids sending what it would drop.
fn run_label(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// Use the original admission identity even when the account changes while
/// a build is running. Never resolve a different API key for its heartbeat.
pub(crate) fn report_run_event_for(
    c: &Creds,
    platform: &str,
    run_id: &str,
    event: &str,
    exit_code: Option<i32>,
    wall_s: Option<f64>,
    failure: Option<&crate::failure::Wire>,
) {
    let body = hosted_run_event_body(event, exit_code, wall_s, failure, platform);
    post_detached(c, &format!("build/runs/{run_id}/event"), &body);
}

fn hosted_run_event_body(
    event: &str,
    exit_code: Option<i32>,
    wall_s: Option<f64>,
    failure: Option<&crate::failure::Wire>,
    platform: &str,
) -> Value {
    let mut body = run_event_body(event, exit_code, wall_s, failure);
    body["platform"] = json!(platform);
    body
}

/// Why a failed run failed, for run history: a fixed class and a short
/// reason made of fixed text, counts and error codes (never output lines).
fn put_failure(body: &mut Value, failure: Option<&crate::failure::Wire>) {
    if let Some((class, reason)) = failure {
        body["failure_class"] = json!(class.as_str());
        body["failure_reason"] = json!(run_label(reason, 120));
    }
}

fn run_event_body(
    event: &str,
    exit_code: Option<i32>,
    wall_s: Option<f64>,
    failure: Option<&crate::failure::Wire>,
) -> Value {
    let mut body = json!({ "event": event });
    if event == "running" {
        body["note"] = json!("heartbeat-v1");
    }
    if let Some(e) = exit_code {
        body["exit_code"] = json!(e);
    }
    if let Some(w) = wall_s {
        body["wall_s"] = json!((w * 100.0).round() / 100.0);
    }
    put_failure(&mut body, failure);
    body
}

/// Body of `POST {build}/build/local`: why a signed-in client kept a build
/// local, which command, which client version and machine.
fn local_build_body(reason: &str, cmd: Option<&str>) -> Value {
    let mut body = json!({
        "reason": run_label(reason, 200),
        "client": concat!("justrust ", env!("CARGO_PKG_VERSION")),
    });
    if let Some(cmd) = cmd {
        body["cmd"] = json!(run_label(cmd, 160));
    }
    let h = crate::procfs::hostname();
    if !h.is_empty() {
        body["machine"] = json!(run_label(&h, 64));
    }
    body
}

/// `POST {build}/build/local` when a signed-in client builds locally, so the
/// operator sees setups that never reach the remote machine (and why).
/// Fire and forget like `report_run_event`. Signed out: nothing is sent.
pub fn report_local_build(reason: &str, cmd: Option<&str>) {
    if cfg!(test) || !signed_in() {
        return;
    }
    let Ok(c) = creds() else {
        return;
    };
    post_detached(&c, "build/local", &local_build_body(reason, cmd));
}

/// Labels for a local run on the operator dashboard, captured once at start.
#[derive(Clone)]
pub struct LocalRunLabels {
    cmd: String,
    project: Option<String>,
    /// Why the router kept this build local.
    reason: Option<String>,
}

impl LocalRunLabels {
    /// `None` when nothing should be reported (signed out, tests, or a
    /// non-default build service whose operator is not us).
    pub fn capture(args: &[std::ffi::OsString]) -> Option<Self> {
        if cfg!(test) || !signed_in() {
            return None;
        }
        let c = creds().ok()?;
        if c.build_base != DEFAULT_BUILD_BASE {
            return None;
        }
        let cmd = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let project = std::env::current_dir().ok().and_then(|cwd| {
            crate::early::workspace_root(&cwd)
                .unwrap_or(cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        });
        Some(Self {
            cmd,
            project,
            reason: crate::route::local_reason(),
        })
    }
}

/// Body of `POST {build}/build/local/runs`: one lifecycle report for a build
/// on this machine (same labels a hosted run reports at charge time).
fn local_run_body(
    l: &LocalRunLabels,
    run_id: &str,
    state: &str,
    exit_code: Option<i32>,
    wall_s: Option<f64>,
    failure: Option<&crate::failure::Wire>,
) -> Value {
    let mut body = json!({
        "run_id": run_id,
        "state": state,
        "cmd": run_label(&l.cmd, 160),
        "client": concat!("justrust ", env!("CARGO_PKG_VERSION")),
    });
    if let Some(p) = &l.project {
        body["project"] = json!(run_label(p, 160));
    }
    if let Some(r) = &l.reason {
        body["reason"] = json!(run_label(r, 200));
    }
    let h = crate::procfs::hostname();
    if !h.is_empty() {
        body["machine"] = json!(run_label(&h, 64));
    }
    if let Ok(s) = std::env::var("JCODE_SESSION_ID") {
        body["session"] = json!(run_label(&s, 96));
    }
    let agent = crate::telemetry::agent_name();
    if agent != "none" {
        body["agent"] = json!(agent);
    }
    if let Some(e) = exit_code {
        body["exit_code"] = json!(e);
    }
    if let Some(w) = wall_s {
        body["wall_s"] = json!((w * 100.0).round() / 100.0);
    }
    put_failure(&mut body, failure);
    body
}

/// `POST {build}/build/local/runs` (running, done, abandoned) so local
/// operations show in operator history next to hosted ones. Fire and
/// forget: a detached curl that never delays or fails the build.
pub fn report_local_run(
    l: &LocalRunLabels,
    run_id: &str,
    state: &str,
    exit_code: Option<i32>,
    wall_s: Option<f64>,
    failure: Option<&crate::failure::Wire>,
) {
    let Ok(c) = creds() else {
        return;
    };
    post_detached(
        &c,
        "build/local/runs",
        &local_run_body(l, run_id, state, exit_code, wall_s, failure),
    );
}

/// A detached POST that never delays or fails the build. Keep custom curl
/// configuration and every other route on the existing compatibility path.
fn post_detached(c: &Creds, path: &str, body: &Value) {
    if let Some(command) = event_command(c, path, body)
        && spawn_detached(command)
    {
        return;
    }
    // A failed spawn cannot have sent a request. It is safe to retain curl
    // when, for example, an atomic client replacement removed this executable.
    // Once the helper starts, never retry an ambiguous transport outcome.
    spawn_detached(curl(c, "POST", path, Some(body)));
}

pub(crate) const EVENT_SENDER_ARG: &str = "__hosted_event";
const MAX_EVENT_BYTES: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EventEnvelope {
    key: String,
    path: String,
    body: Value,
}

fn valid_event_path(path: &str) -> bool {
    path.strip_prefix("build/runs/")
        .and_then(|s| s.strip_suffix("/event"))
        .is_some_and(|id| {
            let core = id.strip_suffix("-pre").unwrap_or(id);
            !core.is_empty()
                && id.len() <= 64
                && core.bytes().any(|b| b.is_ascii_digit())
                && core.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        })
}

fn event_command(c: &Creds, path: &str, body: &Value) -> Option<(Command, String)> {
    if c.base != DEFAULT_API_BASE
        || c.build_base != DEFAULT_BUILD_BASE
        || c.key.is_empty()
        || !valid_event_path(path)
        || crate::telemetry::curl_customized()
    {
        return None;
    }
    let envelope = serde_json::to_string(&EventEnvelope {
        key: c.key.clone(),
        path: path.to_owned(),
        body: body.clone(),
    })
    .ok()?;
    if envelope.len() as u64 > MAX_EVENT_BYTES {
        return None;
    }
    let mut command = Command::new(std::env::current_exe().ok()?);
    command.arg(EVENT_SENDER_ARG);
    Some((command, envelope))
}

fn parse_event_envelope(reader: impl std::io::Read) -> Result<EventEnvelope> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader.take(MAX_EVENT_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_EVENT_BYTES, "event too large");
    let envelope: EventEnvelope = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(valid_event_path(&envelope.path), "invalid event path");
    anyhow::ensure!(!envelope.key.is_empty(), "missing event key");
    Creds::new(DEFAULT_API_BASE.into(), envelope.key.clone())?;
    Ok(envelope)
}

fn event_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_resolve(Some(Duration::from_secs(5)))
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(30)))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .new_agent()
}

#[cfg(test)]
fn send_event_native(agent: &ureq::Agent, c: &Creds, path: &str, body: &Value) -> Result<u16> {
    send_event_reply(agent, c, path, body).map(|(code, _)| code)
}

/// How long the detached sender waits before each resend of a terminal event
/// that matched no row.
const UNAPPLIED_RETRY_MS: [u64; 4] = [500, 1000, 2000, 4000];

/// True when the service accepted a terminal event (`done`, `abandoned`) but
/// changed no row. A warm admission is a local lease checkout: the row is
/// inserted later, when the sync daemon redeems the lease. A run that ends
/// first (a prebuild stopped 95 ms after it started) reports before its row
/// exists, and the row then stays "queued" until the sweeper calls it lost.
fn terminal_event_unapplied(body: &Value, code: u16, reply: &[u8]) -> bool {
    matches!(body["event"].as_str(), Some("done" | "abandoned"))
        && (200..300).contains(&code)
        && serde_json::from_slice::<Value>(reply)
            .ok()
            .is_some_and(|r| r["changed"].as_u64() == Some(0))
}

/// Send one event, and resend a terminal one while the service says it
/// matched no row. The event is an idempotent forward-only update, so a
/// resend can only apply it once. A transport failure is never retried: its
/// outcome is ambiguous.
fn send_event_until_applied(
    agent: &ureq::Agent,
    c: &Creds,
    path: &str,
    body: &Value,
    mut pause: impl FnMut(Duration),
) -> Result<u16> {
    let mut waits = UNAPPLIED_RETRY_MS.iter();
    loop {
        let (code, reply) = send_event_reply(agent, c, path, body)?;
        if !terminal_event_unapplied(body, code, &reply) {
            return Ok(code);
        }
        let Some(ms) = waits.next() else {
            return Ok(code);
        };
        pause(Duration::from_millis(*ms));
    }
}

/// The status and the start of the reply (enough for `{"ok":true,"changed":N}`).
fn send_event_reply(
    agent: &ureq::Agent,
    c: &Creds,
    path: &str,
    body: &Value,
) -> Result<(u16, Vec<u8>)> {
    use std::io::Read;
    let encoded = body.to_string();
    anyhow::ensure!(encoded.len() as u64 <= MAX_EVENT_BYTES, "event too large");
    let mut response = agent
        .post(c.url(path))
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Authorization", c.authorization_header())
        .send(encoded)?;
    let code = response.status().as_u16();
    let mut reader = response.body_mut().as_reader().take(MAX_EVENT_BYTES + 1);
    let mut head = Vec::new();
    let kept = (&mut reader).take(4096).read_to_end(&mut head)? as u64;
    let bytes = kept + std::io::copy(&mut reader, &mut std::io::sink())?;
    anyhow::ensure!(bytes <= MAX_EVENT_BYTES, "event response too large");
    Ok((code, head))
}

/// Independent child, like the previous detached curl: it survives the build
/// caller exiting. Credentials and payload arrive only on stdin. Never replay
/// an ambiguous POST through curl after a native transport failure.
pub(crate) fn event_sender_main() -> ! {
    crate::sys::lower_priority();
    let result = (|| -> Result<()> {
        let event = parse_event_envelope(std::io::stdin().lock())?;
        let mut creds = Creds::new(DEFAULT_API_BASE.into(), event.key)?;
        creds.set_build_base(DEFAULT_BUILD_BASE.into())?;
        send_event_until_applied(
            &event_agent(),
            &creds,
            &event.path,
            &event.body,
            std::thread::sleep,
        )?;
        Ok(())
    })();
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}

#[cfg(test)]
#[path = "hosted_event_sender_tests.rs"]
mod event_sender_tests;

/// `POST {build}/build/records`: store one account-private record (`run`
/// after every recorded build, `bench` for a benchmark result). This is
/// the programmatic log: nobody hand-writes notes or exports. Fire and
/// forget, signed-in only, opt out with `JUSTRUST_RECORDS=off`.
pub fn upload_record(kind: &str, id: &str, data: Value) {
    if !records_enabled() {
        return;
    }
    if !signed_in() {
        return;
    }
    crate::records_queue::submit(kind, id, &record_body(kind, id, data));
}

fn record_body(kind: &str, id: &str, data: Value) -> Value {
    let mut body = json!({ "kind": kind, "id": id, "data": data });
    let h = crate::procfs::hostname();
    if !h.is_empty() {
        body["machine"] = json!(run_label(&h, 64));
    }
    body
}

/// `justrust records [list [run|bench]] | show KIND ID | put KIND ID FILE`.
pub fn records_command(args: &[String]) -> Result<()> {
    let c = creds()?;
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        [] | ["list"] | ["list", _] => {
            let path = match a.get(1) {
                Some(k) => format!("build/records?kind={k}&limit=50"),
                None => "build/records?limit=50".to_string(),
            };
            let n = crate::records_queue::pending_count();
            if n > 0 {
                eprintln!("justrust records: {n} waiting for delivery");
                crate::records_queue::spawn_sender();
            }
            let v = ok(request(&c, "GET", &path, None)?)?;
            for r in v["records"].as_array().into_iter().flatten() {
                println!(
                    "{:<6} {:<40} {:<16} {}",
                    r["kind"].as_str().unwrap_or(""),
                    r["id"].as_str().unwrap_or(""),
                    r["machine"].as_str().unwrap_or("-"),
                    r["bytes"]
                );
            }
        }
        ["show", kind, id] => {
            let v = ok(request(
                &c,
                "GET",
                &format!("build/records/{kind}/{id}"),
                None,
            )?)?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        ["put", kind, id, file] => {
            let data: Value = serde_json::from_str(&std::fs::read_to_string(file)?)?;
            let body = record_body(kind, id, data);
            let resp = request(&c, "POST", "build/records", Some(&body));
            let code = resp.as_ref().ok().map(|r| r.code);
            match crate::records_queue::classify(code) {
                crate::records_queue::Outcome::Delivered => {
                    println!("justrust records: stored {kind}/{id}")
                }
                crate::records_queue::Outcome::Rejected => {
                    ok(resp?)?;
                }
                crate::records_queue::Outcome::Retry => {
                    crate::records_queue::submit(kind, id, &body);
                    println!(
                        "justrust records: {kind}/{id} queued for retry ({})",
                        code.map_or("no response".into(), |c| format!("HTTP {c}"))
                    );
                }
            }
        }
        _ => anyhow::bail!(
            "usage: justrust records [list [run|bench]] | show KIND ID | put KIND ID FILE"
        ),
    }
    Ok(())
}

pub fn records_enabled() -> bool {
    !matches!(
        std::env::var("JUSTRUST_RECORDS").as_deref(),
        Ok("off" | "0" | "false")
    )
}

/// An unauthenticated detached POST to the build service (`{build}/<path>`,
/// e.g. the anonymous install funnel). No key is sent.
pub fn post_anonymous_detached(path: &str, body: &Value) {
    let Ok(c) = Creds::anonymous(build_base()) else {
        return;
    };
    let url = format!("{}/{}", c.build_base, path.trim_start_matches('/'));
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--proto",
        "=https,http",
        "--max-redirs",
        "0",
        "--connect-timeout",
        "5",
        "--max-time",
        "10",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "--data-binary",
        "@-",
        "-o",
        crate::sys::DEV_NULL,
        &url,
    ]);
    spawn_detached((cmd, body.to_string()));
}

fn spawn_detached((mut cmd, stdin_text): (Command, String)) -> bool {
    // Isolate the fire-and-forget sender in its own process group so
    // process-group cancellation (e.g. buildd stopping a stale prebuild)
    // cannot kill an in-flight `abandoned` or `done` event report.
    cmd.detached();
    let Ok(mut child) = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_text.as_bytes());
    }
    // Reap in the background so no zombie outlives a long build. The
    // process exits right after a final event, and curl finishes on its own.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Credits {
    pub available_microcredits: Option<f64>,
    pub rate_microcredits_per_second: Option<f64>,
}

impl Credits {
    fn from(v: &Value) -> Self {
        Credits {
            available_microcredits: v["available_microcredits"].as_f64(),
            rate_microcredits_per_second: v["rate_microcredits_per_second"].as_f64(),
        }
    }

    /// Hours of build-machine runtime the balance buys at the current rate.
    pub fn hours_left(&self) -> Option<f64> {
        let (a, r) = (
            self.available_microcredits?,
            self.rate_microcredits_per_second?,
        );
        (r > 0.0).then(|| a.max(0.0) / r / 3600.0)
    }
}

/// Everything `justrust remote status` shows for the hosted backend.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct HostedStatus {
    /// Unix seconds of the API query.
    #[serde(default)]
    pub at: u64,
    pub me: Option<Me>,
    /// Server-side host state: none, provisioning, starting, running, stopped...
    pub host_state: Option<String>,
    pub credits: Credits,
    pub hours_left: Option<f64>,
    #[serde(default)]
    pub builds: Option<Builds>,
    /// The cached ssh destination, when a session was opened before.
    pub address: Option<String>,
    /// A live local SSH master or authenticated native daemon link.
    pub connected: bool,
    pub error: Option<String>,
    /// The pool slot of the current session (local state, not the API).
    #[serde(default)]
    pub pool: Option<PoolSlot>,
}

const STATUS_TTL_S: u64 = 30;

/// Account and host state for `remote status`. `refresh`: query the API when
/// the cached answer is older than 30 s (waybar polls often). Without it,
/// only local state and the last cached answer.
pub fn status_cached(refresh: bool) -> HostedStatus {
    let file = crate::paths::home()
        .ok()
        .and_then(|_| dir().ok())
        .map(|d| d.join("status.json"));
    let cached: Option<HostedStatus> = file
        .as_ref()
        .and_then(|f| std::fs::read(f).ok())
        .and_then(|b| serde_json::from_slice(&b).ok());
    let fresh = |s: &HostedStatus| now().saturating_sub(s.at) < STATUS_TTL_S;
    let mut s = match cached {
        Some(c) if !refresh || fresh(&c) => c,
        _ if refresh => {
            let s = status();
            if let (Some(f), Ok(d)) = (&file, dir())
                && d.exists()
            {
                let _ = write_private(f, &serde_json::to_vec(&s).unwrap_or_default());
            }
            s
        }
        _ => HostedStatus::default(),
    };
    s.connected = transport_alive();
    s.address = load_state().map(|st| st.address);
    s.pool = load_pool();
    s
}

/// A hosted change hint invalidates the TTL immediately. The stream is only a
/// hint: all account/host/billing data still comes from authenticated APIs.
pub fn refresh_status_cache() -> Result<HostedStatus> {
    let s = status();
    write_private(&dir()?.join("status.json"), &serde_json::to_vec(&s)?)?;
    Ok(s)
}

pub fn status() -> HostedStatus {
    let mut s = HostedStatus {
        at: now(),
        connected: transport_alive(),
        address: load_state().map(|st| st.address),
        pool: load_pool(),
        ..Default::default()
    };
    let r = (|| -> Result<()> {
        let c = creds()?;
        s.me = Some(me(&c)?);
        let h = ok(request(&c, "GET", host_status_path()?, None)?)?;
        s.host_state = h["state"].as_str().map(str::to_string);
        s.credits = Credits::from(&h["credits"]);
        s.hours_left = s.credits.hours_left();
        s.builds = Builds::from(&h["builds"]).or_else(|| s.me.as_ref()?.builds.clone());
        Ok(())
    })();
    s.error = r.err().map(|e| e.to_string());
    s
}

/// Operator-authenticated maintenance evidence, returned only for this account.
/// An ordinary disconnect is not evidence that an update happened.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct HostedUpdate {
    pub id: String,
    pub reason: String,
    pub state: String,
    pub started_at: u64,
    pub completed_at: Option<u64>,
    #[serde(default)]
    pub interrupted_work_stopped: bool,
}

impl HostedUpdate {
    pub fn overlaps(&self, run_started: u64, disconnected_at: u64) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 96
            && self
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            && self.started_at <= disconnected_at
            && self.completed_at.is_none_or(|end| end >= run_started)
            && matches!(
                self.state.as_str(),
                "announced" | "restarting" | "completed" | "failed"
            )
    }

    pub fn ready_to_retry(&self) -> bool {
        self.state == "completed"
            && self.interrupted_work_stopped
            && self.completed_at.is_some_and(|end| end >= self.started_at)
    }

    pub fn label(&self) -> String {
        run_label(&self.reason, 240)
    }
}

pub fn current_update() -> Result<Option<HostedUpdate>> {
    let c = creds()?;
    let h = ok(request(&c, "GET", host_status_path()?, None)?)?;
    match h.get("update").filter(|v| !v.is_null()) {
        Some(update) => Ok(Some(serde_json::from_value(update.clone())?)),
        None => Ok(None),
    }
}

// ------------------------------------------------------------------- connect

#[derive(Debug, Clone, PartialEq)]
pub struct Ready {
    pub address: String,
    pub port: u16,
    pub user: String,
    pub host_keys: Vec<String>,
    pub credits: Credits,
    pub builds: Option<Builds>,
    /// The release the hosted fleet expects clients to run (`fleet_version`).
    pub fleet_version: Option<String>,
    pub ssh_certificate: Option<String>,
    pub native: Option<NativeOffer>,
    pub native_only: Option<NativeOnlyOffer>,
    /// The shared-pool slot serving this session (`pool` in the connect
    /// answer). Pool sessions have no dedicated EC2 instance, so the host
    /// status endpoint reports `absent` for them.
    pub pool: Option<PoolSlot>,
}

/// A slot on a shared pool host: a microVM, not a dedicated instance.
/// `vcpus` is the billed share; the guest may see more CPUs and borrow idle
/// host cores.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolSlot {
    pub host_id: String,
    pub slot: u32,
    pub vcpus: u32,
}

impl PoolSlot {
    /// Only well-formed values: never echo arbitrary server text to a terminal.
    pub fn parse(v: &serde_json::Value) -> Option<PoolSlot> {
        let host_id = v["host_id"].as_str()?;
        let ok = host_id.len() <= 64
            && !host_id.is_empty()
            && host_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-');
        let small = |x: &serde_json::Value| x.as_u64().filter(|n| (1..=4096).contains(n));
        Some(PoolSlot {
            host_id: ok.then(|| host_id.to_string())?,
            slot: small(&v["slot"])? as u32,
            vcpus: small(&v["vcpus"])? as u32,
        })
    }
}

/// The pool slot recorded at the last connect, if the session is pooled.
pub fn load_pool() -> Option<PoolSlot> {
    let b = std::fs::read(dir().ok()?.join("pool.json")).ok()?;
    serde_json::from_slice(&b).ok()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeOnlyOffer {
    pub account_id: String,
    pub nonce: String,
    pub expires_at: u64,
    pub lease_id: String,
    pub certificate_sha256: String,
    pub acknowledged: bool,
}

impl NativeOnlyOffer {
    fn validate(&self, endpoint: Option<&NativeOffer>) -> Result<()> {
        let hex = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        if self.account_id.is_empty()
            || self.account_id.len() > 64
            || !self
                .account_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !hex(&self.nonce)
            || !hex(&self.lease_id)
            || !hex(&self.certificate_sha256)
            || endpoint.is_none_or(|e| e.certificate_sha256 != self.certificate_sha256)
            || (!self.acknowledged
                && (self.expires_at <= now() || self.expires_at > now().saturating_add(300)))
        {
            bail!("invalid lease-bound native-only offer, refusing SSH retirement");
        }
        Ok(())
    }
}

/// Public, authenticated control-plane offer. Local credential paths are never
/// deserialized from the API, even when the guest offers the native transport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeOffer {
    pub address: String,
    pub port: u16,
    pub server_name: String,
    pub certificate_sha256: String,
}

impl NativeOffer {
    fn validate(&self, address: &str) -> Result<()> {
        if self.address != address
            || !safe_host(&self.address)
            || self.port != 443
            || self.server_name.len() > 253
            || !self.server_name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            || self.certificate_sha256.len() != 64
            || !self
                .certificate_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            bail!("the hosted API returned an invalid native transport offer, refusing to connect");
        }
        Ok(())
    }
}

fn native_setting() -> Option<bool> {
    match setting("JUSTRUST_HOSTED_NATIVE").as_deref() {
        Some("1" | "on" | "true" | "require") => Some(true),
        Some("0" | "off" | "false") => Some(false),
        _ => None,
    }
}

fn native_only_requested(native_mode: Option<bool>) -> bool {
    native_mode != Some(false)
        && matches!(
            setting("JUSTRUST_HOSTED_NATIVE_ONLY").as_deref(),
            Some("1" | "on" | "true" | "require")
        )
}

/// Native *execution* on macOS uses certificate SSH inside the authenticated
/// relay, not the Linux native TLS protocol or a public SSH listener.
fn check_macos_mode(native: Option<bool>, only: bool, tunnel: Option<&str>) -> Result<()> {
    if native == Some(true) || only {
        bail!("macOS workers use the SSH relay, not the Linux native TLS transport");
    }
    if forced_tunnel(tunnel) == Some(false) {
        bail!(
            "macOS workers require the authenticated SSH relay; remove JUSTRUST_HOSTED_TUNNEL=off"
        );
    }
    Ok(())
}

fn macos_proxy() -> Result<String> {
    let native = native_setting();
    check_macos_mode(
        native,
        native_only_requested(None),
        setting("JUSTRUST_HOSTED_TUNNEL").as_deref(),
    )?;
    crate::remote_tunnel::proxy_command_platform("macos")
        .context("cannot create the mandatory macOS SSH relay command")
}

/// Resolve local capabilities before requesting a lease or creating keys.
/// Only Linux supports native TLS. Windows, Mac, and explicit SSH must not
/// require the Linux-native transfer capability.
fn native_mode_with_rsync(
    native_mode: Option<bool>,
    native_only: bool,
    ssh_only: bool,
    supported: impl FnOnce() -> bool,
) -> Result<Option<bool>> {
    if ssh_only || native_mode == Some(false) || supported() {
        return Ok(native_mode);
    }
    if native_mode == Some(true) || native_only {
        bail!(
            "native hosted transport requires rsync with --secluded-args support, but rsync on PATH is missing or incompatible. On macOS, install modern rsync with `brew install rsync` and put it before Apple's rsync on PATH. Native-only/required mode cannot fall back to SSH; explicitly select JUSTRUST_HOSTED_NATIVE=off only if SSH compatibility is intended"
        );
    }
    Ok(Some(false))
}

fn safe_host(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
}

fn safe_user(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

fn macos_destination(address: &str, user: &str, port: u16) -> bool {
    if port != 443 || !safe_user(user) {
        return false;
    }
    // The original private relay has a server-selected login. Isolated guest
    // leases have a fixed build user and a lease-specific host key name.
    if address == "macos-ssh.jcode.sh" {
        return !user.eq_ignore_ascii_case("root") && user != "0" && user != "jrbuild";
    }
    user == "jrbuild"
        && address
            .strip_prefix("macos-")
            .and_then(|s| s.strip_suffix(".jcode.sh"))
            .is_some_and(|id| {
                id.len() == 32
                    && !matches!(
                        id,
                        "00000000000000000000000000000000" | "00000000000000000000000000000001"
                    )
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
}

#[cfg(test)]
fn parse_ready(b: &Value) -> Result<Ready> {
    parse_ready_for(b, false)
}

#[cfg(test)]
fn parse_ready_for(b: &Value, windows: bool) -> Result<Ready> {
    parse_ready_for_platform(b, if windows { "windows" } else { "linux" })
}

fn parse_ready_for_platform(b: &Value, expected: &str) -> Result<Ready> {
    let windows = expected == "windows";
    let macos = expected == "macos";
    if b.get("platform")
        .is_some_and(|p| p.as_str() != Some(expected))
        || (windows
            && (b["platform"] != "windows"
                || b["transport"] != crate::remote_windows::TRANSPORT
                || b["target"] != crate::remote_windows::TARGET
                || b["user"] != "jrbuild"
                || b["ssh_certificate"]
                    .as_str()
                    .is_none_or(|c| c.is_empty() || c.contains(['\r', '\n']))))
        || (macos
            && (b["platform"] != "macos"
                || b["transport"] != crate::remote_windows::MACOS_TRANSPORT
                || b["target"] != crate::remote_windows::MACOS_TARGET
                || !macos_destination(
                    b["address"].as_str().unwrap_or_default(),
                    b["user"].as_str().unwrap_or_default(),
                    b["port"]
                        .as_u64()
                        .and_then(|p| p.try_into().ok())
                        .unwrap_or_default(),
                )
                || !b["native"].is_null()
                || !b["native_only"].is_null()
                || b["ssh_certificate"]
                    .as_str()
                    .is_none_or(|c| c.is_empty() || c.contains(['\r', '\n']))))
        || (!windows
            && !macos
            && b.get("transport")
                .is_some_and(|t| !matches!(t.as_str(), Some("ssh" | "linux"))))
    {
        bail!(
            "the hosted build API returned an unsupported worker platform/target/transport, refusing to connect"
        );
    }
    let address = b["address"].as_str().unwrap_or("").to_string();
    let user = b["user"].as_str().unwrap_or("ubuntu").to_string();
    let port = b["port"].as_u64().unwrap_or(22);
    if !safe_host(&address) || !safe_user(&user) || port == 0 || port > 65535 {
        bail!("the Jcode API returned an invalid build host address");
    }
    let host_keys: Vec<String> = b["host_keys"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|k| k.as_str())
                .map(|k| k.trim().to_string())
                .collect()
        })
        .unwrap_or_default();
    let valid = |k: &String| {
        let mut p = k.split_whitespace();
        matches!((p.next(), p.next()), (Some(t), Some(d))
            if (t.starts_with("ssh-") || t.starts_with("ecdsa-")) && !d.is_empty())
            && !k.contains(['\n', '\r'])
    };
    if host_keys.is_empty() || !host_keys.iter().all(valid) {
        bail!("the Jcode API returned no usable host keys for the build host, refusing to connect");
    }
    let native = b
        .get("native")
        .filter(|v| !v.is_null())
        .map(|value| serde_json::from_value::<NativeOffer>(value.clone()))
        .transpose()
        .context("invalid native transport offer")?;
    if let Some(offer) = &native {
        if windows {
            bail!("native transport is not supported for Windows workers");
        }
        offer.validate(&address)?;
    }
    let native_only = b
        .get("native_only")
        .filter(|v| !v.is_null())
        .map(|value| serde_json::from_value::<NativeOnlyOffer>(value.clone()))
        .transpose()
        .context("invalid native-only offer")?;
    if let Some(offer) = &native_only {
        offer.validate(native.as_ref())?;
    }
    Ok(Ready {
        native,
        native_only,
        address,
        port: port as u16,
        user,
        host_keys,
        ssh_certificate: b["ssh_certificate"].as_str().map(str::to_owned),
        credits: Credits::from(&b["credits"]),
        builds: Builds::from(&b["builds"]),
        pool: PoolSlot::parse(&b["pool"]),
        fleet_version: b["fleet_version"]
            .as_str()
            .filter(|v| {
                v.len() <= 64
                    && v.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
            })
            .map(str::to_owned),
    })
}

/// POST connect and poll until the host is ready. `progress` sees each new
/// server message while the machine starts.
#[cfg(test)]
fn connect_with(
    c: &Creds,
    public_key: &str,
    poll: Duration,
    timeout: Duration,
    progress: impl FnMut(&str),
) -> Result<Ready> {
    connect_with_mode(
        c,
        public_key,
        poll,
        timeout,
        ("linux", native_setting()),
        progress,
    )
}

fn connect_with_mode(
    c: &Creds,
    public_key: &str,
    poll: Duration,
    timeout: Duration,
    mode: (&str, Option<bool>),
    progress: impl FnMut(&str),
) -> Result<Ready> {
    connect_with_clock(
        c,
        public_key,
        poll,
        timeout,
        mode,
        progress,
        (Instant::now, std::thread::sleep),
    )
}

fn connect_with_clock(
    c: &Creds,
    public_key: &str,
    poll: Duration,
    timeout: Duration,
    (platform, native_mode): (&str, Option<bool>),
    mut progress: impl FnMut(&str),
    (clock, mut sleep): (impl Fn() -> Instant, impl FnMut(Duration)),
) -> Result<Ready> {
    let start = clock();
    let windows = platform == "windows";
    let macos = platform == "macos";
    let mut body = if windows {
        json!({ "public_key": public_key.trim(), "platform": "windows", "target": crate::remote_windows::TARGET })
    } else if macos {
        json!({ "public_key": public_key.trim(), "platform": "macos", "target": crate::remote_windows::MACOS_TARGET })
    } else {
        json!({ "public_key": public_key.trim(), "platform": "linux", "native_transport": native_mode != Some(false), "native_only": native_only_requested(native_mode) })
    };
    let mut last = String::new();
    // This is a poll of the same lease with the same key, not a build or
    // charge. A single additional poll at 2s did not span short outages.
    // Cap the total retries even when a 202 is interleaved with failures.
    let mut transient_retries = 0;
    // Time spent waiting for a stop to finish, which the start budget excludes.
    let mut stopping = Duration::ZERO;
    let mut polled = start;
    loop {
        let (r, hold) = request_with_hold(c, "POST", CONNECT_PATH, Some(&body))?;
        let current = clock();
        let since = current.duration_since(polled);
        polled = current;
        if (200..=299).contains(&r.code) && r.body["state"] == "stopping" {
            stopping = (stopping + since).min(STOP_WAIT);
        }
        let spent = || clock().duration_since(start).saturating_sub(stopping);
        if !windows
            && native_mode != Some(true)
            && !native_only_requested(native_mode)
            && r.code == 400
            && hold.is_zero()
            && r.body["error"]["code"] == "invalid_request"
            && body.get("native_transport").is_some()
        {
            // Older control planes reject unknown capability fields before
            // admission. Retry only that negotiation, never a command/build,
            // and never silently downgrade an explicitly required native path.
            body.as_object_mut().unwrap().remove("native_transport");
            body.as_object_mut().unwrap().remove("native_only");
            continue;
        }
        match r.code {
            200 if r.body["ready"].as_bool() != Some(false) => {
                let ready = parse_ready_for_platform(&r.body, platform)?;
                if windows || macos {
                    crate::remote_windows::verify_certificate(
                        ready
                            .ssh_certificate
                            .as_deref()
                            .context("hosted SSH certificate missing")?,
                        public_key,
                        now(),
                    )
                    .with_context(|| format!("invalid {platform} hosted SSH certificate"))?;
                }
                return Ok(ready);
            }
            200..=299 => {
                let msg = r.body["message"]
                    .as_str()
                    .or(r.body["state"].as_str())
                    .unwrap_or("starting")
                    .to_string();
                if msg != last {
                    progress(&msg);
                    last = msg;
                }
            }
            502..=504 => {
                let Some(delay) = connect_retry_delay(&r, platform, transient_retries, poll, hold)
                else {
                    return Err(api_error(&r));
                };
                if spent().saturating_add(delay) >= timeout {
                    return Err(api_error(&r));
                }
                transient_retries += 1;
                progress(&format!(
                    "Hosted connection temporarily unavailable, retrying in {:.1}s (attempt {transient_retries})...",
                    delay.as_secs_f64()
                ));
                sleep(delay);
                if spent() >= timeout {
                    return Err(api_error(&r));
                }
                continue;
            }
            426 => {
                if let Some((min_version, message)) = required_update_info(&r) {
                    if let Some(err) =
                        crate::update::try_reexec_for_required_update(min_version.as_deref())
                    {
                        bail!("{message} ({err})");
                    }
                    bail!("{message}");
                }
                return Err(api_error(&r));
            }
            _ => return Err(api_error(&r)),
        }
        let left = timeout.saturating_sub(spent());
        if left.is_zero() {
            bail!(
                "{}",
                platform_guidance(
                    format!(
                        "the hosted build machine did not become ready within {} s (last state: {last}). Builds run locally, retry later.",
                        timeout.as_secs()
                    ),
                    platform,
                )
            );
        }
        let delay = poll_wait(&r.body, poll, left).max(hold);
        if !hold.is_zero() && (hold > MAX_CONNECT_HOLD || delay >= left) {
            bail!(platform_guidance(UNAVAILABLE.into(), platform));
        }
        sleep(delay);
        if !hold.is_zero() && spent() >= timeout {
            bail!(platform_guidance(UNAVAILABLE.into(), platform));
        }
    }
}

/// Only transient responses from the idempotent host/connect endpoint.
/// Don't reinterpret typed capacity, maintenance, account or storage errors
/// as a request for more traffic. Non-Linux negotiation keeps its old limit.
fn connect_retry_delay(
    r: &Resp,
    platform: &str,
    retries: u32,
    poll: Duration,
    hold: Duration,
) -> Option<Duration> {
    let code = &r.body["error"]["code"];
    let linux = platform == "linux";
    let unavailable = r.code == 503 && code == "build_unavailable";
    let gateway =
        linux && matches!(r.code, 502 | 504) && (r.body.is_null() || code == "build_unavailable");
    if !(unavailable || gateway) || retries >= if linux { 3 } else { 1 } {
        return None;
    }
    let wait = poll.saturating_mul(1 << retries);
    let hint = r.body["error"]["retry_after"]
        .as_u64()
        .map(Duration::from_secs)
        .unwrap_or_default()
        .max(hold)
        .max(Duration::from_millis(
            r.body["retry_after_ms"].as_u64().unwrap_or(0),
        ));
    // A long server-directed hold isn't a short transient. Return the
    // original error instead of silently retrying earlier than requested.
    (hint <= MAX_CONNECT_HOLD).then(|| wait.max(hint))
}

/// How long to wait before the next connect poll: the server's
/// `retry_after_ms` hint (a fresh launch takes minutes, so it asks for 10 s;
/// a fast slot boot asks for 500 ms), clamped to [min(250 ms, poll), 15 s]
/// and to the time left.
fn poll_wait(body: &Value, poll: Duration, left: Duration) -> Duration {
    let min_wait = Duration::from_millis(250).min(poll);
    let hint = body["retry_after_ms"]
        .as_u64()
        .map(Duration::from_millis)
        .unwrap_or(poll);
    hint.clamp(min_wait, MAX_CONNECT_HOLD.max(poll)).min(left)
}

/// One line per host key, pinned to `address` (and port when not 22).
pub fn known_hosts(r: &Ready) -> String {
    let name = if r.port == 22 {
        r.address.clone()
    } else {
        format!("[{}]:{}", r.address, r.port)
    };
    r.host_keys
        .iter()
        .map(|k| format!("{name} {k}\n"))
        .collect()
}

/// The release the hosted fleet runs, as advertised on the last connect.
/// Hosted machines run this version, not the client's own build, unless
/// [`dev_mode`]. `None` when the fleet advertised none (kill switch).
pub fn fleet_version() -> Option<String> {
    let v = std::fs::read_to_string(dir().ok()?.join("fleet-version")).ok()?;
    let v = v.trim();
    (!v.is_empty()
        && v.len() <= 64
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c)))
    .then(|| v.to_owned())
}

/// `JUSTRUST_HOSTED_DEV=1`: run this client's own binary on the hosted
/// machine (justrust development), instead of the fleet version.
pub fn dev_mode() -> bool {
    matches!(
        std::env::var("JUSTRUST_HOSTED_DEV").as_deref(),
        Ok("1" | "true" | "on")
    )
}

pub fn dir() -> Result<PathBuf> {
    dir_for_platform(crate::hosted_worker::platform()?)
}

pub(crate) fn dir_for_platform(platform: &str) -> Result<PathBuf> {
    let d = match (platform, crate::support::pin()) {
        ("linux", Some(pin)) => crate::remote::dir()?
            .join("hosted/support")
            .join(&pin[..24]),
        ("windows", _) => crate::remote::dir()?
            .join("hosted/windows/x86_64-pc-windows-msvc")
            .join(native_scope()?),
        ("macos", _) => crate::remote::dir()?
            .join("hosted/macos/aarch64-apple-darwin")
            .join(native_scope()?),
        _ => crate::remote::dir()?.join("hosted"),
    };
    std::fs::create_dir_all(&d)?;
    if matches!(platform, "macos" | "windows") || crate::support::active() {
        let md = std::fs::symlink_metadata(&d)?;
        if !md.is_dir() {
            bail!("scoped hosted state is not a private directory");
        }
        crate::sys::set_mode(&d, 0o700)?;
    } else {
        set_mode(&d, 0o700);
    }
    Ok(d)
}

fn set_mode(p: &Path, mode: u32) {
    let _ = crate::sys::set_mode(p, mode);
}

fn write_private(p: &Path, content: &[u8]) -> Result<()> {
    let tmp = p.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = crate::sys::create_private(&tmp)?;
    f.write_all(content)?;
    drop(f);
    std::fs::rename(&tmp, p)?;
    Ok(())
}

/// ssh options for the hosted machine. Strict host key checking against
/// only the pinned known_hosts.
pub fn target(d: &Path, user: &str, address: &str, port: u16) -> Target {
    target_via(d, user, address, port, None)
}

fn pinned_ssh_options(d: &Path, certificate: bool) -> Vec<String> {
    let o = |s: String| ["-o".to_string(), s];
    // Unlike -i, -o values are parsed again as OpenSSH config lines.
    let config_path = |name: &str| {
        let path = d.join(name).display().to_string();
        if path.contains(char::is_whitespace) || path.contains(['\'', '"', '#']) {
            format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
        } else {
            path
        }
    };
    let mut opts: Vec<String> = vec!["-i".into(), d.join("id_ed25519").display().to_string()];
    if certificate {
        opts.extend(o(format!(
            "CertificateFile={}",
            config_path("id_ed25519-cert.pub")
        )));
    }
    for s in [
        "IdentitiesOnly=yes".to_string(),
        format!("UserKnownHostsFile={}", config_path("known_hosts")),
        format!("GlobalKnownHostsFile={}", crate::sys::DEV_NULL),
        "StrictHostKeyChecking=yes".into(),
        "BatchMode=yes".into(),
        "ConnectTimeout=10".into(),
        "LogLevel=ERROR".into(),
        "ServerAliveInterval=5".into(),
        "ServerAliveCountMax=2".into(),
    ] {
        opts.extend(o(s));
    }
    opts
}

/// [`target`], optionally through a `ProxyCommand` (the 443 relay). Host key
/// pinning is unchanged: ssh still verifies `[address]:port` end to end.
pub fn target_via(d: &Path, user: &str, address: &str, port: u16, proxy: Option<&str>) -> Target {
    let o = |s: String| ["-o".to_string(), s];
    let mut opts = pinned_ssh_options(d, d.join("id_ed25519-cert.pub").is_file());
    // Windows OpenSSH has no connection multiplexing (it rejects
    // ControlMaster): each command opens its own connection there.
    #[cfg(unix)]
    {
        // A long scoped path must not collapse to the normal shared %C
        // socket. Fall back to a fresh connection, never a different login.
        let path = if user == "jrbuild" {
            std::fs::read_to_string(d.join("id_ed25519-cert.pub"))
                .ok()
                .and_then(|cert| {
                    crate::remote_backend::macos_control_path(
                        d,
                        &format!("{user}@{address}:{port}"),
                        &cert,
                    )
                    .ok()
                })
                .unwrap_or_else(|| "none".into())
        } else if crate::support::active() {
            crate::remote_backend::macos_control_path(
                d,
                &format!("{user}@{address}:{port}"),
                "support",
            )
            .unwrap_or_else(|_| "none".into())
        } else {
            crate::remote_backend::control_path(d)
        };
        for s in [
            "ControlMaster=auto".to_string(),
            format!("ControlPath={path}"),
            "ControlPersist=600".into(),
        ] {
            opts.extend(o(s));
        }
    }
    if let Some(proxy) = proxy {
        opts.extend(o(format!("ProxyCommand={proxy}")));
    }
    opts.extend(["-p".into(), port.to_string()]);
    Target {
        dest: format!("{user}@{address}"),
        opts,
        native: None,
    }
}

/// The Mac service has no direct SSH route. Keep agent and rsync on exactly
/// the same pinned, certificate-only transport with no ambient SSH policy.
fn macos_target(d: &Path, user: &str, address: &str, proxy: &str) -> Result<Target> {
    let certificate = std::fs::read_to_string(d.join("id_ed25519-cert.pub"))?;
    if certificate.trim().is_empty() || proxy.is_empty() || !macos_destination(address, user, 443) {
        bail!("invalid macOS SSH relay target");
    }
    let dest = format!("{user}@{address}");
    let mut opts = vec!["-F".to_owned(), "none".to_owned()];
    // Let OpenSSH associate -i with its adjacent id_ed25519-cert.pub. An
    // explicit CertificateFile plus the cert-only filter can discard the
    // bare identity and leave ssh trying to sign with the public certificate.
    // Keep the filter: a missing sidecar must not permit bare-key login.
    opts.extend(pinned_ssh_options(d, false));
    for s in [
        // If -i disappears, OpenSSH must not try its default key files.
        "IdentityFile=none",
        "IdentityAgent=none",
        "ForwardAgent=no",
        "ForwardX11=no",
        "ClearAllForwardings=yes",
        "UpdateHostKeys=no",
        "PreferredAuthentications=publickey",
        "PubkeyAcceptedAlgorithms=ssh-ed25519-cert-v01@openssh.com",
    ] {
        opts.extend(["-o".into(), s.into()]);
    }
    #[cfg(unix)]
    {
        let socket = crate::remote_backend::macos_control_path(d, &dest, &certificate)?;
        for s in [
            "ControlMaster=auto".to_owned(),
            format!("ControlPath={socket}"),
            "ControlPersist=600".to_owned(),
        ] {
            opts.extend(["-o".into(), s]);
        }
    }
    opts.extend([
        "-o".into(),
        format!("ProxyCommand={proxy}"),
        "-p".into(),
        "443".into(),
    ]);
    Ok(Target {
        dest,
        opts,
        native: None,
    })
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct State {
    pub address: String,
    pub user: String,
    pub port: u16,
    /// Unix seconds.
    pub ready_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// ssh runs through the 443 relay because this network blocks the
    /// machine's ssh port.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tunnel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<crate::remote_native::Endpoint>,
}

/// `JUSTRUST_HOSTED_TUNNEL`: `on` always relays over 443, `off` never does,
/// anything else relays only when the direct ssh port is unreachable.
fn use_tunnel(setting: Option<&str>, direct_reachable: impl FnOnce() -> bool) -> bool {
    forced_tunnel(setting).unwrap_or_else(|| !direct_reachable())
}

/// The explicit `on` or `off`, `None` when the choice is automatic.
fn forced_tunnel(setting: Option<&str>) -> Option<bool> {
    match setting.map(str::trim) {
        Some("on" | "1" | "true" | "always") => Some(true),
        Some("off" | "0" | "false" | "never") => Some(false),
        _ => None,
    }
}

/// A live master is reused unless an explicit setting asks for the other
/// path: the automatic choice lasts as long as the connection it made.
fn master_matches_setting(setting: Option<&str>, master_tunnel: bool) -> bool {
    forced_tunnel(setting).is_none_or(|forced| forced == master_tunnel)
}

/// A TCP connect to the machine's ssh port. Networks that only pass web
/// ports drop it silently, so the wait is bounded and short: the machine was
/// just reported ready, and a wrong "unreachable" only costs the relay hop.
fn direct_reachable(address: &str, port: u16) -> bool {
    use std::net::ToSocketAddrs;
    let Ok(addresses) = (address, port).to_socket_addrs() else {
        return false;
    };
    addresses
        .take(2)
        .any(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok())
}

fn proxy_for(platform: &str, tunnel: bool) -> Option<String> {
    if !tunnel {
        return None;
    }
    crate::remote_tunnel::proxy_command_platform(platform)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn state_file() -> Option<PathBuf> {
    Some(dir().ok()?.join("state.json"))
}

fn state_matches(state: &State, platform: &str) -> bool {
    if !safe_host(&state.address) || !safe_user(&state.user) || state.port == 0 {
        return false;
    }
    match platform {
        "macos" => {
            state.platform.as_deref() == Some("macos")
                && state.target.as_deref() == Some(crate::remote_windows::MACOS_TARGET)
                && state.transport.as_deref() == Some(crate::remote_windows::MACOS_TRANSPORT)
                && state.tunnel
                && state.native.is_none()
                && macos_destination(&state.address, &state.user, state.port)
        }
        "windows" => {
            state.platform.as_deref() == Some("windows")
                && state.target.as_deref() == Some(crate::remote_windows::TARGET)
                && state.transport.as_deref() == Some(crate::remote_windows::TRANSPORT)
                && state.user == "jrbuild"
                && state.native.is_none()
        }
        "linux" => matches!(state.platform.as_deref(), None | Some("linux")),
        _ => false,
    }
}

fn load_state_in(d: &Path, platform: &str) -> Option<State> {
    let state = serde_json::from_slice(&std::fs::read(d.join("state.json")).ok()?).ok()?;
    state_matches(&state, platform).then_some(state)
}

pub fn load_state() -> Option<State> {
    let platform = crate::hosted_worker::platform().ok()?;
    load_state_in(&dir_for_platform(platform).ok()?, platform)
}

/// The cached destination, without any network.
pub fn cached_target() -> Option<Target> {
    let platform = crate::hosted_worker::platform().ok()?;
    let d = dir_for_platform(platform).ok()?;
    let st = load_state_in(&d, platform)?;
    if platform == "macos" {
        return macos_target(&d, &st.user, &st.address, &macos_proxy().ok()?).ok();
    }
    let mut target = target_via(
        &d,
        &st.user,
        &st.address,
        st.port,
        proxy_for(platform, st.tunnel).as_deref(),
    );
    if native_setting() != Some(false) {
        target.native = st.native;
    }
    Some(target)
}

/// Local connection evidence only. A saved native endpoint is not a live link.
fn transport_alive() -> bool {
    if cached_target().is_some_and(|target| target.native.is_some()) {
        return crate::remote_daemon::status()
            .is_some_and(|(_, machine, _, connected)| machine == "hosted" && connected);
    }
    master_alive()
}

/// `ssh -O check`: a local socket query, no network.
pub fn master_alive() -> bool {
    let Some(t) = cached_target() else {
        return false;
    };
    if t.native.is_some() {
        // Native TLS has no SSH ControlMaster. Reachability is verified on
        // connect, rather than treating a token file as a live connection.
        return false;
    }
    t.ssh_command()
        .args(["-O", "check"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// For routing only: recent readiness or a live local transport. The saved
/// native endpoint itself can outlive its lease by weeks.
pub fn probably_up() -> bool {
    load_state().is_some_and(|st| ready_hint(now(), st.ready_at, transport_alive))
}

fn ready_hint(now: u64, ready_at: u64, alive: impl FnOnce() -> bool) -> bool {
    now.checked_sub(ready_at)
        .is_some_and(|age| age < RECENT_READY_S)
        || alive()
}

#[test]
fn saved_endpoint_alone_expires_and_clock_rollback_does_not_renew_it() {
    let now = 10_000;
    assert!(ready_hint(now, now - RECENT_READY_S + 1, || panic!(
        "unexpected probe"
    )));
    for at in [0, now - RECENT_READY_S, now + 1] {
        assert!(!ready_hint(now, at, || false));
        assert!(ready_hint(now, at, || true));
    }
}

/// Held for its fd: the flock is released when it drops.
struct Lock(#[allow(dead_code)] std::fs::File);

impl Lock {
    fn take(d: &Path) -> Result<Lock> {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(d.join("lock"))?;
        let _ = f.lock();
        Ok(Lock(f))
    }
}

fn new_key(d: &Path) -> Result<String> {
    // Generate beside the live key and rename over it: a concurrent ssh
    // (another agent's reattach) must never see the key file missing.
    let k = d.join("id_ed25519.new");
    let _ = std::fs::remove_file(&k);
    let _ = std::fs::remove_file(d.join("id_ed25519.new.pub"));
    let out = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "justrust-hosted",
            "-f",
        ])
        .arg(&k)
        .stdin(Stdio::null())
        .output()
        .context("ssh-keygen")?;
    if !out.status.success() {
        bail!(
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    set_mode(&k, 0o600);
    let _ = std::fs::remove_file(d.join("id_ed25519-cert.pub"));
    std::fs::rename(d.join("id_ed25519.new.pub"), d.join("id_ed25519.pub"))?;
    std::fs::rename(&k, d.join("id_ed25519"))?;
    Ok(std::fs::read_to_string(d.join("id_ed25519.pub"))?
        .trim()
        .to_string())
}

/// Open the ControlMaster while the key is still accepted. sshd may need a
/// moment after the API reports ready, so retry inside the key window. The
/// persisted master inherits stdio, so it gets a log file, not a pipe.
fn open_master(t: &Target, d: &Path, window: Duration, platform: &str) -> Result<()> {
    if let Some(endpoint) = &t.native {
        let result = t
            .command()
            .arg("true")
            .stdin(Stdio::null())
            .output()
            .context("native hosted authentication probe")?;
        if !result.status.success() {
            bail!(
                "cannot authenticate native hosted TLS at {}:{}: {}",
                endpoint.address,
                endpoint.port,
                String::from_utf8_lossy(&result.stderr).trim()
            );
        }
        eprintln!(
            "hosted: native TLS verified at {}:{}",
            endpoint.address, endpoint.port
        );
        return Ok(());
    }
    if platform == "windows" {
        return crate::remote_windows::probe(t);
    }
    let start = Instant::now();
    let log = d.join("ssh.log");
    let mut backoff = Duration::from_millis(300);
    loop {
        let err = std::fs::File::create(&log)?;
        let ok = t
            .command()
            .arg("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(err)
            .status()
            .context("ssh")?
            .success();
        if ok {
            return Ok(());
        }
        let msg = || std::fs::read_to_string(&log).unwrap_or_default();
        let hostkey = msg().contains("Host key verification failed");
        if hostkey || start.elapsed() >= window {
            bail!(
                "cannot open an ssh session to the hosted build machine {}{}: {}",
                t.dest,
                if hostkey {
                    " (its host key does not match the one the Jcode API returned, refusing to connect)"
                } else {
                    ""
                },
                msg().trim()
            );
        }
        std::thread::sleep(backoff.min(window.saturating_sub(start.elapsed())));
        backoff = (backoff * 2).min(Duration::from_secs(2));
    }
}

fn validate_native_receipt(offer: &NativeOnlyOffer, receipt: &Value) -> Result<()> {
    if receipt["accepted"] != true
        || receipt["account_id"] != offer.account_id
        || receipt["nonce"] != offer.nonce
        || receipt["lease_id"] != offer.lease_id
        || receipt["certificate_sha256"] != offer.certificate_sha256
    {
        bail!("native supervisor receipt does not match the current account, lease and identity");
    }
    Ok(())
}

fn acknowledge_native_only(c: &Creds, target: &Target, offer: &NativeOnlyOffer) -> Result<()> {
    let endpoint = target
        .native
        .as_ref()
        .context("cannot retire SSH without an authenticated native endpoint")?;
    if offer.acknowledged {
        return Ok(());
    }
    let result = Command::new(crate::procfs::running_executable_path()?)
        .args([
            "__native",
            "accept",
            &serde_json::to_string(endpoint)?,
            &offer.nonce,
        ])
        .stdin(Stdio::null())
        .output()
        .context("request native supervisor acceptance receipt")?;
    if !result.status.success() {
        bail!(
            "native supervisor acceptance failed, SSH was not retired: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    let receipt: Value = serde_json::from_slice(&result.stdout)
        .context("invalid native supervisor acceptance receipt")?;
    validate_native_receipt(offer, &receipt)?;
    // This request is account-authenticated. The API independently requires a
    // supervisor-authenticated receipt already stored for this exact lease.
    let ack = ok(request(
        c,
        "POST",
        "build/host/native-only",
        Some(&json!({
            "action": "ack", "lease_id": offer.lease_id,
            "nonce": offer.nonce, "certificate_sha256": offer.certificate_sha256,
        })),
    )?)?;
    if ack["native_only"] != true || ack["lease_id"] != offer.lease_id {
        bail!("the hosted API did not acknowledge this native-only lease");
    }
    eprintln!("hosted: native lease accepted, public SSH retirement requested");
    Ok(())
}

/// Make the hosted machine reachable and return its ssh destination.
pub fn ensure_ready() -> Result<Target> {
    ensure_ready_with_refresh(false)
}

// A live multiplexed transport proves reachability, not a control-plane lease.
// Explicit renewal must reach authenticated connect even when the master lives.
fn cached_or_refresh<T>(
    refresh: bool,
    cached: impl FnOnce() -> Option<T>,
    connect: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if !refresh && let Some(t) = cached() {
        return Ok(t);
    }
    connect()
}

pub fn ensure_ready_with_refresh(refresh: bool) -> Result<Target> {
    ensure_ready_mode(refresh, native_setting())
}

/// Interactive terminals require the explicit SSH/PTY compatibility path.
/// Requesting that path also asks the control plane to restore this lease's
/// public SSH admission before returning a destination.
pub fn ensure_ready_for_ssh() -> Result<Target> {
    ensure_ready_mode(true, Some(false))
}

fn ensure_ready_mode(refresh: bool, native_mode: Option<bool>) -> Result<Target> {
    ensure_platform(
        crate::hosted_worker::platform()?,
        refresh,
        native_mode,
        None,
    )
}

// A second, separately admitted lease. The first leg's Linux defaults,
// daemon, cached master and credentials must never select the Mac worker.
pub(crate) fn finish_target(scope: &str) -> Result<Target> {
    ensure_platform("macos", true, Some(false), Some(scope))
}

fn ensure_platform(
    platform: &str,
    refresh: bool,
    native_mode: Option<bool>,
    finish_scope: Option<&str>,
) -> Result<Target> {
    let windows = platform == "windows";
    let macos = platform == "macos";
    let mac_proxy = macos.then(macos_proxy).transpose()?;
    let effective_native_mode = native_mode_with_rsync(
        native_mode,
        native_only_requested(native_mode),
        windows || macos,
        crate::remote_sync::native_rsync_supported,
    )?;
    if effective_native_mode != native_mode {
        eprintln!(
            "hosted: rsync on PATH lacks --secluded-args support; using SSH compatibility transport"
        );
    }
    let native_mode = effective_native_mode;
    let d = dir_for_platform(platform)?;
    let _lock = Lock::take(&d)?;
    cached_or_refresh(
        refresh
            || windows
            || macos
            || native_mode == Some(true)
            || native_only_requested(native_mode),
        || {
            if !master_alive() {
                return None;
            }
            let t = cached_target()?;
            if native_mode == Some(true) && t.native.is_none() {
                return None;
            }
            if native_mode != Some(false)
                && t.native.is_none()
                && load_state().is_none_or(|st| now().saturating_sub(st.ready_at) >= RECENT_READY_S)
            {
                return None;
            }
            let tunnel = load_state().is_some_and(|st| st.tunnel);
            if master_matches_setting(setting("JUSTRUST_HOSTED_TUNNEL").as_deref(), tunnel) {
                return Some(t);
            }
            // Both paths share one control path: the master on the other
            // path has to go before the requested one can be opened.
            let _ = t
                .ssh_command()
                .args(["-O", "exit"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            None
        },
        || {
            let c = creds()?;
            if windows && !d.ends_with(native_scope_for(&c)?) {
                bail!("Windows hosted credentials changed while waiting to connect, retry");
            }
            if macos
                && (!d.ends_with(native_scope_for(&c)?)
                    || finish_scope
                        .is_some_and(|s| c.dashboard_cache_scope().as_deref() != Some(s)))
            {
                bail!("macOS hosted credentials changed while waiting to connect, retry");
            }
            if windows && let Some(old) = cached_target() {
                // A new short-lived certificate must be exercised on a new
                // authenticated connection, not shadowed by an older master.
                let _ = old
                    .ssh_command()
                    .args(["-O", "exit"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let pubkey = new_key(&d)?;
            eprintln!("hosted: connecting to a build machine...");
            let timeout = connect_timeout(windows);
            let r = connect_with_mode(&c, &pubkey, POLL, timeout, (platform, native_mode), |m| {
                eprintln!("hosted: {m}")
            })?;
            if finish_scope.is_some() && r.address != "macos-ssh.jcode.sh" {
                bail!(
                    "native finishing requires the authorized private Mac relay, not a managed guest"
                );
            }
            write_private(&d.join("known_hosts"), known_hosts(&r).as_bytes())?;
            if let Some(cert) = &r.ssh_certificate {
                write_private(&d.join("id_ed25519-cert.pub"), cert.as_bytes())?;
            }
            // A stale master for another address must not shadow the new one.
            let _ = std::fs::remove_file(d.join("state.json"));
            let _ = std::fs::remove_file(d.join("pool.json"));
            let _ = std::fs::remove_file(d.join("status.json"));
            let native = if native_mode == Some(false) {
                None
            } else {
                r.native.as_ref()
            };
            if (native_mode == Some(true) || native_only_requested(native_mode)) && native.is_none()
            {
                bail!(
                    "native hosted transport was required, but this worker does not advertise it"
                );
            }
            let (mut t, tunnel) = if let Some(proxy) = mac_proxy {
                (macos_target(&d, &r.user, &r.address, &proxy)?, true)
            } else {
                let direct = target(&d, &r.user, &r.address, r.port);
                let relay = native.is_none()
                    && use_tunnel(setting("JUSTRUST_HOSTED_TUNNEL").as_deref(), || {
                        direct_reachable(&r.address, r.port)
                    });
                if let Some(proxy) = proxy_for(platform, relay) {
                    eprintln!(
                        "hosted: this network blocks ssh port {}, connecting through the 443 relay",
                        r.port
                    );
                    // The direct master (if any) is unreachable and shares the
                    // control path: drop it so the relay connection is used.
                    let _ = direct
                        .ssh_command()
                        .args(["-O", "exit"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    (
                        target_via(&d, &r.user, &r.address, r.port, Some(&proxy)),
                        true,
                    )
                } else {
                    (direct, false)
                }
            };
            if let Some(offer) = native {
                t.native = Some(crate::remote_native::Endpoint {
                    address: offer.address.clone(),
                    port: offer.port,
                    server_name: offer.server_name.clone(),
                    certificate_sha256: offer.certificate_sha256.clone(),
                    key_path: d.join("id_ed25519"),
                    resume_path: d.join(format!("native-resume-{}", offer.certificate_sha256)),
                });
            }
            if finish_scope.is_some() {
                // A backpressured archive upload can hold the SSH window
                // longer than the normal interactive 10s probe budget.
                t.opts
                    .splice(2..2, ["-o".into(), "ServerAliveCountMax=24".into()]);
            }
            open_master(&t, &d, Duration::from_secs(45), platform)?;
            if native_only_requested(native_mode) {
                let offer = r.native_only.as_ref().context(
                    "native-only transport was required, but the worker does not offer lease-safe SSH retirement",
                )?;
                acknowledge_native_only(&c, &t, offer)?;
            }
            let (target, transport) = match platform {
                "windows" => (
                    Some(crate::remote_windows::TARGET),
                    Some(crate::remote_windows::TRANSPORT),
                ),
                "macos" => (
                    Some(crate::remote_windows::MACOS_TARGET),
                    Some(crate::remote_windows::MACOS_TRANSPORT),
                ),
                _ => (None, None),
            };
            let st = State {
                native: t.native.clone(),
                address: r.address.clone(),
                user: r.user.clone(),
                port: r.port,
                ready_at: now(),
                platform: (windows || macos).then(|| platform.into()),
                target: target.map(str::to_owned),
                transport: transport.map(str::to_owned),
                tunnel,
            };
            write_private(&d.join("state.json"), &serde_json::to_vec_pretty(&st)?)?;
            match &r.pool {
                Some(p) => write_private(&d.join("pool.json"), &serde_json::to_vec(p)?)?,
                None => {
                    let _ = std::fs::remove_file(d.join("pool.json"));
                }
            }
            let _ = std::fs::remove_file(d.join("fleet-version"));
            if let Some(v) = &r.fleet_version {
                let _ = std::fs::write(d.join("fleet-version"), v);
                crate::update::fleet_advertised(v);
                crate::telemetry::maybe_spawn_background();
            }
            if let Some(b) = &r.builds {
                eprintln!("hosted: ready at {} ({})", t.dest, b.describe());
            } else if let Some(h) = r.credits.hours_left() {
                eprintln!("hosted: ready at {} ({h:.1} h of credits left)", t.dest);
            } else {
                eprintln!("hosted: ready at {}", t.dest);
            }
            Ok(t)
        },
    )
}

/// `remote up` for hosted.
pub fn up() -> Result<()> {
    let t = ensure_ready()?;
    println!("hosted build machine ready: {}", t.dest);
    Ok(())
}

/// `remote down` for hosted: stop the machine server-side and drop the
/// local session.
pub fn down() -> Result<()> {
    let c = creds()?;
    let platform = crate::hosted_worker::platform()?;
    let b = ok(request(
        &c,
        "POST",
        "build/host/stop",
        Some(&json!({"platform": platform})),
    )?)?;
    if let Some(t) = cached_target() {
        let _ = t
            .ssh_command()
            .args(["-O", "exit"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if let Some(f) = state_file() {
        let _ = std::fs::remove_file(f.with_file_name("status.json"));
        let _ = std::fs::remove_file(f);
    }
    println!(
        "hosted build machine: {}",
        b["state"].as_str().unwrap_or("stopping")
    );
    Ok(())
}

/// `remote use hosted`: signed in, entitled, then a one-line summary.
pub fn check_use() -> Result<Me> {
    let c = creds()?;
    let m = check_access(&c)?;
    let who = m.email.as_deref().unwrap_or("signed in");
    let tier = m.tier.as_deref().unwrap_or("subscription");
    let credits = request(&c, "GET", host_status_path()?, None)
        .ok()
        .filter(|r| r.code == 200)
        .and_then(|r| Credits::from(&r.body["credits"]).hours_left());
    match credits {
        _ if m.builds.is_some() => {
            println!("{who} ({tier}): {}", m.builds.as_ref().unwrap().describe())
        }
        Some(h) => println!("{who} ({tier}): {h:.1} h of build-machine credits"),
        None => println!("{who} ({tier})"),
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    /// Concurrent hosted connects (several agents' builds at once) rotate the
    /// key while another process's reattach reads it. The key must never be
    /// missing or half written in between.
    #[test]
    fn concurrent_key_rotation_never_exposes_a_missing_key() {
        if std::process::Command::new("ssh-keygen")
            .arg("-?")
            .output()
            .is_err()
        {
            return;
        }
        let d = std::env::temp_dir().join(format!("jr-key-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir(&d).unwrap();
        super::new_key(&d).unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (d, done) = (d.clone(), done.clone());
            std::thread::spawn(move || {
                let mut reads = 0;
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let key = std::fs::read_to_string(d.join("id_ed25519")).unwrap();
                    assert!(key.contains("END OPENSSH PRIVATE KEY"), "{key:?}");
                    reads += 1;
                }
                reads
            })
        };
        // Serialized like real refreshes (the hosted lock), racing the reader.
        for _ in 0..5 {
            let _lock = super::Lock::take(&d).unwrap();
            let pubkey = super::new_key(&d).unwrap();
            assert!(pubkey.starts_with("ssh-ed25519 "));
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(reader.join().unwrap() > 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn connect_timeout_bounds_windows_and_preserves_linux() {
        assert_eq!(
            super::connect_timeout(true),
            std::time::Duration::from_secs(720)
        );
        assert_eq!(
            super::connect_timeout(false),
            std::time::Duration::from_secs(360)
        );
    }

    #[test]
    fn run_admission_negotiates_maintenance_without_legacy_bypass() {
        use super::*;
        for (body, expected) in [
            (json!({"charged":"trial"}), false),
            (
                json!({"charged":"repeat", "admission":"maintenance-v1", "update":null}),
                true,
            ),
        ] {
            assert!(
                matches!(parse_run_admission(Resp { code: 200, body }).unwrap(),
                RunAdmission::Charged { maintenance_checked, .. } if maintenance_checked == expected)
            );
        }
        let update = json!({"id":"security-123", "reason":"Kernel update", "state":"announced",
            "started_at":1, "completed_at":null, "interrupted_work_stopped":false});
        let body = json!({"admission":"maintenance-v1", "update":update,
            "error":{"code":"host_updating"}});
        assert!(
            matches!(parse_run_admission(Resp { code: 409, body: body.clone() }).unwrap(),
            RunAdmission::Updating(update) if update.id == "security-123")
        );
        assert!(
            parse_run_admission(Resp {
                code: 200,
                body: body.clone()
            })
            .is_err()
        );
        let mut malformed = body.clone();
        malformed["update"]["state"] = json!("completed");
        assert!(
            parse_run_admission(Resp {
                code: 409,
                body: malformed
            })
            .is_err()
        );
        let mut untyped = body;
        untyped.as_object_mut().unwrap().remove("admission");
        assert!(
            parse_run_admission(Resp {
                code: 409,
                body: untyped
            })
            .is_err()
        );
        assert!(
            parse_run_admission(Resp {
                code: 402,
                body: json!({"error":{"code":"builds_exhausted"}})
            })
            .is_err()
        );
    }

    #[test]
    fn native_denials_only_replace_obsolete_worker_advice() {
        let message = |detail: &str| {
            super::api_error(&super::Resp {
                code: 403,
                body: serde_json::json!({"error":{"code":"macos_not_enabled","message":detail}}),
            })
            .to_string()
        };
        let old = message(
            "Use justrust test --remote --host-platform linux --target aarch64-apple-darwin --no-run",
        );
        assert!(!old.contains("--host-platform"));
        assert!(old.contains("403 (macos_not_enabled)"));
        assert!(old.contains("justrust test --remote --target aarch64-apple-darwin --no-run"));
        let guidance = "Use the Apple SDK on your own Mac to finish the link.";
        assert!(message(guidance).ends_with(guidance));
        assert!(!super::SIGNED_OUT.contains("stay local"));
    }

    #[test]
    fn native_platform_guidance_does_not_promise_local_fallback() {
        for reason in [
            super::NO_CREDITS,
            super::TIME_EXHAUSTED,
            super::UNAVAILABLE,
            super::NOT_OFFERED,
            super::AT_CAPACITY,
            super::SUBSCRIBE,
        ] {
            let original = format!("{reason} (server: Native Windows unavailable.)");
            let windows = super::platform_guidance(original.clone(), "windows");
            assert!(!windows.contains("Builds run locally"));
            assert!(windows.contains("Windows requests are not retried on the local host."));
            assert!(windows.ends_with(" (server: Native Windows unavailable.)"));
            let mac = super::platform_guidance(original.clone(), "macos");
            assert!(!mac.contains("Builds run locally"));
            assert!(mac.contains("macOS requests are not retried on the local host."));
            assert_eq!(
                super::platform_guidance(original.clone(), "linux"),
                original
            );
        }
        assert_eq!(
            super::platform_guidance(super::RATE_LIMITED.into(), "windows"),
            super::RATE_LIMITED
        );
    }

    #[test]
    fn hosted_update_recovery_requires_correlated_completed_stopped_attempt() {
        let mut update = super::HostedUpdate {
            id: "update-123".into(),
            reason: "Security update\nreboot".into(),
            state: "announced".into(),
            started_at: 120,
            completed_at: None,
            interrupted_work_stopped: false,
        };
        assert!(update.overlaps(100, 130));
        assert!(!update.overlaps(100, 119));
        assert!(!update.ready_to_retry());
        update.state = "completed".into();
        update.completed_at = Some(140);
        assert!(!update.ready_to_retry());
        update.interrupted_work_stopped = true;
        assert!(update.ready_to_retry());
        assert!(!update.overlaps(141, 150));
        assert_eq!(update.label(), "Security update reboot");
        update.state = "failed".into();
        assert!(!update.ready_to_retry());
        update.state = "unexpected".into();
        assert!(!update.overlaps(100, 150));
    }

    #[test]
    fn run_event_heartbeat_marker_only_on_running() {
        let running = super::run_event_body("running", None, Some(60.123), None);
        assert_eq!(running["note"], "heartbeat-v1");
        assert_eq!(running["wall_s"], 60.12);
        assert!(running.get("exit_code").is_none());
        let done = super::run_event_body("done", Some(101), Some(61.0), None);
        assert_eq!(done["exit_code"], 101);
        assert!(done.get("note").is_none());
        assert!(done.get("failure_class").is_none());
        let why = (
            crate::failure::Class::UserCode,
            "3 tests\nfailed".to_owned(),
        );
        let done = super::run_event_body("done", Some(101), Some(61.0), Some(&why));
        assert_eq!(done["failure_class"], "user_code");
        assert_eq!(done["failure_reason"], "3 tests failed");
        assert!(
            super::run_event_body("abandoned", None, None, None)
                .get("note")
                .is_none()
        );
    }
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone)]
    struct Req {
        method: String,
        path: String,
        auth: Option<String>,
        timing: Option<String>,
        body: String,
    }

    /// Serves `responses` in order (status, json body), one per connection.
    fn mock(responses: Vec<(u16, &'static str)>) -> (Creds, Arc<Mutex<Vec<Req>>>) {
        mock_headers(responses, "")
    }

    fn mock_headers(
        responses: Vec<(u16, &'static str)>,
        headers: &'static str,
    ) -> (Creds, Arc<Mutex<Vec<Req>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}/v1", l.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        std::thread::spawn(move || {
            for (code, body) in responses {
                let (mut sock, _) = l.accept().unwrap();
                let mut r = BufReader::new(sock.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let mut it = line.split_whitespace();
                let method = it.next().unwrap_or("").to_string();
                let path = it.next().unwrap_or("").to_string();
                let (mut len, mut auth, mut timing) = (0usize, None, None);
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    let (k, v) = h.split_once(':').unwrap();
                    match k.to_ascii_lowercase().as_str() {
                        "content-length" => len = v.trim().parse().unwrap(),
                        "authorization" => auth = Some(v.trim().to_string()),
                        "x-justrust-timing" => timing = Some(v.trim().to_string()),
                        _ => {}
                    }
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                s2.lock().unwrap().push(Req {
                    method,
                    path,
                    auth,
                    timing,
                    body: String::from_utf8(b).unwrap(),
                });
                write!(
                    sock,
                    "HTTP/1.1 {code} X\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (Creds::new(base, "sk-secret-123".into()).unwrap(), seen)
    }

    const READY: &str = r#"{"state":"running","ready":true,"address":"203.0.113.7","port":2222,"user":"ubuntu","host_keys":["ssh-ed25519 AAAAC3Nza host1","ecdsa-sha2-nistp256 AAAAE2V"],"key_valid_seconds":60,"credits":{"available_microcredits":7200000000,"rate_microcredits_per_second":1000000}}"#;

    #[test]
    fn native_rsync_preflight_preserves_supported_modes_and_bypasses_windows_and_off() {
        for mode in [None, Some(true)] {
            for native_only in [false, true] {
                assert_eq!(
                    native_mode_with_rsync(mode, native_only, false, || true).unwrap(),
                    mode
                );
            }
        }
        for mode in [None, Some(false), Some(true)] {
            for native_only in [false, true] {
                assert_eq!(
                    native_mode_with_rsync(mode, native_only, true, || {
                        panic!("Windows must not probe the Linux native rsync path")
                    })
                    .unwrap(),
                    mode
                );
            }
        }
        assert_eq!(
            native_mode_with_rsync(Some(false), true, false, || {
                panic!("explicit native off must not execute rsync")
            })
            .unwrap(),
            Some(false)
        );
    }

    #[test]
    fn native_rsync_preflight_only_downgrades_auto_and_never_required_or_native_only() {
        assert_eq!(
            native_mode_with_rsync(None, false, false, || false).unwrap(),
            Some(false)
        );
        for (mode, native_only) in [(Some(true), false), (Some(true), true), (None, true)] {
            let error = native_mode_with_rsync(mode, native_only, false, || false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("--secluded-args"), "{error}");
            assert!(error.contains("brew install rsync"), "{error}");
            assert!(error.contains("cannot fall back to SSH"), "{error}");
        }
    }

    #[test]
    fn native_rsync_auto_downgrade_does_not_advertise_native_to_control_plane() {
        let mode = native_mode_with_rsync(None, false, false, || false).unwrap();
        let (c, seen) = mock(vec![(200, READY)]);
        connect_with_mode(
            &c,
            "ssh-ed25519 AAAA me",
            Duration::ZERO,
            Duration::from_secs(1),
            ("linux", mode),
            |_| {},
        )
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let body: Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(body["native_transport"], false);
        assert_eq!(body["native_only"], false);
    }

    #[test]
    fn polls_202_until_ready() {
        let (c, seen) = mock(vec![
            (
                202,
                r#"{"state":"provisioning","ready":false,"message":"creating machine"}"#,
            ),
            (
                202,
                r#"{"state":"booting","ready":false,"message":"booting"}"#,
            ),
            (200, READY),
        ]);
        let mut msgs = vec![];
        let r = connect_with(
            &c,
            "ssh-ed25519 AAAA me",
            Duration::from_millis(10),
            Duration::from_secs(10),
            |m| msgs.push(m.to_string()),
        )
        .unwrap();
        assert_eq!(msgs, ["creating machine", "booting"]);
        assert_eq!(r.address, "203.0.113.7");
        assert_eq!(r.port, 2222);
        assert_eq!(r.credits.hours_left(), Some(2.0));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].path, "/v1/build/host/connect");
        assert_eq!(seen[0].auth.as_deref(), Some("Bearer sk-secret-123"));
        let b: Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(b["public_key"], "ssh-ed25519 AAAA me");
    }

    #[test]
    fn transient_connect_outages_reuse_the_same_key_with_a_single_budget() {
        let down = (503, r#"{"error":{"code":"build_unavailable"}}"#);
        let pending = (
            202,
            r#"{"state":"booting","ready":false,"retry_after_ms":500}"#,
        );
        for (replies, delays, succeeds) in [
            (vec![down, (200, READY)], vec![2000], true),
            (
                vec![
                    down,
                    (502, "gateway"),
                    pending,
                    (504, "timeout"),
                    (200, READY),
                ],
                vec![2000, 4000, 500, 8000],
                true,
            ),
            (
                vec![down, down, down, pending, down],
                vec![2000, 4000, 8000, 500],
                false,
            ),
        ] {
            let (c, seen) = mock(replies);
            let time = std::cell::Cell::new(Instant::now());
            let mut waits = vec![];
            let result = connect_with_clock(
                &c,
                "k",
                POLL,
                Duration::from_secs(30),
                ("linux", None),
                |_| {},
                (
                    || time.get(),
                    |delay| {
                        waits.push(delay.as_millis());
                        time.set(time.get() + delay);
                    },
                ),
            );
            assert_eq!(result.is_ok(), succeeds);
            if let Err(error) = result {
                assert!(error.to_string().contains("unavailable right now"));
            }
            assert_eq!(waits, delays);
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), waits.len() + 1);
            assert!(requests.iter().all(|req| req.method == "POST"
                && req.path == "/v1/build/host/connect"
                && req.body == requests[0].body
                && req.auth == requests[0].auth));
        }
    }

    #[test]
    fn connect_honors_http_holds_alongside_backoff_and_body_hints() {
        let (c, seen) = mock_headers(
            vec![
                (502, "gateway"),
                (
                    503,
                    r#"{"error":{"code":"build_unavailable","retry_after":8},"retry_after_ms":9000}"#,
                ),
                (202, r#"{"ready":false,"retry_after_ms":500}"#),
                (504, "timeout"),
                (200, READY),
            ],
            "rEtRy-AfTeR: 6\r\nX-Private: hidden\r\n",
        );
        let time = std::cell::Cell::new(Instant::now());
        let mut waits = vec![];
        connect_with_clock(
            &c,
            "k",
            POLL,
            Duration::from_secs(30),
            ("linux", None),
            |msg| assert!(!msg.contains("hidden")),
            (
                || time.get(),
                |delay| {
                    waits.push(delay);
                    time.set(time.get() + delay);
                },
            ),
        )
        .unwrap();
        assert_eq!(waits, [6, 9, 6, 8].map(Duration::from_secs));
        assert_eq!(seen.lock().unwrap().len(), 5);
    }

    #[test]
    fn connect_http_holds_never_override_deadlines_or_refusals() {
        let down = (503, r#"{"error":{"code":"build_unavailable"}}"#);
        let capacity = (503, r#"{"error":{"code":"build_capacity"}}"#);
        for (reply, headers, budget, expected) in [
            (down, "Retry-After: 7\r\n", 7, UNAVAILABLE),
            (down, "Retry-After: 16\r\n", 30, UNAVAILABLE),
            (
                down,
                "Retry-After: Wed, 21 Oct 2037 07:28:00 GMT\r\n",
                30,
                UNAVAILABLE,
            ),
            (down, "Retry-After: hidden\r\n", 30, UNAVAILABLE),
            (
                (504, "gateway"),
                "Retry-After: 60\r\n",
                90,
                "Jcode API error 504",
            ),
            (capacity, "Retry-After: 1\r\n", 30, AT_CAPACITY),
            (
                (400, r#"{"error":{"code":"invalid_request"}}"#),
                "Retry-After: 1\r\n",
                30,
                "Jcode API error 400",
            ),
            (
                (202, r#"{"ready":false}"#),
                "Retry-After: 10\r\n",
                10,
                UNAVAILABLE,
            ),
            (
                (202, r#"{"ready":false,"retry_after_ms":10000}"#),
                "Retry-After: 1\r\n",
                10,
                UNAVAILABLE,
            ),
        ] {
            let (c, seen) = mock_headers(vec![reply], headers);
            let start = Instant::now();
            let err = connect_with_clock(
                &c,
                "k",
                POLL,
                Duration::from_secs(budget),
                ("linux", None),
                |msg| assert!(!msg.contains("hidden")),
                (|| start, |_| panic!("unexpected retry")),
            )
            .unwrap_err();
            assert_eq!(err.to_string(), expected);
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn connect_headers_leave_json_and_status_footer_intact() {
        let raw = "HTTP/1.1 200 Connection established\r\n\r\nHTTP/1.1 100 Continue\r\n\r\nHTTP/2 503\r\nRetry-After: 9\r\nRetry-After: 1\r\n\r\n{\"message\":\"Retry-After: 30\"}\n503";
        let (text, code, _) = curl_response(raw, false);
        assert_eq!(code, 503);
        assert_eq!(
            connect_headers(text),
            (r#"{"message":"Retry-After: 30"}"#, Duration::from_secs(9))
        );
        for bad in ["", "+1", "1.0", "18446744073709551616", "1, 2"] {
            let raw = format!("HTTP/1.1 502 X\r\nRetry-After: {bad}\r\n\r\ngateway");
            assert_eq!(connect_headers(&raw), ("gateway", Duration::MAX));
        }
    }

    #[test]
    fn connect_retries_never_extend_deadlines_or_override_a_refusal() {
        let down = (
            503,
            r#"{"error":{"code":"build_unavailable","retry_after":5}}"#,
        );
        for (budget, advance) in [(5, false), (6, true)] {
            let (c, seen) = mock(vec![down]);
            let time = std::cell::Cell::new(Instant::now());
            let mut waited = false;
            let result = connect_with_clock(
                &c,
                "k",
                POLL,
                Duration::from_secs(budget),
                ("linux", None),
                |_| {},
                (
                    || time.get(),
                    |delay| {
                        assert_eq!(delay, Duration::from_secs(5));
                        waited = true;
                        time.set(time.get() + delay + Duration::from_secs(1));
                    },
                ),
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("unavailable right now")
            );
            assert_eq!(waited, advance);
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
        for (status, body) in [
            (503, json!({"error":{"code":"storage_unsafe"}})),
            (503, json!({"error":{"code":"build_capacity"}})),
            (
                503,
                json!({"error":{"code":"build_unavailable","retry_after":30}}),
            ),
            (502, json!({"error":{"code":"not_entitled"}})),
            (429, Value::Null),
            (403, Value::Null),
            (503, Value::Null),
        ] {
            assert_eq!(
                connect_retry_delay(
                    &Resp { code: status, body },
                    "linux",
                    0,
                    POLL,
                    Duration::ZERO
                ),
                None
            );
        }
        let r = Resp {
            code: 503,
            body: json!({"error":{"code":"build_unavailable"}}),
        };
        assert_eq!(
            connect_retry_delay(&r, "macos", 1, POLL, Duration::ZERO),
            None
        );
        assert_eq!(
            connect_retry_delay(&r, "windows", 1, POLL, Duration::ZERO),
            None
        );
    }

    #[test]
    fn interactive_connect_explicitly_restores_ssh_without_native_optin() {
        let (c, seen) = mock(vec![(200, READY)]);
        connect_with_mode(
            &c,
            "ssh-ed25519 AAAA me",
            Duration::ZERO,
            Duration::from_secs(5),
            ("linux", Some(false)),
            |_| {},
        )
        .unwrap();
        let requests = seen.lock().unwrap();
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["native_transport"], false);
        assert_eq!(body["native_only"], false);
    }

    #[test]
    fn legacy_control_plane_retries_only_capability_negotiation() {
        let rejected = r#"{"error":{"code":"invalid_request","message":"unknown field"}}"#;
        let (c, seen) = mock(vec![(400, rejected), (200, READY)]);
        connect_with_mode(
            &c,
            "ssh-ed25519 AAAA me",
            Duration::ZERO,
            Duration::from_secs(5),
            ("linux", Some(false)),
            |_| {},
        )
        .unwrap();
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let legacy: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(legacy["public_key"], "ssh-ed25519 AAAA me");
        assert!(legacy.get("native_transport").is_none());
        assert!(legacy.get("native_only").is_none());
        assert_eq!(requests[0].auth, requests[1].auth);

        let (c, seen) = mock(vec![(400, rejected)]);
        assert!(
            connect_with_mode(
                &c,
                "ssh-ed25519 AAAA me",
                Duration::ZERO,
                Duration::from_secs(5),
                ("linux", Some(true)),
                |_| {},
            )
            .is_err()
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn poll_wait_honors_server_hint_within_bounds() {
        let p = Duration::from_secs(2);
        let left = Duration::from_secs(300);
        assert_eq!(poll_wait(&json!({}), p, left), p);
        assert_eq!(
            poll_wait(&json!({"retry_after_ms": 10000}), p, left),
            Duration::from_secs(10)
        );
        // Respects fast server hints (e.g. 500 ms slot boot) down to 250 ms,
        // never past 15 s or the deadline.
        assert_eq!(
            poll_wait(&json!({"retry_after_ms": 500}), p, left),
            Duration::from_millis(500)
        );
        assert_eq!(
            poll_wait(&json!({"retry_after_ms": 1}), p, left),
            Duration::from_millis(250)
        );
        assert_eq!(
            poll_wait(&json!({"retry_after_ms": 600000}), p, left),
            Duration::from_secs(15)
        );
        assert_eq!(
            poll_wait(&json!({"retry_after_ms": 10000}), p, Duration::from_secs(3)),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn capacity_is_its_own_message() {
        let (c, _) = mock(vec![(
            503,
            r#"{"error":{"code":"build_capacity","message":"busy","retry_after":120}}"#,
        )]);
        let e = connect_with(
            &c,
            "k",
            Duration::from_millis(5),
            Duration::from_secs(5),
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert_eq!(e, AT_CAPACITY);
    }

    #[test]
    fn connect_times_out() {
        let (c, _) = mock(vec![(202, r#"{"ready":false,"message":"booting"}"#); 3]);
        let e = connect_with(&c, "k", Duration::from_millis(5), Duration::ZERO, |_| {})
            .unwrap_err()
            .to_string();
        assert!(e.contains("did not become ready"), "{e}");
    }

    /// Run 45776680900: a release test connected two minutes after the host's
    /// idle stop was issued, was told "Starting your workspace host..." for the
    /// whole six minute start budget while the stop was still in progress, and
    /// gave up. Nothing polled after that, so the host stayed down four hours.
    #[test]
    fn waiting_out_a_host_stop_does_not_use_the_start_budget() {
        // Only polling advances time, regardless of runner load or HTTP latency.
        let time = std::cell::Cell::new(Instant::now());
        let clock = (
            || time.get(),
            |delay: Duration| time.set(time.get() + delay),
        );
        let stopping = r#"{"state":"stopping","ready":false,"message":"finishing an idle stop","retry_after_ms":100}"#;
        let booting = r#"{"state":"booting","ready":false,"message":"booting","retry_after_ms":1}"#;
        let mut replies = vec![(202, stopping); 4];
        replies.push((202, booting));
        replies.push((200, READY));
        let (c, seen) = mock(replies);
        let mut msgs = Vec::new();
        // The stop outlasts the budget: 300 ms of stopping polls against
        // 250 ms, of which only the last 100 ms wait counts as starting.
        connect_with_clock(
            &c,
            "k",
            Duration::from_millis(1),
            Duration::from_millis(250),
            ("linux", native_setting()),
            |m| msgs.push(m.to_string()),
            clock,
        )
        .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 6);
        assert_eq!(msgs, ["finishing an idle stop", "booting"]);

        // A start that is slow on its own still times out.
        let (c, _) = mock(vec![(202, booting); 21]);
        let e = connect_with_clock(
            &c,
            "k",
            Duration::from_millis(1),
            Duration::from_millis(20),
            ("linux", native_setting()),
            |_| {},
            clock,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("did not become ready"), "{e}");
    }

    #[test]
    fn lease_refresh_connects_even_with_live_cached_transport() {
        let (c, seen) = mock(vec![(200, READY)]);
        let ready = cached_or_refresh(
            true,
            || Some(parse_ready(&serde_json::from_str(READY).unwrap()).unwrap()),
            || {
                connect_with(
                    &c,
                    "ssh-ed25519 AAAA renew",
                    Duration::ZERO,
                    Duration::ZERO,
                    |_| {},
                )
            },
        )
        .unwrap();
        assert_eq!(ready.address, "203.0.113.7");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/v1/build/host/connect");
        assert_eq!(seen[0].auth.as_deref(), Some("Bearer sk-secret-123"));
    }

    #[test]
    fn ordinary_readiness_still_reuses_transport_without_renewal() {
        let result = cached_or_refresh(
            false,
            || Some(42),
            || -> Result<i32> {
                panic!("ordinary readiness must not add authenticated requests");
            },
        )
        .unwrap();
        assert_eq!(result, 42);
    }

    #[test]
    fn error_guidance() {
        let (c, _) = mock(vec![
            (
                401,
                r#"{"error":{"code":"unauthorized","message":"bad key"}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"build_not_entitled","message":"no"}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"insufficient_compute_credits","message":"no"}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"build_time_exhausted","message":"used up","next_step":null}}"#,
            ),
            (
                503,
                r#"{"error":{"code":"build_unavailable","message":"down"}}"#,
            ),
            (429, r#"{"error":{"code":"rate_limited","message":"slow"}}"#),
            (
                200,
                r#"{"email":"a@b","tier":"pro","capabilities":{"build_hosts":false}}"#,
            ),
        ]);
        let e = |r: Result<Me>| r.unwrap_err().to_string();
        assert!(e(me(&c)).contains("justrust login"));
        let s = e(me(&c));
        assert!(s.contains("justrust upgrade"), "{s}");
        assert!(e(me(&c)).contains("credits"));
        // A paying account out of machine time is not told to subscribe.
        let s = e(me(&c));
        assert!(
            s.contains("machine time") && !s.contains("Subscribe"),
            "{s}"
        );
        let s = e(me(&c));
        assert!(
            s.contains("unavailable") && s.contains("not a problem"),
            "{s}"
        );
        assert!(e(me(&c)).contains("rate limiting"));
        assert!(e(check_access(&c)).contains("justrust upgrade"));
    }

    /// Paying subscriber, server without hosted builds: never "subscribe".
    #[test]
    fn paid_account_without_capability_is_not_told_to_subscribe() {
        let (c, _) = mock(vec![(
            200,
            r#"{"email":"a@b","tier":"plus","status":"active","capabilities":{"remote_compile":false}}"#,
        )]);
        let s = check_access(&c).unwrap_err().to_string();
        assert!(s.contains("not available on your Jcode account yet"), "{s}");
        assert!(!s.contains("upgrade"), "{s}");
    }

    #[test]
    fn local_run_body_carries_state_and_labels() {
        let l = LocalRunLabels {
            cmd: "test\n-p   a".into(),
            project: Some("proj".into()),
            reason: Some("router: check is faster locally".into()),
        };
        let why = (
            crate::failure::Class::Toolchain,
            "rustc internal compiler error".to_owned(),
        );
        let b = local_run_body(
            &l,
            "20261108-1-2",
            "done",
            Some(101),
            Some(1.234),
            Some(&why),
        );
        assert_eq!(b["state"], "done");
        assert_eq!(b["cmd"], "test -p a");
        assert_eq!(b["project"], "proj");
        assert_eq!(b["reason"], "router: check is faster locally");
        assert_eq!(b["exit_code"], 101);
        assert_eq!(b["wall_s"], 1.23);
        assert_eq!(b["failure_class"], "toolchain");
        assert_eq!(b["failure_reason"], "rustc internal compiler error");
        let b = local_run_body(&l, "x", "running", None, None, None);
        assert!(b.get("exit_code").is_none());
        assert!(b.get("failure_class").is_none());
        assert!(
            LocalRunLabels::capture(&[]).is_none(),
            "never reports from tests"
        );
    }

    #[test]
    fn local_build_body_is_bounded_and_labelled() {
        let b = local_build_body(
            "remote failed\n in the last 10 minutes",
            Some("test -p a\t--lib"),
        );
        assert_eq!(b["reason"], "remote failed in the last 10 minutes");
        assert_eq!(b["cmd"], "test -p a --lib");
        assert!(b["client"].as_str().unwrap().starts_with("justrust "));
        let long = "x".repeat(500);
        assert_eq!(
            local_build_body(&long, None)["reason"]
                .as_str()
                .unwrap()
                .len(),
            200
        );
        assert!(local_build_body("r", None).get("cmd").is_none());
    }

    /// /me without capability flags (older API deploy) but the fleet says 200:
    /// entitled, with builds taken from the fleet.
    #[test]
    fn fleet_200_overrides_stale_me_capabilities() {
        let (c, seen) = mock(vec![
            (
                200,
                r#"{"email":"a@b","tier":"plus","status":"active","capabilities":{"remote_compile":false}}"#,
            ),
            (
                200,
                r#"{"state":"stopped","builds":{"trial_remaining":15,"can_build":true}}"#,
            ),
        ]);
        let m = check_access(&c).unwrap();
        assert!(m.build_hosts);
        assert_eq!(m.builds.unwrap().left(), 15);
        assert!(seen.lock().unwrap()[1].path.ends_with("/build/host"));
    }

    /// Fleet down while /me lacks the flag: an outage, not an account problem.
    #[test]
    fn fleet_503_is_unavailable_not_not_offered() {
        let (c, _) = mock(vec![
            (
                200,
                r#"{"email":"a@b","tier":"plus","status":"active","capabilities":{}}"#,
            ),
            (
                503,
                r#"{"error":{"code":"build_unavailable","message":"x"}}"#,
            ),
        ]);
        let s = check_access(&c).unwrap_err().to_string();
        assert!(s.contains("unavailable right now"), "{s}");
    }

    /// Unreachable fleet: the error names the fleet host, not the API.
    #[test]
    fn unreachable_error_names_the_contacted_host() {
        let mut c = Creds::new("http://127.0.0.1:9/v1".into(), "k".into()).unwrap();
        c.set_build_base("http://localhost:9/v1".into()).unwrap();
        let s = request(&c, "GET", "build/host", None)
            .unwrap_err()
            .to_string();
        assert!(s.contains("http://localhost:9"), "{s}");
        let s = request(&c, "GET", "me", None).unwrap_err().to_string();
        assert!(s.contains("http://127.0.0.1:9"), "{s}");
    }

    #[test]
    fn me_parses_capability() {
        let (c, _) = mock(vec![(
            200,
            r#"{"email":"a@b","tier":"pro","status":"active","capabilities":{"build_hosts":true}}"#,
        )]);
        let m = check_access(&c).unwrap();
        assert_eq!(m.email.as_deref(), Some("a@b"));
        assert!(m.build_hosts);
    }

    #[test]
    fn exhausted_allowance_displays_one_cent_default_and_server_override() {
        let mut builds = Builds {
            can_build: true,
            ..Builds::default()
        };
        assert_eq!(builds.describe(), "0 builds left, then $0.01 per build");
        builds.overage_price_usd = Some(0.02);
        assert_eq!(builds.describe(), "0 builds left, then $0.02 per build");
        assert!(START_TRIAL.contains("7 days or 500 builds"));
        assert!(START_TRIAL.contains("$20/mo with 2,000 builds"));
        assert!(UPGRADE_PLAN.contains("2,000 builds a month"));
        assert!(
            Builds {
                next_step: Some("start_trial".into()),
                ..Builds::default()
            }
            .describe()
            .contains("7 days or 500 builds")
        );
        let installer = include_str!("../scripts/install.sh");
        assert!(installer.contains("7 days or 500 builds"));
        assert!(!installer.contains("free first month"));
    }

    #[test]
    fn charge_run_and_402_lines() {
        let (mut c, seen) = mock(vec![
            (
                200,
                r#"{"charged":"trial","builds":{"trial_remaining":24,"can_build":true}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"builds_exhausted","message":"no","next_step":"subscribe"}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"builds_exhausted","message":"no","next_step":"raise_limit"}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"builds_exhausted","message":"no","next_step":"upgrade_plan"}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"builds_exhausted","message":"no","next_step":"end_trial"}}"#,
            ),
            (
                402,
                r#"{"error":{"code":"builds_exhausted","message":"no","next_step":"start_trial"}}"#,
            ),
        ]);
        let api = c.base.clone();
        // Fleet paths use the build base, account paths stay on the API.
        c.set_build_base(format!("{api}/fleet")).unwrap();
        assert_eq!(charge_run(&c, "r1").unwrap().unwrap().left(), 24);
        let sub = charge_run(&c, "r2").unwrap_err();
        assert!(sub.starts_with("remote builds need a plan ($20/mo, 2,000 builds)"));
        assert!(
            sub.contains("justrust upgrade") && !sub.contains('\n'),
            "{sub}"
        );
        let lim = charge_run(&c, "r3").unwrap_err();
        assert!(lim.contains("https://jcode.sh/account"), "{lim}");
        let up = charge_run(&c, "r4").unwrap_err();
        assert!(
            up.contains("$20 plan") && up.contains("jcode.sh/rust#subscribe"),
            "{up}"
        );
        let trial = charge_run(&c, "r5").unwrap_err();
        assert!(
            trial.starts_with("free trial builds used up") && trial.contains("jcode.sh/account"),
            "{trial}"
        );
        let card = charge_run(&c, "r6").unwrap_err();
        assert!(
            card.starts_with("remote builds need a card on file")
                && card.contains("justrust upgrade --no-wait")
                && !card.contains('\n'),
            "{card}"
        );
        let s = seen.lock().unwrap();
        assert_eq!(s[0].path, "/v1/fleet/build/runs");
        let b: Value = serde_json::from_str(&s[0].body).unwrap();
        assert_eq!(b["run_id"], "r1");
        assert!(b["client"].as_str().unwrap().starts_with("justrust "));
        assert!(b.get("cmd").is_none());
        assert!(s[0].auth.as_deref() == Some("Bearer sk-secret-123"));
        assert_eq!(c.url("me"), format!("{api}/me"));
    }

    #[test]
    fn run_admission_sends_selected_platform_once() {
        for platform in ["linux", "windows", "macos"] {
            for (code, response, maintenance) in [
                (200, r#"{"charged":"trial"}"#, false),
                (
                    409,
                    r#"{"admission":"maintenance-v1","update":{"id":"update-1","reason":"Kernel update","state":"announced","started_at":1,"completed_at":null,"interrupted_work_stopped":false},"error":{"code":"host_updating"}}"#,
                    true,
                ),
            ] {
                let (c, seen) = mock(vec![(code, response)]);
                let result = admit_run_labeled_for(
                    &c,
                    "platform-run",
                    Some("test"),
                    Some("project"),
                    platform,
                );
                if maintenance {
                    assert!(matches!(result.unwrap(), RunAdmission::Updating(_)));
                } else {
                    assert!(matches!(result.unwrap(), RunAdmission::Charged { .. }));
                }
                let seen = seen.lock().unwrap();
                assert_eq!(seen.len(), 1, "one billing admission only");
                assert_eq!(seen[0].path, "/v1/build/runs");
                let body: Value = serde_json::from_str(&seen[0].body).unwrap();
                assert_eq!(body["platform"], platform);
                assert_eq!(body["run_id"], "platform-run");
                assert_eq!(body["cmd"], "test");
                assert_eq!(body["project"], "project");
            }
            for event in ["running", "done", "abandoned"] {
                let body = hosted_run_event_body(event, Some(0), Some(1.0), None, platform);
                assert_eq!(body["platform"], platform);
                let mut expected = run_event_body(event, Some(0), Some(1.0), None);
                expected["platform"] = json!(platform);
                assert_eq!(body, expected);
            }
        }
    }

    #[test]
    fn run_labels_are_printable_single_line_and_bounded() {
        assert_eq!(
            run_label("test  -p\tcore\n\u{1b}[31m", 160),
            "test -p core [31m"
        );
        assert_eq!(run_label(&"x".repeat(300), 160).len(), 160);
    }

    #[test]
    fn builds_describe() {
        let b = Builds {
            trial_remaining: Some(3),
            included: Some(500),
            included_used: Some(100),
            can_build: true,
            ..Default::default()
        };
        assert_eq!(b.describe(), "403 builds left");
    }

    #[test]
    fn key_never_in_argv_or_url() {
        let c = Creds::new("https://api.jcode.sh/v1/".into(), "sk-secret-123".into()).unwrap();
        let (cmd, cfg) = curl(
            &c,
            "POST",
            "build/host/connect",
            Some(&json!({"public_key": "x"})),
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().all(|a| !a.contains("sk-secret")), "{args:?}");
        assert!(args.contains(&"https://api.jcode.sh/v1/build/host/connect".to_string()));
        assert!(args.windows(2).any(|w| w == ["--config", "-"]));
        assert_eq!(
            cfg,
            "header = \"Authorization: Bearer sk-secret-123\"\ndata-binary = \"{\\\"public_key\\\":\\\"x\\\"}\"\n"
        );
        assert!(!format!("{c:?}").contains("sk-secret"));
    }

    #[test]
    fn large_record_body_uses_stdin_and_round_trips_exact_json() {
        let (c, seen) = mock(vec![(201, r#"{"stored":true}"#)]);
        let body = json!({
            "kind": "bench",
            "id": "large-record-regression",
            "data": {
                "payload": "private-query-evidence-".repeat(32_768),
                "escaped": "quote\" backslash\\ newline\n carriage\r tab\t nul\0 unicode λ",
                "injection": "\nurl = \"http://127.0.0.1:1/not-a-request\"\nheader = \"Injected: yes\"",
            },
        });
        let serialized = body.to_string();
        assert!(serialized.len() > 512 * 1024);
        let (cmd, config) = curl(&c, "POST", "build/records", Some(&body));
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy()).collect();
        assert!(args.iter().all(|arg| arg.len() < 1024));
        assert!(
            args.iter()
                .all(|arg| !arg.contains("private-query-evidence"))
        );
        assert!(args.iter().all(|arg| !arg.contains("sk-secret")));
        // Embedded JSON newlines cannot introduce curl options or headers.
        assert_eq!(config.lines().count(), 2);
        let response = request(&c, "POST", "build/records", Some(&body)).unwrap();
        assert_eq!(response.code, 201);
        assert_eq!(response.body, json!({"stored": true}));
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/v1/build/records");
        assert_eq!(requests[0].auth.as_deref(), Some("Bearer sk-secret-123"));
        assert_eq!(requests[0].body, serialized);
    }

    #[test]
    fn record_timing_floats_round_trip_without_precision_loss() {
        // Actual elapsed times from resident benchmark receipts. Both `put`
        // and `show` parse JSON, so neither may shift their last significant bit.
        for literal in [
            "0.10350372800894547",
            "0.11611845799779985",
            "0.12762361799832433",
            "0.09434499399503693",
        ] {
            let parsed: Value = serde_json::from_str(literal).unwrap();
            assert_eq!(
                parsed.as_f64().unwrap().to_bits(),
                literal.parse::<f64>().unwrap().to_bits()
            );
            assert_eq!(parsed.to_string(), literal);
        }
    }

    #[test]
    fn anonymous_curl_keeps_json_body_without_auth_header() {
        let (authenticated, seen) = mock(vec![(200, "{}")]);
        let c = Creds::anonymous(authenticated.base).unwrap();
        let body = json!({"message": "anonymous \\\n\"body\""});
        let (cmd, config) = curl(&c, "POST", "device", Some(&body));
        assert!(!config.contains("Authorization"));
        assert_eq!(config.lines().count(), 1);
        assert!(
            cmd.get_args()
                .all(|arg| !arg.to_string_lossy().contains("anonymous"))
        );
        assert_eq!(
            request(&c, "POST", "device", Some(&body)).unwrap().code,
            200
        );
        let requests = seen.lock().unwrap();
        assert_eq!(requests[0].auth, None);
        assert_eq!(requests[0].body, body.to_string());
    }

    #[test]
    fn admission_timing_is_numeric_bounded_and_fixed_name_only() {
        assert_eq!(admission_timing("jr_queue;dur=97, jr_identity;dur=67.2, jr_charge;dur=271.0, jr_identity_wait;dur=0, jr_total;dur=365"), Some("identity 67.2 ms | charge 271.0 ms | identity_wait 0.0 ms | queue 97.0 ms | total 365.0 ms (awaited paths, identity overlaps)".into()));
        assert!(admission_timing("jr_total;dur=60000").is_some());
        for bad in [
            "",
            "jr_charge;dur=NaN",
            "jr_charge;dur=inf",
            "jr_charge;dur=-1",
            "jr_charge;dur=60000.1",
            "jr_charge;dur=1e3",
            "jr_charge;dur=.",
            "jr_charge;dur=1..2",
            "jr_charge;dur=",
            "jr_charge;dur=1;desc=sk-secret",
            "sk-secret;dur=1",
            "jr_charge;dur=1,jr_charge;dur=2",
            "jr_charge;dur=1,",
            "jr_charge;dur=1\n200",
            "jr_charge;dur=1\r",
            "jr_charge;dur=1\t",
            "jr_charge;dur=1\u{1b}[31m",
            "jr_charge;dur=é",
            "%header{server-timing}",
        ] {
            assert!(admission_timing(bad).is_none(), "{bad:?}");
        }
        assert!(admission_timing(&format!("jr_charge;dur={}1", "0".repeat(256))).is_none());
    }

    #[test]
    fn admission_network_metrics_are_bounded_and_do_not_change_verdict() {
        let values = "0.001,0.010,0.030,0.031,0.300,0.301";
        assert_eq!(
            network_timing(values).unwrap(),
            "dns 1.0 ms | connect 10.0 ms | tls 30.0 ms | ready 31.0 ms | first_byte 300.0 ms | total 301.0 ms (cumulative)"
        );
        for bad in [
            "",
            "0,0,0,0,0",
            "0,0,0,0,0,0,0",
            "0,0,0,0,0,NaN",
            "0,0,0,0,0,inf",
            "0,0,0,0,0,-1",
            "0,0,0,0,0,61",
            "0,0,0,0,0,1\nsk-secret",
        ] {
            assert!(network_timing(bad).is_none(), "{bad:?}");
        }
        for code in [200, 401, 402, 503] {
            for metrics in [values, "not-supported", ""] {
                let raw = format!(
                    "{{\"ok\":false}}\njustrust-admission-timing:{code}\njustrust-network-timing:{metrics}\njr_charge;dur=271"
                );
                let (body, status, admission) = curl_response(&raw, true);
                assert_eq!(body, "{\"ok\":false}");
                assert_eq!(status, code);
                assert!(admission.is_some());
            }
        }
    }

    #[test]
    fn admission_trace_is_scoped_to_existing_charge_only() {
        assert!(admission_timing_enabled("POST", "build/runs", true));
        for (method, path, trace) in [
            ("POST", "build/runs", false),
            ("GET", "build/runs", true),
            ("POST", "build/host/connect", true),
            ("POST", "build/runs/event", true),
            ("GET", "me", true),
        ] {
            assert!(!admission_timing_enabled(method, path, trace));
        }
    }

    #[test]
    fn large_response_limit_is_only_for_one_valid_private_record() {
        for path in ["build/records/bench/receipt-1", "build/records/run/r1"] {
            assert_eq!(api_response_limit("GET", path), "2097152");
            assert_eq!(api_response_limit("POST", path), "1048576");
            let c = Creds::new("https://build.jcode.sh/v1".into(), "sk-secret".into()).unwrap();
            let (cmd, config) = curl(&c, "GET", path, None);
            let args: Vec<_> = cmd.get_args().map(|v| v.to_string_lossy()).collect();
            let index = args.iter().position(|v| v == "--max-filesize").unwrap();
            assert_eq!(args[index + 1], "2097152");
            assert!(config.contains("sk-secret"));
            assert!(args.iter().all(|arg| !arg.contains("sk-secret")));
        }
        for path in [
            "build/runs",
            "build/records",
            "build/records?kind=bench",
            "build/records/other/r1",
            "build/records/bench/",
            "build/records/bench/r1/extra",
            "build/records/bench/r1?query=1",
            "build/records/bench/../r1",
            "build/records/bench/%2f",
            "build/records/bench/-r1",
        ] {
            assert_eq!(api_response_limit("GET", path), "1048576", "{path}");
        }
        assert_eq!(
            api_response_limit("GET", &format!("build/records/bench/{}", "x".repeat(129))),
            "1048576"
        );
    }

    #[test]
    fn ipv6_retry_only_for_pre_request_connection_failures() {
        assert!(retry_over_ipv6(Some(35)));
        assert!(retry_over_ipv6(Some(7)));
        assert!(!retry_over_ipv6(Some(0)));
        assert!(!retry_over_ipv6(Some(28)));
        assert!(!retry_over_ipv6(Some(56)));
        assert!(!retry_over_ipv6(None));
    }

    #[test]
    fn admission_curl_keeps_default_wire_and_key_stdin_only() {
        let c = Creds::new("https://build.jcode.sh/v1".into(), "sk-secret-123".into()).unwrap();
        let body = json!({"run_id":"r1"});
        let (default, config) = curl_with_timing(&c, "POST", "build/runs", Some(&body), false);
        let args: Vec<_> = default
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let version_header = format!("X-Justrust-Client-Version: {}", crate::update::VERSION);
        let mut expected: Vec<String> = [
            "-sS",
            "--proto",
            "=https,http",
            "--max-redirs",
            "0",
            "--connect-timeout",
            "5",
            "--max-time",
            "30",
            "--max-filesize",
            "1048576",
            "-X",
            "POST",
            "-H",
            "Accept: application/json",
            "-w",
            "\n%{http_code}",
            "--config",
            "-",
            "-H",
            &version_header,
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if let Some(target) = crate::update::target() {
            expected.push("-H".into());
            expected.push(format!("X-Justrust-Target: {target}"));
        }
        expected.extend([
            "-H".into(),
            "X-Justrust-Admission: maintenance-v1".into(),
            "-H".into(),
            "Content-Type: application/json".into(),
            c.url("build/runs"),
        ]);
        assert_eq!(args, expected);
        let (trace, trace_config) = curl_with_timing(&c, "POST", "build/runs", Some(&body), true);
        let trace_args: Vec<_> = trace
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(trace_config, config);
        assert!(trace_args.iter().all(|a| !a.contains("sk-secret")));
        assert!(
            trace_args
                .windows(2)
                .any(|w| w == ["-H", "X-Justrust-Timing: 1"])
        );
        assert!(trace_args.iter().all(|arg| !arg.contains("r1")));
        assert!(config.contains("data-binary = \"{\\\"run_id\\\":\\\"r1\\\"}\"\n"));
        assert!(trace_args.windows(2).any(|w| w == ["--config", "-"]));
        assert_eq!(trace_args.last(), args.last());
    }

    #[test]
    fn charge_stages_are_optional_bounded_and_do_not_change_verdict() {
        let prefix = "{}\njustrust-admission-timing:402\njustrust-network-timing:0,0,0,0,0,0\njustrust-charge-stages:";
        for stage in [
            "",
            "secret;dur=1",
            "txn;dur=60001",
            "txn;dur=1,txn;dur=2",
            "txn;dur=1;desc=private",
        ] {
            let raw = format!("{prefix}{stage}\njr_total;dur=9");
            let (body, code, metrics) = curl_response(&raw, true);
            assert_eq!((body, code), ("{}", 402));
            assert_eq!(metrics, admission_timing("jr_total;dur=9"));
        }
        let raw = format!("{prefix}txn;dur=7,lookup;dur=2\njr_total;dur=9");
        assert!(
            curl_response(&raw, true)
                .2
                .unwrap()
                .ends_with("backend: lookup 2.0 ms | txn 7.0 ms")
        );
    }

    #[test]
    fn admission_footer_preserves_body_status_and_legacy_empty_metrics() {
        let body = serde_json::to_string_pretty(&json!({"message":"\njustrust-admission-timing:200", "error":{"code":"build_time_exhausted"}})).unwrap();
        for code in [200, 400, 401, 402, 503] {
            let raw = format!("{body}\n{code}");
            let plain = curl_response(&raw, false);
            assert_eq!(plain, (body.as_str(), code, None));
            for header in [
                "jr_charge;dur=271",
                "",
                "%header{server-timing}",
                "jr_charge;dur=NaN",
                "jr_charge;dur=1\njustrust-admission-timing:200\njr_total;dur=5",
                "jr_charge;dur=1;desc=sk-secret",
            ] {
                let raw = format!("{body}\njustrust-admission-timing:{code}\n{header}");
                let (parsed_body, parsed_code, metrics) = curl_response(&raw, true);
                assert_eq!(parsed_body, body);
                assert_eq!(parsed_code, code);
                assert_eq!(metrics.is_some(), header == "jr_charge;dur=271");
                assert_eq!(
                    serde_json::from_str::<Value>(parsed_body).unwrap(),
                    serde_json::from_str::<Value>(&body).unwrap()
                );
            }
        }
        assert_eq!(curl_response("", true), ("", 0, None));
        assert_eq!(
            curl_response("{}\njustrust-admission-timing:000\n", true),
            ("{}", 0, None)
        );
    }

    #[test]
    fn admission_trace_real_curl_preserves_refusal_and_optional_header() {
        for (header, has_metrics) in [
            ("", false),
            ("Server-Timing: jr_charge;dur=271.0\r\n", true),
            ("Server-Timing: jr_charge;dur=1;desc=sk-secret\r\n", false),
        ] {
            for code in [200, 402, 503] {
                let (c, seen) = mock_headers(
                    vec![(code, r#"{"error":{"code":"build_time_exhausted"}}"#)],
                    header,
                );
                let body = json!({"run_id":"trace-fixture"});
                let (mut cmd, config) =
                    curl_with_timing(&c, "POST", "build/runs", Some(&body), true);
                let mut child = cmd
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(config.as_bytes())
                    .unwrap();
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success());
                let raw = String::from_utf8(out.stdout).unwrap();
                let (_, footer) = raw.split_once("\njustrust-admission-timing:").unwrap();
                let (_, footer) = footer.split_once('\n').unwrap();
                let (values, _) = network_footer(footer).unwrap();
                assert!(network_timing(values).is_some());
                let (text, status, metrics) = curl_response(&raw, true);
                assert_eq!(status, code);
                assert_eq!(
                    serde_json::from_str::<Value>(text).unwrap()["error"]["code"],
                    "build_time_exhausted"
                );
                assert_eq!(metrics.is_some(), has_metrics);
                let requests = seen.lock().unwrap();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].method, "POST");
                assert_eq!(requests[0].path, "/v1/build/runs");
                assert_eq!(requests[0].timing.as_deref(), Some("1"));
                assert_eq!(requests[0].auth.as_deref(), Some("Bearer sk-secret-123"));
                assert_eq!(
                    serde_json::from_str::<Value>(&requests[0].body).unwrap(),
                    body
                );
            }
        }
    }

    #[test]
    fn base_must_be_https_or_loopback() {
        for ok in [
            "https://api.jcode.sh/v1",
            "http://127.0.0.1:8787/v1",
            "http://localhost:8787/v1",
            "http://[::1]:8787/v1",
        ] {
            check_base(ok).unwrap();
        }
        for bad in [
            "http://api.jcode.sh/v1",
            "http://127.0.0.1.evil.com/v1",
            "https://user:pw@api.jcode.sh/v1",
            "https://api.jcode.sh/v1?x=1",
            "ftp://x",
            "api.jcode.sh",
        ] {
            assert!(check_base(bad).is_err(), "{bad}");
        }
        assert!(Creds::new("https://a.b".into(), "a b".into()).is_err());
    }

    #[test]
    fn env_file_parsing() {
        let f = "# jcode\nJCODE_API_BASE=http://127.0.0.1:9/v1\nexport JCODE_API_KEY=\"sk-1\"\nOTHER=x\n";
        assert_eq!(parse_env_file(f, "JCODE_API_KEY").as_deref(), Some("sk-1"));
        assert_eq!(
            parse_env_file(f, "JCODE_API_BASE").as_deref(),
            Some("http://127.0.0.1:9/v1")
        );
        assert_eq!(parse_env_file(f, "MISSING"), None);
        assert_eq!(parse_env_file("JCODE_API_KEY=  \n", "JCODE_API_KEY"), None);
    }

    #[test]
    fn known_hosts_pins_returned_keys() {
        let r = parse_ready(&serde_json::from_str(READY).unwrap()).unwrap();
        assert_eq!(r.fleet_version, None);
        let fv = |s: &str| {
            parse_ready(
                &serde_json::from_str(&format!(
                    r#"{{"address":"1.2.3.4","host_keys":["ssh-ed25519 A"],"fleet_version":{s}}}"#
                ))
                .unwrap(),
            )
            .unwrap()
            .fleet_version
        };
        assert_eq!(fv(r#""0.1.0-alpha.42""#).as_deref(), Some("0.1.0-alpha.42"));
        assert_eq!(fv("null"), None);
        assert_eq!(fv(r#""1.0; rm -rf /""#), None);
        assert_eq!(
            known_hosts(&r),
            "[203.0.113.7]:2222 ssh-ed25519 AAAAC3Nza host1\n[203.0.113.7]:2222 ecdsa-sha2-nistp256 AAAAE2V\n"
        );
        let r22 = Ready { port: 22, ..r };
        assert!(known_hosts(&r22).starts_with("203.0.113.7 ssh-ed25519"));
        // Injection through the API response is refused.
        for bad in [
            r#"{"address":"-oProxyCommand=x","host_keys":["ssh-ed25519 A"]}"#,
            r#"{"address":"1.2.3.4","host_keys":[]}"#,
            r#"{"address":"1.2.3.4","host_keys":["ssh-ed25519 A\n* ssh-rsa B"]}"#,
            r#"{"address":"1.2.3.4 x","host_keys":["ssh-ed25519 A"]}"#,
        ] {
            assert!(
                parse_ready(&serde_json::from_str(bad).unwrap()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn worker_platform_is_checked_before_connecting() {
        let mut ready: Value = serde_json::from_str(READY).unwrap();
        assert!(parse_ready(&ready).is_ok());
        ready["platform"] = json!("linux");
        assert!(parse_ready(&ready).is_ok());
        for platform in [
            json!("windows"),
            json!("macos"),
            json!(""),
            json!(null),
            json!(42),
        ] {
            ready["platform"] = platform;
            let err = parse_ready(&ready).unwrap_err();
            assert!(err.to_string().contains("unsupported worker platform"));
        }
    }

    #[test]
    fn native_scope_is_private_to_credentials_and_both_endpoints() {
        let account = Creds::new(DEFAULT_API_BASE.into(), "first-account".into()).unwrap();
        let scope = native_scope_for(&account).unwrap();
        assert_eq!(scope.len(), 24);
        assert!(scope.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(native_scope_for(&account).unwrap(), scope);
        for changed in [
            Creds {
                key: "second-account".into(),
                ..account.clone()
            },
            Creds {
                base: "https://other.invalid".into(),
                ..account.clone()
            },
            Creds {
                build_base: DEFAULT_BUILD_BASE.into(),
                ..account.clone()
            },
        ] {
            assert_ne!(native_scope_for(&changed).unwrap(), scope);
        }
        assert!(native_scope_for(&Creds::anonymous(DEFAULT_API_BASE.into()).unwrap()).is_err());
    }

    const MAC_READY: &str = r#"{
        "platform":"macos", "target":"aarch64-apple-darwin", "transport":"native_macos_tunnel",
        "user":"jrbuild", "port":443, "address":"macos-0123456789abcdef0123456789abcdef.jcode.sh",
        "host_keys":["ssh-ed25519 AAAA"], "ssh_certificate":"not-an-ssh-certificate"
    }"#;

    #[test]
    fn macos_ready_and_state_require_a_bound_ssh_relay() {
        let mut body: Value = serde_json::from_str(MAC_READY).unwrap();
        let ready = parse_ready_for_platform(&body, "macos").unwrap();
        assert_eq!(
            known_hosts(&ready),
            format!("[{}]:443 ssh-ed25519 AAAA\n", ready.address)
        );
        assert!(parse_ready(&body).is_err());
        body["ready_at"] = json!(1);
        body["tunnel"] = json!(true);
        let cached =
            |v: &Value| state_matches(&serde_json::from_value(v.clone()).unwrap(), "macos");
        assert!(cached(&body));
        for (key, value) in [
            ("platform", json!("linux")),
            ("target", json!("x86_64-apple-darwin")),
            ("transport", json!("ssh")),
            ("user", json!("root")),
            ("user", json!("other")),
            ("port", json!(22)),
            ("address", json!("other.invalid")),
            (
                "address",
                json!("macos-0123456789ABCDEF0123456789abcdef.jcode.sh"),
            ),
            ("address", json!("macos-0123456789abcdef.jcode.sh")),
            (
                "address",
                json!("macos-00000000000000000000000000000000.jcode.sh"),
            ),
            (
                "address",
                json!("macos-00000000000000000000000000000001.jcode.sh"),
            ),
            ("address", json!("macos-ssh.jcode.sh")),
            (
                "native",
                json!({"address":ready.address,"port":443,"server_name":"x.invalid",
                "certificate_sha256":"a".repeat(64),"key_path":"key","resume_path":"resume"}),
            ),
        ] {
            let mut wrong = body.clone();
            wrong[key] = value;
            assert!(parse_ready_for_platform(&wrong, "macos").is_err(), "{key}");
            assert!(!cached(&wrong), "{key}");
        }
        body["tunnel"] = json!(false);
        assert!(!cached(&body));
        body["address"] = json!("macos-ssh.jcode.sh");
        body["user"] = json!("private-builder");
        assert!(parse_ready_for_platform(&body, "macos").is_ok());
        body["user"] = json!("root");
        assert!(parse_ready_for_platform(&body, "macos").is_err());
    }

    #[test]
    fn macos_connect_checks_certificate_and_never_negotiates_linux_tls() {
        let (c, seen) = mock(vec![(200, MAC_READY)]);
        let err = connect_with_mode(
            &c,
            "ssh-ed25519 AAAA",
            Duration::ZERO,
            Duration::from_secs(5),
            ("macos", None),
            |_| {},
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid macos hosted SSH certificate")
        );
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&requests[0].body).unwrap(),
            json!({"platform":"macos", "target":"aarch64-apple-darwin", "public_key":"ssh-ed25519 AAAA"})
        );
        assert!(check_macos_mode(None, false, None).is_ok());
        assert!(check_macos_mode(Some(false), false, Some("on")).is_ok());
        assert!(check_macos_mode(Some(true), false, None).is_err());
        assert!(check_macos_mode(None, true, None).is_err());
        assert!(check_macos_mode(None, false, Some("off")).is_err());
    }

    #[test]
    fn macos_ssh_and_rsync_share_one_pinned_certificate_and_no_ambient_identity() {
        let d = std::env::temp_dir().join(format!("jr mac options {}", std::process::id()));
        std::fs::create_dir(&d).unwrap();
        let proxy = "'/path with spaces/justrust' __tunnel macos";
        let make = |proxy| macos_target(&d, "test-builder", "macos-ssh.jcode.sh", proxy);
        assert!(make(proxy).is_err());
        std::fs::write(d.join("id_ed25519-cert.pub"), "test-certificate").unwrap();
        assert!(make("").is_err());
        let target = make(proxy).unwrap();
        #[cfg(target_os = "linux")]
        {
            // Capture the arguments parsed by real rsync, without contacting
            // any server. The proxy's quotes must reach ssh literally.
            let capture = d.join("capture");
            let receipt = d.join("argv");
            std::fs::write(
                &capture,
                "#!/bin/sh\nprintf '%s\\000' \"$@\" >\"$RECEIPT\"\nexit 37\n",
            )
            .unwrap();
            crate::sys::set_mode(&capture, 0o700).unwrap();
            let shell = target.rsync_shell().replacen(
                "ssh ",
                &format!(
                    "{} ",
                    crate::remote_sync::rsync_shell_quote(capture.to_str().unwrap())
                ),
                1,
            );
            let run = Command::new("rsync")
                .args(["-e", &shell])
                .env("RECEIPT", &receipt)
                .arg(&capture)
                .arg("fixture.invalid:/unused")
                .output()
                .unwrap();
            assert!(!run.status.success());
            let args = std::fs::read_to_string(receipt).unwrap();
            assert_eq!(
                args.split('\0').take(target.opts.len()).collect::<Vec<_>>(),
                target.opts
            );
        }
        std::fs::remove_dir_all(&d).unwrap();
        assert!(target.native.is_none());
        assert_eq!(&target.opts[..2], ["-F", "none"]);
        assert!(
            !target
                .opts
                .iter()
                .any(|o| o.starts_with("CertificateFile="))
        );
        assert!(
            target
                .opts
                .windows(2)
                .any(|pair| { pair[0] == "-i" && Path::new(&pair[1]) == d.join("id_ed25519") })
        );
        assert_eq!(
            target
                .opts
                .iter()
                .filter(|o| o.starts_with("ProxyCommand="))
                .count(),
            1
        );
        for required in [
            "StrictHostKeyChecking=yes",
            "IdentitiesOnly=yes",
            "IdentityFile=none",
            "IdentityAgent=none",
            "ForwardAgent=no",
            "ForwardX11=no",
            "ClearAllForwardings=yes",
            "PubkeyAcceptedAlgorithms=ssh-ed25519-cert-v01@openssh.com",
            &format!(
                "UserKnownHostsFile=\"{}\"",
                d.join("known_hosts")
                    .display()
                    .to_string()
                    .replace('\\', "\\\\")
            ),
            &format!("ProxyCommand={proxy}"),
        ] {
            assert!(target.opts.iter().any(|o| o == required), "{required}");
            assert!(
                target
                    .rsync_shell()
                    .contains(&crate::remote_sync::rsync_shell_quote(required))
                    || target.rsync_shell().contains(required),
                "{required}"
            );
        }
    }

    #[test]
    fn windows_requires_explicit_native_transport_target_user_and_certificate() {
        let mut ready: Value = serde_json::from_str(READY).unwrap();
        ready["platform"] = json!("windows");
        ready["target"] = json!(crate::remote_windows::TARGET);
        ready["transport"] = json!(crate::remote_windows::TRANSPORT);
        ready["user"] = json!("jrbuild");
        ready["ssh_certificate"] = json!("ssh-ed25519-cert-v01@openssh.com test");
        assert!(parse_ready_for(&ready, true).is_ok());
        assert!(parse_ready_for(&ready, false).is_err());
        for key in ["platform", "target", "transport", "user", "ssh_certificate"] {
            let mut missing = ready.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(parse_ready_for(&missing, true).is_err(), "{key}");
            missing[key] = json!("linux");
            if key != "ssh_certificate" {
                assert!(parse_ready_for(&missing, true).is_err(), "{key}");
            }
        }
    }

    #[test]
    fn tunnel_is_chosen_only_when_direct_ssh_is_blocked() {
        assert!(!use_tunnel(None, || true));
        assert!(use_tunnel(None, || false));
        assert!(use_tunnel(Some("auto"), || false));
        // Forced settings never probe.
        assert!(use_tunnel(Some("on"), || panic!("probed")));
        assert!(!use_tunnel(Some(" off "), || panic!("probed")));
    }

    #[test]
    fn explicit_tunnel_setting_replaces_a_master_on_the_other_path() {
        // Automatic: whatever master is alive is kept.
        assert!(master_matches_setting(None, false));
        assert!(master_matches_setting(None, true));
        assert!(master_matches_setting(Some("auto"), true));
        assert!(master_matches_setting(Some("on"), true));
        assert!(master_matches_setting(Some("off"), false));
        assert!(!master_matches_setting(Some("on"), false));
        assert!(!master_matches_setting(Some("off"), true));
    }

    #[test]
    fn tunnel_target_keeps_host_key_pinning_and_one_proxy_option() {
        let h = Path::new("/h");
        let direct = target(h, "ubuntu", "203.0.113.7", 22001);
        assert!(!direct.opts.iter().any(|o| o.starts_with("ProxyCommand")));
        let t = target_via(
            h,
            "ubuntu",
            "203.0.113.7",
            22001,
            Some("'/a b/justrust' __tunnel"),
        );
        assert_eq!(t.dest, direct.dest);
        // One argv element: the space cannot split into another ssh option.
        assert!(
            t.opts
                .contains(&"ProxyCommand='/a b/justrust' __tunnel".to_string())
        );
        for pinned in ["StrictHostKeyChecking=yes", "IdentitiesOnly=yes"] {
            assert!(t.opts.contains(&pinned.to_string()), "{pinned}");
        }
        assert_eq!(t.opts[t.opts.len() - 2..], ["-p", "22001"]);
        // rsync's -e parser doubles embedded quotes, unlike a POSIX shell.
        assert!(
            t.rsync_shell()
                .contains("'ProxyCommand=''/a b/justrust'' __tunnel'")
        );
        // Old state files (no field) stay direct, and the field round-trips.
        let old: State = serde_json::from_str(
            r#"{"address":"203.0.113.7","user":"ubuntu","port":22001,"ready_at":1}"#,
        )
        .unwrap();
        assert!(!old.tunnel);
        assert!(old.native.is_none());
        assert!(!serde_json::to_string(&old).unwrap().contains("native"));
        assert!(!serde_json::to_string(&old).unwrap().contains("tunnel"));
        let relayed = State {
            tunnel: true,
            ..old
        };
        let back: State = serde_json::from_str(&serde_json::to_string(&relayed).unwrap()).unwrap();
        assert!(back.tunnel);
    }

    #[test]
    fn native_offer_pins_only_the_authenticated_hosts_endpoint() {
        let mut body: Value = serde_json::from_str(READY).unwrap();
        body["native"] = json!({
            "address": "203.0.113.7", "port": 443,
            "server_name": "slot-1.pool.example", "certificate_sha256": "a".repeat(64),
        });
        assert!(parse_ready(&body).unwrap().native.is_some());
        for (key, value) in [
            ("address", json!("169.254.169.254")),
            ("port", json!(22)),
            ("server_name", json!("slot-1.pool.example\nanything")),
            ("server_name", json!("slot-1..pool.example")),
            ("server_name", json!("slot-1.-pool.example")),
            ("server_name", json!(format!("{}.example", "a".repeat(64)))),
            ("certificate_sha256", json!("x".repeat(64))),
            ("key_path", json!("/tmp/untrusted-key")),
            ("resume_path", json!("/tmp/untrusted-token")),
        ] {
            let mut invalid = body.clone();
            invalid["native"][key] = value;
            assert!(parse_ready(&invalid).is_err(), "accepted {key}");
        }
    }

    #[test]
    fn native_only_offer_requires_fresh_exact_lease_and_certificate_binding() {
        let endpoint = NativeOffer {
            address: "203.0.113.7".into(),
            port: 443,
            server_name: "slot-1.pool.example".into(),
            certificate_sha256: "a".repeat(64),
        };
        let offer = NativeOnlyOffer {
            account_id: "account-1".into(),
            nonce: "b".repeat(64),
            expires_at: now() + 120,
            lease_id: "c".repeat(64),
            certificate_sha256: endpoint.certificate_sha256.clone(),
            acknowledged: false,
        };
        assert!(offer.validate(Some(&endpoint)).is_ok());
        let receipt = json!({
            "accepted": true, "account_id": offer.account_id,
            "nonce": offer.nonce, "lease_id": offer.lease_id,
            "certificate_sha256": offer.certificate_sha256,
        });
        assert!(validate_native_receipt(&offer, &receipt).is_ok());
        for field in [
            "accepted",
            "account_id",
            "nonce",
            "lease_id",
            "certificate_sha256",
        ] {
            let mut invalid = receipt.clone();
            invalid[field] = json!("wrong");
            assert!(
                validate_native_receipt(&offer, &invalid).is_err(),
                "{field}"
            );
        }
        assert!(offer.validate(None).is_err());
        for invalid in [
            NativeOnlyOffer {
                nonce: "x".repeat(64),
                ..offer.clone()
            },
            NativeOnlyOffer {
                lease_id: "".into(),
                ..offer.clone()
            },
            NativeOnlyOffer {
                certificate_sha256: "d".repeat(64),
                ..offer.clone()
            },
            NativeOnlyOffer {
                expires_at: now().saturating_sub(1),
                ..offer.clone()
            },
            NativeOnlyOffer {
                expires_at: now() + 1000,
                ..offer.clone()
            },
        ] {
            assert!(invalid.validate(Some(&endpoint)).is_err(), "{invalid:?}");
        }
        let acknowledged = NativeOnlyOffer {
            acknowledged: true,
            expires_at: 1,
            ..offer
        };
        assert!(acknowledged.validate(Some(&endpoint)).is_ok());
    }

    #[test]
    fn ssh_target_is_strict() {
        let h = Path::new("/h");
        let t = target(h, "ubuntu", "203.0.113.7", 2222);
        assert_eq!(t.dest, "ubuntu@203.0.113.7");
        let o = t.opts.join(" ");
        let mut wants = vec![
            format!("-i {}", h.join("id_ed25519").display()),
            "StrictHostKeyChecking=yes".into(),
            format!("UserKnownHostsFile={}", h.join("known_hosts").display()),
            format!("GlobalKnownHostsFile={}", crate::sys::DEV_NULL),
            "BatchMode=yes".into(),
            "ServerAliveInterval=5".into(),
            "ServerAliveCountMax=2".into(),
            "-p 2222".into(),
        ];
        if cfg!(unix) {
            wants.extend([
                "ControlMaster=auto".into(),
                "ControlPath=/h/cm-%C".into(),
                "ControlPersist=600".into(),
            ]);
        } else {
            assert!(!o.contains("ControlMaster"), "{o}");
        }
        for want in wants {
            assert!(o.contains(&want), "{want} in {o}");
        }
        assert!(!o.contains("accept-new"));
    }

    #[test]
    fn admission_and_connect_handle_426_client_update_required() {
        let r = Resp {
            code: 426,
            body: json!({
                "error": {
                    "code": "client_update_required",
                    "message": "justrust 0.1.0 or newer is required for hosted builds (running 0.1.0-alpha.32). Run `justrust update`.",
                    "min_version": "0.1.0",
                    "latest_version": "0.1.26"
                }
            }),
        };
        match parse_run_admission(r).unwrap() {
            RunAdmission::UpdateRequired {
                min_version,
                message,
            } => {
                assert_eq!(min_version.as_deref(), Some("0.1.0"));
                assert!(message.contains("justrust update"), "{message}");
                assert!(message.contains("0.1.0"), "{message}");
            }
            other => panic!("expected UpdateRequired, got {other:?}"),
        }

        let ok = Resp {
            code: 200,
            body: json!({
                "charged": "included",
                "admission": "maintenance-v1",
                "update": null,
                "fleet_version": "9.9.9"
            }),
        };
        assert!(matches!(
            parse_run_admission(ok).unwrap(),
            RunAdmission::Charged {
                maintenance_checked: true,
                ..
            }
        ));
    }
}
