//! Account-private replay of *compile inputs*, never of support permissions.
//! Capture happens at the synchronized submission boundary. No reconstruction
//! from a summary, current checkout, old target directory or live agent tree.
mod api;
mod capture;
mod pack;
#[cfg(test)]
mod tests;
use crate::{remote_backend, remote_build, remote_hosted};
use anyhow::{Context, Result, ensure};
pub(crate) use capture::{Capture, observed_release};
pub(crate) use pack::{Root, Transfer};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tempfile::TempDir;

#[derive(clap::Args)]
pub(crate) struct Opts {
    /// Private hosted build ID, including failed compilations.
    pub id: String,
    /// Verify all inputs and show a source-free receipt without building.
    #[arg(long, conflicts_with = "delete")]
    pub info: bool,
    /// Delete this build's replay snapshot, not its build record.
    #[arg(long)]
    pub delete: bool,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
struct Recipe {
    schema: u8,
    platform: String,
    client_version: String,
    cwd: String,
    roots: Vec<String>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    files: usize,
    bytes: u64,
}

pub(crate) fn stable_release(id: &str) -> bool {
    id.split('.').count() == 3
        && id
            .split('.')
            .all(|v| (1..=4).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit()))
}
fn valid_compiler(id: &str) -> bool {
    if let Some(r) = id.strip_prefix("rustup-") {
        return stable_release(r);
    }
    stable_release(id)
        || (["jr-", "nightly-", "beta-"]
            .iter()
            .any(|p| id.starts_with(p))
            && !id.bytes().any(|b| b.is_ascii_uppercase())
            && crate::toolchain::Spec::parse(id).is_ok_and(|s| s.id() == id))
}

// Reconstruct the exact *wire* allowlist. Never inherit an old session,
// account credential, workspace path or endpoint from a replay record.
fn controls(input: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut result: BTreeMap<_, _> = remote_build::forwarded_env(|k| input.get(k).cloned())
        .into_iter()
        .collect();
    for name in ["JCODE_SESSION_ID", "JUSTRUST_SLOT_SESSION"] {
        result.remove(name);
    }
    if let Some(mask) = input.get(crate::remote_proto::CLIENT_UMASK)
        && mask.len() == 4
        && mask.starts_with('0')
        && mask.bytes().all(|b| matches!(b, b'0'..=b'7'))
    {
        result.insert(crate::remote_proto::CLIENT_UMASK.into(), mask.clone());
    }
    result
}

