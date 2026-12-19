//! The caller chooses a Cargo target, never a hosted machine. Portable work
//! stays on the ordinary fleet. Only an explicitly remote operation needing
//! a native runtime/toolchain can pin a different transport for this process.
use crate::remote_backend::{self, Backend};
use crate::remote_windows::{MACOS_TARGET, TARGET as WINDOWS_TARGET};
use anyhow::{Result, bail, ensure};
use std::ffi::OsString;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Native {
    Macos,
    Windows,
}

static NATIVE: OnceLock<Native> = OnceLock::new();
static NATIVE_LOGIN: OnceLock<String> = OnceLock::new();

pub(crate) fn macos() -> bool {
    NATIVE.get() == Some(&Native::Macos)
}

/// Never let a login change during packaging attach a native request to
/// another account's lease. The digest includes both service endpoints.
pub(crate) fn pin_admission(creds: &crate::remote_hosted::Creds) -> Result<()> {
    if NATIVE.get().is_some() {
        let scope = creds
            .dashboard_cache_scope()
            .ok_or_else(|| anyhow::anyhow!("missing native login"))?;
        ensure!(
            NATIVE_LOGIN.get_or_init(|| scope.clone()) == &scope,
            "native login changed before admission"
        );
    }
    Ok(())
}

pub(crate) fn verify_login(creds: &crate::remote_hosted::Creds) -> Result<()> {
    if let Some(scope) = NATIVE_LOGIN.get() {
        ensure!(
            creds.dashboard_cache_scope().as_ref() == Some(scope),
            "native account or service changed after admission, retry the command"
        );
    }
    Ok(())
}

pub(crate) fn platform() -> Result<&'static str> {
    let Some(worker) = NATIVE.get() else {
        return Ok("linux");
    };
    ensure!(
        remote_backend::load() == Some(Backend::Hosted) && !crate::support::active(),
        "native operation requires the original hosted backend"
    );
    Ok(match worker {
        Native::Macos => "macos",
        Native::Windows => "windows",
    })
}

fn native_for(sub: &str, args: &[OsString]) -> Option<Native> {
    match (sub, crate::remote_artifacts::build_target(args)?) {
        // Building a Mac test executable does not require executing it.
        ("test", MACOS_TARGET)
            if !args
                .iter()
                .take_while(|a| *a != "--")
                .any(|a| a == "--no-run") =>
        {
            Some(Native::Macos)
        }
        // MSVC cross-release builds keep the existing SDK consent path.
        ("check" | "clippy" | "test", WINDOWS_TARGET) => Some(Native::Windows),
        _ => None,
    }
}

/// Run before reuse, prediction or admission. Neither a saved setting nor an
/// environment variable can affect the transport, including in subprocesses.
pub(crate) fn bind_request(sub: &str, args: &[OsString]) -> Result<bool> {
    let Some(worker) = native_for(sub, args) else {
        return Ok(false);
    };
    if remote_backend::load() != Some(Backend::Hosted)
        || std::env::var_os(crate::route::ON_AGENT).is_some()
    {
        return Ok(false);
    }
    // A remembered request could predate a switch from SSH to hosted.
    // Never spend a native admission on a daemon prediction.
    if crate::buildd::is_guess() {
        std::process::exit(crate::buildd::GUESS_DROPPED);
    }
    ensure!(
        !crate::support::active() && NATIVE.set(worker).is_ok(),
        "worker already bound"
    );
    Ok(true)
}

/// Only the credential-scoped Mac daemon inherits a native binding. Check the
/// actual credential again here, not just the shape of the scope argument.
pub(crate) fn bind_mac_daemon(scope: &str) -> Result<()> {
    ensure!(
        remote_backend::load() == Some(Backend::Hosted)
            && !crate::support::active()
            && crate::remote_hosted::native_scope()? == scope
            && *NATIVE.get_or_init(|| Native::Macos) == Native::Macos,
        "macOS hosted credentials or backend changed while starting the daemon"
    );
    Ok(())
}

