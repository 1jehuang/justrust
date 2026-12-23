//! Authenticated binary upload and JSON control messages. Never print an error
//! body, URL, header, invalid response field or transport error chain.

use super::{
    Job, MAX_ARTIFACT, Submission, TARGET, artifact::Download, lower_hex, unsafe_character,
};
use crate::remote_hosted::{self, Creds, DEFAULT_BUILD_BASE};
use anyhow::{Result, anyhow, bail, ensure};
use base64::prelude::*;
use serde::{Deserialize, de::DeserializeOwned};
use std::io::Read;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use ureq::{AsSendBody, RequestExt};

const JOBS: &str = "build/macos/jobs";
const TIMEOUT: &str = "managed Mac wait timed out, resume with `justrust macos wait ID`";
const TRANSPORT: &str =
    "managed Mac service could not be reached, check the job ID before resubmitting";

#[derive(Clone, Copy)]
pub(super) enum Action {
    Status,
    Poll,
    Cancel,
}

enum Reply<'a> {
    Preflight,
    Submission(&'a str),
    Job,
    Artifact,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    schema: u8,
    snapshot: u8,
    provider: String,
    target: String,
    policy_sha256: String,
}

pub(super) struct Client {
    agent: ureq::Agent,
    endpoint: String,
    auth: ureq::http::HeaderValue,
    deadline: Instant,
}

fn loopback(base: &str) -> bool {
    base.strip_prefix("http://")
        .and_then(|s| s.strip_suffix("/v1"))
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .is_some_and(|a| a.ip().is_loopback() && a.port() != 0)
}

impl Client {
    pub(super) fn from_env() -> Result<Self> {
        let creds = remote_hosted::creds().map_err(|_| anyhow!(
            "managed Mac jobs require valid hosted credentials and endpoint settings. Run `justrust login`"
        ))?;
        let production = creds.build_base == DEFAULT_BUILD_BASE;
        let client = Self::new(creds)?;
        // A local fixture must supply its own explicit test credential. Never
        // send a saved account login to a loopback service via a base override.
        ensure!(
            production || std::env::var("JCODE_API_KEY").as_deref() == Ok(client.key()),
            "loopback Mac job tests require an explicit JCODE_API_KEY"
        );
        Ok(client)
    }

