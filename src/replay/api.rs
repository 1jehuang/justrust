//! Never put a token, input, digest, arbitrary response body or URL in a
//! diagnostic. The only URL parameters are a validated run ID and pack number.
use super::pack::{Bundle, Pack};
use crate::remote_hosted::{self, DEFAULT_API_BASE, DEFAULT_BUILD_BASE};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::io::Read;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use ureq::{AsSendBody, RequestExt};

#[derive(Debug)]
struct Unavailable;
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private replay service unavailable")
    }
}
impl std::error::Error for Unavailable {}

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(60)))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .new_agent()
});

pub(super) struct Client {
    auth: ureq::http::HeaderValue,
    pub scope: String,
    pub id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Index {
    schema: u8,
    run_id: String,
    pub expires_at: u64,
    pub parts: Vec<(String, usize)>,
    pub compiler: Option<String>,
}

impl Index {
    pub(super) fn validate(&self, id: &str) -> Result<()> {
        let now = crate::paths::now() as u64;
        ensure!(
            self.schema == 1
                && self.run_id == id
                && self.expires_at > now
                && self.expires_at <= now + 8 * 86400
                && self.compiler.as_deref().is_none_or(super::valid_compiler),
            "invalid or expired replay receipt"
        );
        check_parts(&self.parts)
    }
    pub fn digest(&self) -> String {
        crate::remote_checkpoint::digest(
            &serde_json::to_vec(&self.parts).expect("validated replay index"),
        )
    }
}
pub(super) fn check_parts(parts: &[(String, usize)]) -> Result<()> {
    let mut unique = BTreeSet::new();
    ensure!(
        (1..=256).contains(&parts.len())
            && parts.iter().all(|(sha, n)| sha.len() == 64
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && unique.insert(sha)
                && (1..=48 << 20).contains(n))
            && parts.iter().map(|(_, n)| *n as u64).sum::<u64>() <= 1 << 30,
        "invalid replay pack index"
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    schema: u8,
    missing: Vec<usize>,
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() <= 128
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Client {
    pub fn current(id: &str) -> Result<Self> {
        ensure!(valid_id(id), "invalid hosted build ID");
        let creds = remote_hosted::creds()?;
        ensure!(
            creds.base == DEFAULT_API_BASE && creds.build_base == DEFAULT_BUILD_BASE,
            "replay requires the official hosted endpoints"
        );
        let auth = creds.authorization_header();
        ensure!(
            auth.to_str()
                .ok()
                .and_then(|v| v.strip_prefix("Bearer "))
                .is_some_and(|v| !v.is_empty()),
            "invalid hosted credential"
        );
        Ok(Self {
            auth,
            id: id.into(),
            scope: creds
                .dashboard_cache_scope()
                .context("sign in to replay a hosted build")?,
        })
    }
    pub fn key(&self) -> &str {
        &self.auth.to_str().expect("validated credential")[7..]
    }

    fn request(
        &self,
        method: &str,
        part: Option<usize>,
        body: &[u8],
        compiler: Option<&str>,
        limit: usize,
    ) -> Result<(u16, Vec<u8>, bool)> {
        let first = self.once(method, part, body, compiler, limit);
        // Reads and write-once compiler observations are idempotent. A
        // transport loss is also recoverable for an immutable reservation
        // or a checksummed pack. Never retry an authorization refusal.
        let retry = match &first {
            Ok((502..=504, _, _)) => matches!(method, "GET" | "PATCH"),
            Err(e) => method != "DELETE" && e.is::<Unavailable>(),
            _ => false,
        };
        if retry {
            std::thread::sleep(Duration::from_millis(200));
            return self.once(method, part, body, compiler, limit);
        }
        first
    }
    fn once(
        &self,
        method: &str,
        part: Option<usize>,
        mut body: &[u8],
        compiler: Option<&str>,
        limit: usize,
    ) -> Result<(u16, Vec<u8>, bool)> {
        let mut url = format!("{DEFAULT_BUILD_BASE}/build/replays/{}", self.id);
        if let Some(n) = part {
            url.push_str(&format!("/{n}"));
        }
        let mut req = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            .header("Authorization", self.auth.clone())
            .header("X-Justrust-Client-Version", env!("CARGO_PKG_VERSION"));
        if let Some(compiler) = compiler {
            req = req
                .header("X-Replay-Compiler", compiler)
                .header("Content-Length", "0");
        }
        if !body.is_empty() {
            req = req.header(
                "Content-Type",
                if method == "POST" {
                    "application/json"
                } else {
                    "application/octet-stream"
                },
            );
        }
        let mut empty = ();
        let req = req
            .body(if body.is_empty() {
                empty.as_body()
            } else {
                body.as_body()
            })
            .map_err(|_| anyhow!("invalid replay request"))?;
        let mut response = req.with_agent(&*AGENT).run().map_err(|_| Unavailable)?;
        let status = response.status().as_u16();
        let ready = response
            .headers()
            .get("X-Replay-Ready")
            .is_some_and(|h| h == "1");
        let mut data = Vec::new();
        if status == 200 {
            response
                .body_mut()
                .as_reader()
                .take(limit as u64 + 1)
                .read_to_end(&mut data)
                .map_err(|_| Unavailable)?;
            ensure!(data.len() <= limit, "oversized replay response");
        }
        Ok((status, data, ready))
    }
    fn get(&self, part: Option<usize>, limit: usize) -> Result<Vec<u8>> {
        let (status, data, _) = self.request("GET", part, &[], None, limit)?;
        match status {
            200 => Ok(data),
            404 => bail!(
                "no available snapshot for this account and build ID (not recorded, incomplete, deleted or expired)"
            ),
            _ => bail!("private replay read refused (HTTP {status})"),
        }
    }
    pub fn index(&self) -> Result<Index> {
        let index: Index = serde_json::from_slice(&self.get(None, 32 << 10)?)
            .map_err(|_| anyhow!("invalid replay receipt"))?;
        index.validate(&self.id)?;
        Ok(index)
    }
    pub fn fetch(&self, index: &Index) -> Result<Bundle> {
        let mut packs = Vec::new();
        for (n, (hash, size)) in index.parts.iter().enumerate() {
            let bytes = self.get(Some(n), *size)?;
            ensure!(bytes.len() == *size, "incomplete replay pack");
            packs.push(Pack::checked(bytes, hash.clone())?);
        }
        Bundle::decode(packs, self.key(), index.compiler.as_deref())
            .map_err(|_| anyhow!("invalid, unsafe or corrupt replay snapshot"))
    }
    pub fn delete(&self) -> Result<()> {
        let (status, _, _) = self.request("DELETE", None, &[], None, 0)?;
        ensure!(
            status == 204,
            "snapshot missing or deletion refused (HTTP {status})"
        );
        Ok(())
    }
    pub fn save(&self, bundle: &Bundle) -> Result<()> {
        let parts = bundle.index();
        check_parts(&parts)?;
        let body = serde_json::to_vec(&serde_json::json!({"schema":1,"parts":parts}))?;
        let deadline = Instant::now() + Duration::from_secs(12 * 60);
        // Admission receipts can arrive after a very short build. Only retry
        // the idempotent association and checksummed writes, never admission.
        for delay in [0, 100, 250, 500, 1000, 2000] {
            if delay != 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
            let (status, data, _) = self.request("POST", None, &body, None, 8192)?;
            if matches!(status, 404 | 502..=504) {
                continue;
            }
            ensure!(status == 200, "replay reservation refused (HTTP {status})");
            let plan: Plan = serde_json::from_slice(&data)?;
            let mut seen = BTreeSet::new();
            ensure!(
                plan.schema == 1
                    && plan
                        .missing
                        .iter()
                        .all(|i| *i < parts.len() && seen.insert(i)),
                "invalid replay plan"
            );
            if plan.missing.is_empty() {
                return Ok(());
            }
            for i in plan.missing {
                ensure!(Instant::now() < deadline, "private replay upload expired");
                let (code, _, ready) =
                    self.request("PUT", Some(i), &bundle.packs[i].data, None, 0)?;
                if matches!(code, 409 | 502..=504) {
                    break;
                }
                ensure!(code == 204, "replay transfer refused (HTTP {code})");
                if ready {
                    return Ok(());
                }
            }
        }
        bail!("could not confirm private replay upload")
    }
    pub fn compiler(&self, id: &str) -> Result<()> {
        ensure!(super::valid_compiler(id), "invalid compiler identity");
        let (status, _, _) = self.request("PATCH", None, &[], Some(id), 0)?;
        ensure!(
            status == 204,
            "compiler observation refused (HTTP {status})"
        );
        Ok(())
    }
}
