//! No data plane and no command channel. Only a project-local approval can
//! supply a target, arguments, source and a bounded retry allowance.
use super::approval::{Approval, hex};
use super::{Target, now};
use crate::remote_hosted::{self, Creds, DEFAULT_API_BASE, DEFAULT_BUILD_BASE};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;
use std::time::Duration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Status {
    schema: u8,
    id: String,
    target: Target,
    expires_at: u64,
    pub enabled: bool,
    retries: u8,
    pub claimed: u8,
    pub requested: u8,
    pub claim: Option<u8>,
}

impl Status {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self> {
        let s: Self =
            serde_json::from_slice(bytes).map_err(|_| anyhow!("invalid support response"))?;
        ensure!(
            s.schema == 1
                && hex(&s.id, 32)
                && s.retries <= 5
                && s.claimed <= s.requested
                && s.requested <= s.retries
                && s.requested <= s.claimed + 1
                && s.expires_at > now()
                && s.expires_at <= now() + 3660,
            "invalid or expired support response"
        );
        Ok(s)
    }

    pub(super) fn check(&self, a: &Approval, after: Option<u8>) -> Result<()> {
        ensure!(
            self.id == a.id
                && self.target == a.target
                && self.expires_at == a.expires_at
                && self.retries == a.retries,
            "support response does not match this approval"
        );
        match (after, self.claim) {
            (None, None) => Ok(()),
            (Some(n), None) if self.claimed == n => Ok(()),
            (Some(n), Some(k))
                if self.enabled
                    && n < a.retries
                    && k == n + 1
                    && k == self.claimed
                    && k == self.requested =>
            {
                Ok(())
            }
            _ => bail!("unexpected retry number, not repeating this build"),
        }
    }
}

pub(super) struct Client {
    agent: ureq::Agent,
    auth: ureq::http::HeaderValue,
    pub scope: String,
}

impl Client {
    pub fn current() -> Result<Self> {
        Self::new(remote_hosted::creds().context("support requires a signed-in hosted account")?)
    }

    pub(super) fn new(c: Creds) -> Result<Self> {
        ensure!(
            c.base == DEFAULT_API_BASE && c.build_base == DEFAULT_BUILD_BASE,
            "support requires the official hosted endpoints"
        );
        let scope = c
            .dashboard_cache_scope()
            .context("missing hosted credential")?;
        let auth = c.authorization_header();
        ensure!(auth.to_str().is_ok(), "invalid hosted credential");
        let agent = ureq::Agent::config_builder()
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(8)))
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .new_agent();
        Ok(Self { agent, auth, scope })
    }

    pub fn key(&self) -> &str {
        &self.auth.to_str().expect("validated credential")["Bearer ".len()..]
    }

    // Never retry a start or reconstruct a permission from a lost poll.
    // Untrusted error bodies and transport errors are not diagnostics.
    fn post(&self, body: Value, empty: bool) -> Result<Option<Status>> {
        let mut response = self
            .agent
            .post(format!("{DEFAULT_BUILD_BASE}/build/support"))
            .header("Authorization", self.auth.clone())
            .header("Content-Type", "application/json")
            .header("X-Justrust-Client-Version", env!("CARGO_PKG_VERSION"))
            .send(serde_json::to_vec(&body)?.as_slice())
            .map_err(|_| anyhow!("support service unavailable, no automatic retry"))?;
        match response.status().as_u16() {
            404 => Ok(None),
            204 if empty => Ok(None),
            200 if !empty => {
                let mut bytes = Vec::new();
                response
                    .body_mut()
                    .as_reader()
                    .take(2049)
                    .read_to_end(&mut bytes)
                    .map_err(|_| anyhow!("incomplete support response"))?;
                ensure!(bytes.len() <= 2048, "oversized support response");
                Ok(Some(Status::parse(&bytes)?))
            }
            code => bail!("hosted support request refused (HTTP {code})"),
        }
    }

    pub fn start(&self, target: Target, retries: u8) -> Result<Approval> {
        let s = self
            .post(
                json!({"schema":1,"action":"start","target":target,"retries":retries}),
                false,
            )?
            .context("hosted support unavailable")?;
        ensure!(
            s.target == target
                && s.retries == retries
                && s.enabled
                && s.requested == 0
                && s.claim.is_none(),
            "unexpected initial support policy"
        );
        Ok(Approval {
            id: s.id,
            target,
            retries,
            expires_at: s.expires_at,
            scope: self.scope.clone(),
        })
    }

    pub fn status(&self, a: &Approval, after: Option<u8>) -> Result<Option<Status>> {
        ensure!(
            a.scope == self.scope,
            "this approval belongs to a different login"
        );
        let body = match after {
            Some(n) => json!({"schema":1,"action":"poll","id":a.id,"after":n}),
            None => json!({"schema":1,"action":"status","id":a.id}),
        };
        let status = self.post(body, false)?;
        if let Some(s) = &status {
            s.check(a, after)?;
        }
        Ok(status)
    }

    pub fn stop(&self, a: &Approval) -> Result<()> {
        ensure!(a.scope == self.scope, "login changed");
        self.post(json!({"schema":1,"action":"stop","id":a.id}), true)?;
        Ok(())
    }

    pub fn report(
        &self,
        a: &Approval,
        attempt: Option<u8>,
        command: &str,
        outcome: &super::Outcome,
    ) -> Result<()> {
        ensure!(a.scope == self.scope, "login changed");
        self.post(
            json!({"schema":1,"action":"report","id":a.id,"attempt":attempt,"command":command,
            "run_id":outcome.id,"exit":outcome.exit.clamp(0,255),"category":outcome.category,
            "version":env!("CARGO_PKG_VERSION")}),
            true,
        )?;
        Ok(())
    }
}