    pub(super) fn new(creds: Creds) -> Result<Self> {
        let production = creds.build_base == DEFAULT_BUILD_BASE;
        ensure!(
            production || loopback(&creds.build_base),
            "managed Mac jobs require the official hosted build endpoint"
        );
        let auth = creds.authorization_header();
        ensure!(
            auth.to_str().is_ok_and(|s| s.len() > "Bearer ".len()),
            "invalid hosted credential"
        );
        let agent = ureq::Agent::config_builder()
            .https_only(production)
            .proxy(None)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_resolve(Some(Duration::from_secs(5)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .new_agent();
        Ok(Self {
            agent,
            endpoint: creds.url(JOBS),
            auth,
            deadline: Instant::now() + Duration::from_secs(20 * 60),
        })
    }

    pub(super) fn key(&self) -> &str {
        &self.auth.to_str().expect("validated header")["Bearer ".len()..]
    }

    pub(super) fn safe_text(&self, s: &str) -> String {
        let mut out = String::new();
        for c in s.replace(self.key(), "[redacted]").chars() {
            if unsafe_character(c) && c != '\n' {
                out.extend(c.escape_default());
            } else {
                out.push(c);
            }
        }
        out
    }

    pub(super) fn pause(&self, duration: Duration) -> Result<()> {
        ensure!(
            self.deadline.saturating_duration_since(Instant::now()) > duration,
            TIMEOUT
        );
        std::thread::sleep(duration);
        Ok(())
    }

    pub(super) fn preflight(&self) -> Result<String> {
        let policy: Policy = self.request("", None, Reply::Preflight)?;
        ensure!(
            policy.schema == 1
                && policy.snapshot == 2
                && policy.provider == "nomac"
                && policy.target == TARGET
                && lower_hex(&policy.policy_sha256, 64),
            "unsupported managed Mac capability or policy, no source uploaded"
        );
        Ok(policy.policy_sha256)
    }

    pub(super) fn submit(&self, submission: &Submission<'_>, gzip: &[u8]) -> Result<Job> {
        let metadata = BASE64_STANDARD.encode(serde_json::to_vec(submission)?);
        ensure!(
            metadata.len() <= 4096 && gzip.len() == submission.source_size,
            "invalid Mac job metadata"
        );
        self.request("", Some(gzip), Reply::Submission(&metadata))
    }

    pub(super) fn job(&self, id: &str, action: Action) -> Result<Job> {
        match action {
            Action::Status => self.request(&format!("/{id}"), None, Reply::Job),
            Action::Poll => self.request(&format!("/{id}/poll"), Some(b"{}"), Reply::Job),
            Action::Cancel => self.request(&format!("/{id}/cancel"), Some(b"{}"), Reply::Job),
        }
    }

    pub(super) fn download(&self, id: &str) -> Result<Download> {
        self.request(&format!("/{id}/artifact"), None, Reply::Artifact)
    }

    fn request<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&[u8]>,
        reply: Reply<'_>,
    ) -> Result<T> {
        let limit = match reply {
            Reply::Preflight => 4096,
            Reply::Job | Reply::Submission(_) => 512 << 10,
            Reply::Artifact => MAX_ARTIFACT / 3 * 4 + 1024,
        };
        // All operations are idempotent for the same ID. Reuse the original
        // bytes, including ID, source and policy, after an ambiguous failure.
        for attempt in 0..=2 {
            let timeout =
                self.deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(
                        if matches!(reply, Reply::Submission(_)) {
                            180
                        } else {
                            45
                        },
                    ));
            ensure!(!timeout.is_zero(), TIMEOUT);
            let mut bytes = body.unwrap_or_default();
            let mut empty = ();
            let mut request = ureq::http::Request::builder()
                .method(if body.is_some() { "POST" } else { "GET" })
                .uri(format!("{}{path}", self.endpoint))
                .header("Authorization", self.auth.clone())
                .header("X-Justrust-Client-Version", env!("CARGO_PKG_VERSION"))
                .header("Accept", "application/json");
            if matches!(reply, Reply::Preflight) {
                request = request.header("X-Justrust-Mac-Snapshot", "2");
            }
            let request = if let Reply::Submission(metadata) = reply {
                // The source is the entire fixed-length request body. The service
                // can stream it to private storage without a second base64 copy.
                request
                    .header("Content-Type", "application/octet-stream")
                    .header("X-Justrust-Mac-Job", metadata)
            } else {
                request.header("Content-Type", "application/json")
            }
            .body(if body.is_some() {
                bytes.as_body()
            } else {
                empty.as_body()
            })
            .map_err(|_| anyhow!("invalid managed Mac request"))?;
            let delay = Duration::from_secs(1 << attempt);
            let mut response = match request
                .with_agent(&self.agent)
                .configure()
                .timeout_global(Some(timeout))
                .run()
            {
                Ok(response) => response,
                Err(_) if attempt < 2 => {
                    self.pause(delay)?;
                    continue;
                }
                Err(_) => bail!(TRANSPORT),
            };
            let status = response.status().as_u16();
            if matches!(status, 429 | 502..=504) && attempt < 2 {
                let retry = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or_default();
                if retry <= 30 {
                    self.pause(Duration::from_secs(retry).max(delay))?;
                    continue;
                }
            }
            if status != 200
                && !(status == 202 && matches!(reply, Reply::Job | Reply::Submission(_)))
            {
                let reason = match status {
                    300..=399 => "redirect refused",
                    401 => "sign in again with `justrust login`",
                    402 => "check your hosted build quota",
                    403 => {
                        "managed Mac jobs need explicit account authorization and policy approval"
                    }
                    404 => "job not found for this account or managed Mac service unavailable",
                    409 => "job or policy conflict, check the job ID before resubmitting",
                    413 => {
                        "source snapshot too large, exclude non-build files in .justrustignore and review with justrust macos check --dry-run"
                    }
                    429 => "rate limited, try again later",
                    _ => "service unavailable or request rejected",
                };
                bail!("managed Mac jobs (HTTP {status}): {reason}");
            }
            let mut payload = Vec::new();
            if response
                .body_mut()
                .as_reader()
                .take(limit as u64 + 1)
                .read_to_end(&mut payload)
                .is_err()
            {
                if attempt < 2 {
                    self.pause(delay)?;
                    continue;
                }
                bail!(TRANSPORT);
            }
            ensure!(payload.len() <= limit, "oversized managed Mac response");
            return serde_json::from_slice(&payload)
                .map_err(|_| anyhow!("invalid managed Mac JSON response"));
        }
        bail!(TRANSPORT)
    }
}
