use super::{Recipe, Root, api::Client, pack::Bundle};
use crate::{remote_backend, remote_hosted};
use anyhow::{Result, ensure};
use std::io::Read;
use std::path::Path;
use std::thread::JoinHandle;

/// Per-invocation, not inherited from whichever command started the daemon.
/// Nothing from this payload is forwarded over the worker link. Support
/// watches do not silently extend the lifetime of the approved inputs.
pub(crate) fn capture_scope() -> String {
    if !remote_hosted::records_enabled()
        || crate::support::watching()
        || (crate::support::active() && !super::active())
        || matches!(
            std::env::var("JUSTRUST_REPLAY").as_deref(),
            Ok("off" | "false" | "0")
        )
        || remote_backend::load() != Some(remote_backend::Backend::Hosted)
    {
        return String::new();
    }
    remote_hosted::creds()
        .ok()
        .filter(|c| {
            c.base == remote_hosted::DEFAULT_API_BASE
                && c.build_base == remote_hosted::DEFAULT_BUILD_BASE
        })
        .and_then(|c| c.dashboard_cache_scope())
        .unwrap_or_default()
}

/// Only fixed classifications escape the capture path. Never forward an IO
/// error (which can contain a customer path) or a failed HTTP response.
pub(crate) struct Capture(pub(super) Result<(Client, Bundle)>);
pub(crate) struct Upload {
    job: Option<JoinHandle<Result<Client>>>,
}
impl Capture {
    pub fn synced(
        scope: &[u8],
        id: &str,
        cwd: &Path,
        args: &[String],
        env: &[(String, String)],
        roots: &[Root<'_>],
        macos: bool,
    ) -> Self {
        Self((|| {
            let client = Client::current(id)?;
            ensure!(client.scope.as_bytes() == scope, "wrong replay account");
            let recipe = Recipe::new(
                if macos { "macos" } else { "linux" },
                args.to_vec(),
                env.iter().cloned().collect(),
            );
            let bundle = Bundle::synced(recipe, cwd, roots, client.key())?;
            Ok((client, bundle))
        })())
    }
    pub fn windows(id: &str, bundle: &serde_json::Value) -> Option<Self> {
        let scope = capture_scope();
        if scope.is_empty() {
            return None;
        }
        Some(Self((|| {
            let client = Client::current(id)?;
            ensure!(client.scope == scope, "wrong replay account");
            let bundle = Bundle::windows(bundle, client.key())?;
            Ok((client, bundle))
        })()))
    }
    pub fn upload(self) -> Upload {
        let job = self.0.ok().and_then(|(client, bundle)| {
            std::thread::Builder::new()
                .name("private-replay".into())
                .spawn(move || {
                    client.save(&bundle)?;
                    Ok(client)
                })
                .ok()
        });
        Upload { job }
    }
}
impl Upload {
    pub fn finish(self, toolchain: Option<&str>, release: Option<&str>) -> String {
        let Some(job) = self.job else {
            return "justrust: replay unavailable (sensitive, unsupported, oversized or changed inputs)\n".into();
        };
        let Ok(Ok(client)) = job.join() else {
            return "justrust: replay unavailable (private storage, admission or quota)\n".into();
        };
        let compiler = toolchain
            .filter(|t| super::valid_compiler(t))
            .map(str::to_owned)
            .or_else(|| {
                release
                    .filter(|r| super::stable_release(r))
                    .map(|r| format!("rustup-{r}"))
            });
        let mut message = format!("justrust replay-id: {}\n", client.id);
        if let Some(id) = compiler
            && let Err(e) = client.compiler(&id)
        {
            message.push_str(&format!(
                "justrust: {e}, replay retains project and environment pins\n"
            ));
        }
        message
    }
}

/// First bounded member of run-files on newer workers. No log or source
/// parsing and no second invocation of a compiler to infer its version.
pub(crate) fn observed_release(payload: &[u8]) -> Option<String> {
    let mut gz = flate2::read::GzDecoder::new(payload);
    let mut name = [0; 17];
    gz.read_exact(&mut name).ok()?;
    if &name != b"\x00\x00\x00\x0drustc-release" {
        return None;
    }
    let mut len = [0; 4];
    gz.read_exact(&mut len).ok()?;
    let len = u32::from_be_bytes(len) as usize;
    if len > 16 {
        return None;
    }
    let mut value = vec![0; len];
    gz.read_exact(&mut value).ok()?;
    String::from_utf8(value)
        .ok()
        .filter(|s| super::stable_release(s))
}