/// Reject old selectors locally. Silently discarding `--host-platform macos`
/// without a target could otherwise return a Linux executable. Arguments after
/// Cargo's separator belong to the application or test harness.
pub(crate) fn reject_overrides(args: &[OsString]) -> Result<()> {
    let mut opts = args.iter().take_while(|a| *a != "--");
    while let Some(arg) = opts.next() {
        let mut parts = arg.as_encoded_bytes().splitn(2, |b| *b == b'=');
        let Some(flag @ (b"--host-platform" | b"--platform")) = parts.next() else {
            continue;
        };
        let value = parts
            .next()
            .or_else(|| opts.next().map(|s| s.as_encoded_bytes()));
        let hint = match value {
            Some(b"macos") => "For Apple Silicon, use --target aarch64-apple-darwin.",
            Some(b"windows") => "For Windows x64, use --target x86_64-pc-windows-msvc.",
            _ => "Use --target on the build command to select the output platform.",
        };
        bail!(
            "JustRust chooses the hosted worker automatically. Remove {}. {hint}",
            String::from_utf8_lossy(flag)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(sub: &str, args: &[&str]) -> Option<Native> {
        native_for(sub, &args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn portable_targets_do_not_select_native_workers() {
        for triple in [MACOS_TARGET, "x86_64-apple-darwin", "x86_64-pc-windows-gnu"] {
            let joined = format!("--target={triple}");
            for sub in ["build", "check", "clippy", "zigbuild"] {
                assert_eq!(worker(sub, &["--target", triple, "--release"]), None);
                assert_eq!(worker(sub, &[&joined]), None);
            }
            assert_eq!(worker("test", &[&joined, "--no-run"]), None);
            assert_eq!(
                worker("test", &["--no-run", "--target", triple, "--", "case"]),
                None
            );
        }
        assert_eq!(
            worker("build", &["--target", WINDOWS_TARGET, "--release"]),
            None
        );
    }

    #[test]
    fn only_exact_native_operations_pin_a_transport() {
        let arm = "--target=aarch64-apple-darwin";
        let windows = "--target=x86_64-pc-windows-msvc";
        for args in [
            vec![arm],
            vec!["--target", MACOS_TARGET, "--", "--no-run", windows],
        ] {
            assert_eq!(worker("test", &args), Some(Native::Macos));
        }
        for sub in ["check", "clippy", "test"] {
            assert_eq!(worker(sub, &[windows]), Some(Native::Windows));
        }
        for args in [
            vec![],
            vec!["--target"],
            vec!["--", arm],
            vec![arm, arm],
            vec![arm, "--target"],
            vec![arm, windows],
            vec!["--target-dir", MACOS_TARGET],
            vec!["--target=x86_64-apple-darwin"],
        ] {
            assert_eq!(worker("test", &args), None, "{args:?}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn windows_transport_stays_with_the_admitted_account() {
        use crate::remote_hosted as hosted;
        use std::fs;
        // The binding belongs to the process. Exercise the real config loader
        // without changing any other test's environment or authority.
        const FIXTURE: &str = "JUSTRUST_TEST_WINDOWS_LOGIN";
        if std::env::var_os(FIXTURE).is_none() {
            let home = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hosted_worker::tests::windows_transport_stays_with_the_admitted_account",
                    "--nocapture",
                ])
                .env_clear()
                .env(FIXTURE, home.path())
                .env("JCODE_HOME", home.path())
                .env("JUSTRUST_HOME", home.path())
                .env("JUSTRUST_HOST_PLATFORM", "macos")
                .output()
                .unwrap();
            assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                "{out:?}"
            );
            return;
        }
        let file = hosted::env_file_path().unwrap();
        assert!(file.starts_with(std::env::var_os(FIXTURE).unwrap()));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let login = |name: &str| fs::write(&file, format!("JCODE_API_KEY={name}\n")).unwrap();
        remote_backend::save(&Backend::Hosted).unwrap();
        assert!(bind_request("check", &["--target=x86_64-pc-windows-msvc".into()]).unwrap());
        assert_eq!(platform().unwrap(), "windows");
        login("first");
        let original = hosted::creds().unwrap();
        let first_dir = hosted::dir().unwrap();
        login("second");
        let other = hosted::creds().unwrap();
        assert_ne!(first_dir, hosted::dir().unwrap());
        login("first");
        pin_admission(&original).unwrap();
        assert!(pin_admission(&other).is_err());
        login("second");
        assert!(hosted::creds().is_err());
        assert!(hosted::dir().is_err());
        login("first");
        assert_eq!(hosted::dir().unwrap(), first_dir);
        remote_backend::save(&Backend::Aws).unwrap();
        assert!(platform().is_err());
        assert!(hosted::dir().is_err());
    }

    #[test]
    fn no_machine_selection_before_cargo_separator() {
        for flag in ["--host-platform", "--platform"] {
            for value in ["linux", "windows", "macos", "", "not-a-worker"] {
                let pair = [flag.into(), value.into()];
                let joined = format!("{flag}={value}");
                assert!(reject_overrides(&pair).is_err());
                assert!(reject_overrides(&[joined.clone().into()]).is_err());
                assert!(reject_overrides(&["--".into(), joined.into()]).is_ok());
            }
        }
        assert!(reject_overrides(&["--host-platform".into()]).is_err());
        assert!(reject_overrides(&["--host-platform-extra".into()]).is_ok());
    }
}
