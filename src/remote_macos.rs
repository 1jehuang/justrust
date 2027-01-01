//! Executing explicitly targeted Mac tests requires a native runtime.
//! The guest image is prepared before a reservation. No source or tools are
//! installed by this preflight and an unavailable Mac never becomes Linux.
use crate::remote_backend::{Backend, Target};
use crate::remote_windows::MACOS_TARGET;
use anyhow::{Context, Result, ensure};
use std::ffi::OsString;
use std::process::Stdio;

pub(crate) fn selected() -> bool {
    // Never enter the Linux bootstrap on a backend/credential lookup error.
    crate::hosted_worker::macos()
}

pub(crate) fn preflight(sub: &str, args: &[String]) -> Result<Option<String>> {
    if crate::hosted_worker::platform()? != "macos" {
        return Ok(None);
    }
    ensure!(
        crate::remote_backend::load() == Some(Backend::Hosted),
        "native macOS execution requires the hosted backend"
    );
    validate(
        sub,
        args,
        std::env::var_os("CARGO_BUILD_TARGET"),
        cfg!(all(target_os = "macos", target_arch = "aarch64")) || crate::replay::active(),
    )?;
    Ok(Some(crate::remote_hosted::native_scope()?))
}

fn validate(
    sub: &str,
    args: &[String],
    env_target: Option<OsString>,
    apple_silicon: bool,
) -> Result<()> {
    ensure!(
        matches!(sub, "check" | "test" | "clippy" | "build"),
        "native macOS workers support check, test, clippy and build"
    );
    let os: Vec<_> = args.iter().map(OsString::from).collect();
    let targets = crate::record::requested_targets(&os, None);
    ensure!(
        targets.len() <= 1
            && targets.iter().all(|t| t == MACOS_TARGET)
            && (targets.len() == 1 || env_target.is_none()),
        "native macOS workers require one native Apple Silicon target; unset CARGO_BUILD_TARGET or use --target {MACOS_TARGET}"
    );
    let mut opts = args.iter().take_while(|a| a.as_str() != "--");
    let tests = sub == "test" && opts.clone().any(|a| a == "--no-run");
    ensure!(
        !tests || apple_silicon,
        "returning native Mac test executables requires an Apple Silicon Mac"
    );
    let artifacts = sub == "build" || tests;
    ensure!(
        !artifacts || apple_silicon || !targets.is_empty(),
        "request --target {MACOS_TARGET} explicitly to return Mac binaries to a different host"
    );
    ensure!(
        !opts.any(|a| a == "--config"
            || a.starts_with("--config=")
            || (artifacts && (a == "--target-dir" || a.starts_with("--target-dir=")))),
        "native macOS builds cannot apply arbitrary --config or return artifacts from a custom --target-dir"
    );
    Ok(())
}

pub(crate) fn verify_scope(scope: Option<&str>) -> Result<()> {
    let current = crate::hosted_worker::platform()?;
    ensure!(
        (current == "macos") == scope.is_some(),
        "host platform changed during admission"
    );
    if let Some(authorized) = scope {
        ensure!(
            crate::remote_backend::load() == Some(Backend::Hosted)
                && crate::remote_hosted::native_scope()? == authorized,
            "macOS account, service or backend changed during admission; retry the build"
        );
    }
    Ok(())
}

// Use only the reviewed image's agent. Never run the Linux bootstrap, rsync
// a workstation checkout, install an arbitrary release or ask for sudo.
pub(crate) fn agent_word() -> &'static str {
    r#""$(if [ "$(id -un)" = jrbuild ]; then printf %s /usr/local/bin/justrust; else printf %s "$HOME/.cargo/bin/justrust"; fi)""#
}

pub(crate) fn check_agent(t: &Target) -> Result<()> {
    let guest = t.dest.starts_with("jrbuild@macos-");
    let script = format!(
        r#"set -e
export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
[ "$(uname -sm)" = 'Darwin arm64' ]
[ "$(id -u)" != 0 ]
[ -x {agent} ]
command -v cargo >/dev/null
command -v rsync >/dev/null
rustc -vV | grep -qx 'host: aarch64-apple-darwin'
xcrun --sdk macosx --show-sdk-path >/dev/null
{guest_check}"#,
        agent = agent_word(),
        guest_check = if guest {
            "[ \"$(id -un)\" = jrbuild ] && [ \"$(stat -f '%u' /usr/local/bin/justrust)\" = 0 ] && [ ! -w /usr/local/bin/justrust ] && rsync --secluded-args --version >/dev/null"
        } else {
            "[ \"$(id -un)\" != jrbuild ]"
        }
    );
    let status = t
        .command()
        .arg(script)
        .stdin(Stdio::null())
        .status()
        .context("checking preinstalled native Mac tools")?;
    ensure!(
        status.success(),
        "native Mac builder is missing its expected user, SDK, agent, rsync or arm64 compiler; refusing to install or upload tools"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn check(sub: &str, args: &[&str], env_target: Option<&str>, native: bool) -> bool {
        let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        validate(sub, &args, env_target.map(Into::into), native).is_ok()
    }
    #[test]
    fn macos_accepts_native_execution_without_linux_fallback() {
        for sub in ["check", "clippy", "test", "build"] {
            assert!(check(sub, &[], None, true));
            assert!(check(sub, &["--target", MACOS_TARGET], None, false));
            assert!(!check(
                sub,
                &["--target=x86_64-pc-windows-msvc"],
                None,
                true
            ));
            assert!(!check(sub, &[], Some("x86_64-unknown-linux-gnu"), true));
            assert!(!check(
                sub,
                &["--target", MACOS_TARGET, "--target", MACOS_TARGET],
                None,
                true
            ));
            assert!(!check(
                sub,
                &["--config=build.target='wasm32-unknown-unknown'"],
                None,
                true
            ));
        }
        assert!(check(
            "test",
            &["--", "--target", "not-cargo", "--no-run"],
            None,
            false
        ));
        assert!(!check("run", &[], None, true));
    }
    #[test]
    fn macos_requires_explicit_target_when_returning_foreign_executables() {
        assert!(!check("test", &["--no-run"], None, false));
        assert!(!check("build", &["--release"], None, false));
        assert!(check(
            "build",
            &["--target=aarch64-apple-darwin"],
            None,
            false
        ));
        assert!(!check("build", &["--target-dir", "out"], None, true));
    }
}