fn compile_args(args: &[String]) -> Result<Vec<String>> {
    let sub = args.first().context("empty build command")?.as_str();
    ensure!(
        matches!(
            sub,
            "build"
                | "check"
                | "clippy"
                | "test"
                | "run"
                | "zigbuild"
                | "rustc"
                | crate::macos_link::ARG
        ),
        "not a replayable compilation"
    );
    let mut out = args.to_vec();
    if matches!(sub, "test" | "run") {
        if let Some(n) = out.iter().position(|s| s == "--") {
            out.truncate(n);
        }
        if sub == "run" {
            out[0] = "build".into();
        }
        ensure!(
            sub != "test" || !out.iter().any(|s| s == "--doc"),
            "doc tests cannot run in a compile-only replay"
        );
        if sub == "test" && !crate::remote_artifacts::test_no_run(&out) {
            out.insert(1, "--no-run".into());
        }
    }
    // The trailing delimiter introduces compiler arguments only. Never let
    // it smuggle a response file, secret or an arbitrary output path.
    if let Some(i) = out.iter().position(|s| s == "--") {
        ensure!(
            out[i + 1..].iter().all(|s| !s.starts_with(['@', '+'])
                && !s.starts_with("-o")
                && !matches!(
                    s.split('=').next(),
                    Some(
                        "--out-dir"
                            | "--config"
                            | "--token"
                            | "--password"
                            | "--secret"
                            | "--api-key"
                    )
                )),
            "unsafe compiler arguments"
        );
    }
    let mut opts = out.iter().skip(1).take_while(|s| s.as_str() != "--");
    while let Some(arg) = opts.next() {
        let (name, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        ensure!(
            !matches!(
                name,
                "--config"
                    | "--artifact-dir"
                    | "--out-dir"
                    | "--build-dir"
                    | "--lockfile-path"
                    | "--host-platform"
                    | "--platform"
                    | "--local"
                    | "--auto"
                    | "--remote"
                    | "--help"
                    | "-h"
                    | "--token"
                    | "--password"
                    | "--secret"
                    | "--api-key"
            ) && !arg.starts_with(['@', '+'])
                && !arg.starts_with("-C")
                && !arg.starts_with("-Z"),
            "unsafe build overrides"
        );
        if matches!(name, "--manifest-path" | "--target-dir") {
            let value = value
                .or_else(|| opts.next().map(String::as_str))
                .context("missing path")?;
            ensure!(
                !value.contains(['\\', ':'])
                    && !value.starts_with(['-', '@', '+'])
                    && value.split('/').all(|p| !matches!(p, ".." | ""))
                    && (name != "--target-dir" || Path::new(value).starts_with("target")),
                "non-relocatable build paths"
            );
        }
    }
    Ok(out)
}

impl Recipe {
    fn new(platform: &str, mut args: Vec<String>, env: BTreeMap<String, String>) -> Self {
        // Harness and executable arguments are never needed to compile, and
        // can contain user secrets. Preserve clippy/rustc compiler options.
        if matches!(args.first().map(String::as_str), Some("test" | "run"))
            && let Some(i) = args.iter().position(|a| a == "--")
        {
            args.truncate(i);
        }
        Self {
            schema: 1,
            platform: platform.into(),
            client_version: crate::update::VERSION.into(),
            cwd: String::new(),
            roots: vec![],
            args,
            env: controls(&env),
            files: 0,
            bytes: 0,
        }
    }
    fn validate(&self, key: &str) -> Result<()> {
        ensure!(
            self.schema == 1
                && stable_release(&self.client_version)
                && matches!(self.platform.as_str(), "linux" | "macos" | "windows")
                && self.files > 0
                && self.files <= 150_000
                && self.bytes <= 2 << 30
                && self.args.len() <= 2048,
            "invalid replay recipe"
        );
        pack::validate_dirs(self)?;
        compile_args(&self.args)?;
        ensure!(
            controls(&self.env) == self.env
                && self
                    .args
                    .iter()
                    .chain(self.env.values())
                    .all(|s| !s.contains('\0') && !pack::sensitive(s.as_bytes(), key))
                && !pack::sensitive(&serde_json::to_vec(self)?, key),
            "unsafe replay controls"
        );
        Ok(())
    }
    fn pin(&mut self, compiler: Option<&str>) -> Result<()> {
        if let Some(id) = compiler {
            ensure!(valid_compiler(id), "invalid compiler receipt");
            if let Some(rustup) = id.strip_prefix("rustup-") {
                self.env.insert("RUSTUP_TOOLCHAIN".into(), rustup.into());
            } else {
                self.env.insert("JUSTRUST_TOOLCHAIN".into(), id.into());
                self.env
                    .insert("JUSTRUST_TOOLCHAIN_REQUIRED".into(), "1".into());
            }
        }
        // A receipt cannot waive a license, enable downloads against today's
        // opt-out, or choose an alternate toolchain distribution on its own.
        for flag in [
            "JUSTRUST_ACCEPT_MICROSOFT_SDK_LICENSE",
            "JUSTRUST_INSTALL_LLVM_TOOLS",
            "JUSTRUST_TOOLCHAIN_DIST",
        ] {
            if let Some(value) = self.env.get(flag) {
                ensure!(
                    std::env::var(flag).as_ref() == Ok(value),
                    "replay requires the original explicit {flag} setting"
                );
            }
        }
        for (name, off) in [
            ("CARGO_NET_OFFLINE", "true"),
            ("RUSTUP_AUTO_INSTALL", "0"),
            ("JUSTRUST_TOOLCHAIN_AUTO_INSTALL", "0"),
        ] {
            if std::env::var(name).as_deref() == Ok(off) {
                self.env.insert(name.into(), off.into());
            }
        }
        Ok(())
    }
}

struct Binding {
    scope: String,
    recipe: Recipe,
    manifest: pack::FileList,
}
static BOUND: OnceLock<Binding> = OnceLock::new();
pub(crate) fn active() -> bool {
    BOUND.get().is_some()
}

pub(crate) fn verify_credentials(c: &remote_hosted::Creds) -> Result<()> {
    if let Some(b) = BOUND.get() {
        ensure!(
            c.dashboard_cache_scope().as_ref() == Some(&b.scope),
            "replay account or endpoint changed"
        );
    }
    Ok(())
}

pub(crate) fn verify_transport() -> Result<()> {
    if let Some(b) = BOUND.get() {
        ensure!(
            remote_backend::load() == Some(remote_backend::Backend::Hosted)
                && crate::hosted_worker::platform()? == b.recipe.platform
                && crate::route::mode() != crate::route::Mode::Off,
            "replay requires the original hosted platform, no local fallback"
        );
        remote_hosted::creds()?;
    }
    Ok(())
}

pub(crate) fn roots(cwd: &Path) -> Result<Option<Vec<PathBuf>>> {
    let Some(b) = BOUND.get() else {
        return Ok(None);
    };
    verify_transport()?;
    let mut base = cwd;
    if b.recipe.cwd != "." {
        ensure!(
            cwd.ends_with(&b.recipe.cwd),
            "incorrect replay working directory"
        );
        for _ in b.recipe.cwd.split('/') {
            base = base.parent().context("bad replay root")?;
        }
    }
    Ok(Some(vec![base.to_owned()]))
}

pub(crate) fn sync_request() -> Result<Vec<u8>> {
    let scope = capture::capture_scope();
    let Some(b) = BOUND.get() else {
        return Ok(scope.into_bytes());
    };
    Ok(serde_json::to_vec(&Transfer {
        scope: b.scope.clone(),
        retain: !scope.is_empty(),
        cwd: b.recipe.cwd.clone(),
        roots: b.recipe.roots.clone(),
        files: b.manifest.clone(),
    })?)
}

/// The Windows executor consumes a single JSON payload rather than daemon
/// frames. Use the same frozen file list, not a second source discovery.
pub(crate) fn windows_files(
    root: &Path,
    mut add: impl FnMut(&str, &[u8]) -> Result<()>,
) -> Result<bool> {
    let Some(b) = BOUND.get() else {
        return Ok(false);
    };
    verify_transport()?;
    ensure!(
        b.recipe.platform == "windows",
        "incorrect native replay transport"
    );
    pack::read_files(&b.manifest, root, |name, _, data| add(name, data))?;
    Ok(true)
}

pub(crate) fn env() -> Option<Vec<(String, String)>> {
    let b = BOUND.get()?;
    let mut controls = b.recipe.env.clone();
    controls.insert("JUSTRUST_JOIN".into(), "0".into());
    controls.insert("JUSTRUST_PEER_CACHE".into(), "0".into());
    Some(controls.into_iter().collect())
}

pub(crate) struct Replay {
    client: api::Client,
    index: api::Index,
    bundle: pack::Bundle,
}

impl Replay {
    pub fn load(id: &str) -> Result<Self> {
        let client = api::Client::current(id)?;
        let index = client.index()?;
        let bundle = client.fetch(&index)?;
        Ok(Self {
            client,
            index,
            bundle,
        })
    }
    fn info(&self) -> serde_json::Value {
        let recipe = &self.bundle.recipe;
        let target = crate::remote_artifacts::build_target(&recipe.args).filter(|s| {
            s.len() <= 80
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        });
        serde_json::json!({"schema":1,"run_id":self.client.id,"digest":self.index.digest(),"platform":recipe.platform,"files":recipe.files,"bytes":recipe.bytes,"expires_at":self.index.expires_at,"command":recipe.args[0],"target":target,"client_version":recipe.client_version,"compiler":self.index.compiler})
    }
    pub fn command(&self) -> Result<Vec<String>> {
        compile_args(&self.bundle.recipe.args)
    }
    pub fn linux(&self) -> bool {
        self.bundle.recipe.platform == "linux"
    }
    pub fn bind(&self) -> Result<()> {
        let mut recipe = self.bundle.recipe.clone();
        recipe.pin(self.index.compiler.as_deref())?;
        if self.index.compiler.is_none() {
            eprintln!(
                "justrust: no observed compiler version, using retained project and environment settings"
            );
        }
        ensure!(
            BOUND
                .set(Binding {
                    scope: self.client.scope.clone(),
                    manifest: self.bundle.manifest(self.client.key())?,
                    recipe
                })
                .is_ok(),
            "already replaying"
        );
        verify_transport()
    }
    pub fn materialize(&self) -> Result<(TempDir, PathBuf)> {
        verify_transport()?;
        let fresh = self.client.index()?;
        ensure!(
            fresh.parts == self.index.parts && fresh.compiler == self.index.compiler,
            "replay snapshot changed"
        );
        self.bundle
            .materialize(self.client.key())
            .map_err(|_| anyhow::anyhow!("could not safely restore replay inputs"))
    }
}

pub(crate) fn run(opts: Opts) -> Result<i32> {
    ensure!(
        crate::support::foreground(),
        "replay requires a direct foreground invocation"
    );
    if opts.delete {
        api::Client::current(&opts.id)?.delete()?;
        eprintln!("justrust: deleted private replay {}", opts.id);
        return Ok(0);
    }
    let replay = Replay::load(&opts.id)?;
    if opts.info {
        println!("{}", replay.info());
        return Ok(0);
    }
    let args = replay.command()?;
    let original = &replay.bundle.recipe.args;
    if replay.linux() {
        // The existing private Linux transport is credential-pinned, has no
        // watcher or speculative builds, and creates an isolated mirror. This
        // is only a transport pin: it does not open a support session.
        crate::support::bind_daemon()?;
    } else {
        let os = original[1..].iter().map(Into::into).collect::<Vec<_>>();
        ensure!(
            crate::hosted_worker::bind_request(&original[0], &os)?,
            "native replay requires a supported, explicitly targeted native build"
        );
    }
    replay.bind()?;
    let (temp, cwd) = replay.materialize()?;
    let previous = std::env::current_dir()?;
    eprintln!(
        "justrust: replaying {} on hosted {} (compile only, normal quota)",
        opts.id, replay.bundle.recipe.platform
    );
    std::env::set_current_dir(cwd)?;
    let result = remote_build::run_remote(&args[0], &args[1..], true);
    std::env::set_current_dir(previous)?;
    temp.close()?;
    let outcome = result?.map_err(|e| {
        anyhow::anyhow!(
            "hosted replay failed: {}",
            crate::nolocal::without_local_promise(&e.0)
        )
    })?;
    eprintln!("justrust: replay {} -> {}", opts.id, outcome.run_id);
    Ok(outcome.code)
}
