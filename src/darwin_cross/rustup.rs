//! A project rustup pin controls Rust, not whether cc-rs should use Linux gcc
//! for a macOS target. Never replace that pin or borrow another compiler's std.
use crate::{record, route, toolchain};
use anyhow::{Context, Result, ensure};
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, PartialEq, Eq)]
enum Policy {
    Custom,
    InstalledOnly,
    Automatic,
}

fn policy(
    cwd: &Path,
    cargo_home: Option<&Path>,
    target: &str,
    set: impl Fn(&str) -> bool,
) -> Policy {
    if set("JUSTRUST_TOOLCHAIN") || !toolchain::rustup_project(cwd, set("RUSTUP_TOOLCHAIN")) {
        return Policy::Custom;
    }
    let suffix = target.replace('-', "_");
    let linker = format!("CARGO_TARGET_{}_LINKER", suffix.to_ascii_uppercase());
    let mut keys = vec![
        "RUSTC".to_owned(),
        "CARGO_BUILD_RUSTC".into(),
        "SDKROOT".into(),
        "COREAUDIO_SDK_PATH".into(),
        linker,
    ];
    for tool in ["CC", "CXX", "AR"] {
        keys.push(tool.to_owned());
        keys.push(format!("{tool}_{target}"));
        keys.push(format!("{tool}_{suffix}"));
        keys.push(format!("TARGET_{tool}"));
    }
    if keys.iter().any(|key| set(key)) {
        return Policy::Custom;
    }
    let mut offline = false;
    let compatible = route::cargo_configs_allow(cwd, cargo_home, |config| {
        offline |= config
            .get("net")
            .and_then(|n| n.get("offline"))
            .and_then(|v| v.as_bool())
            == Some(true);
        let custom_linker = config
            .get("target")
            .and_then(|t| t.as_table())
            .is_some_and(|table| {
                table.iter().any(|(name, entry)| {
                    (name == target || name.starts_with("cfg(")) && entry.get("linker").is_some()
                })
            });
        !custom_linker
            && config.get("build").and_then(|b| b.get("rustc")).is_none()
            && !config.get("env").is_some_and(|vars| {
                vars.get("RUSTUP_TOOLCHAIN").is_some()
                    || vars.get("RUSTUP_HOME").is_some()
                    || keys.iter().any(|k| vars.get(k).is_some())
            })
    });
    if !compatible {
        Policy::Custom
    } else if offline {
        Policy::InstalledOnly
    } else {
        Policy::Automatic
    }
}

// Do not mutate linked/custom toolchains, or an arbitrary compiler that
// happens to have a version-shaped directory name.
fn distribution<'a>(root: &'a Path, home: &Path) -> Option<&'a str> {
    let name = root.file_name()?.to_str()?;
    let channel = name.strip_suffix(toolchain::TARGET)?.strip_suffix('-')?;
    (toolchain::rustup_channel(channel)
        && root.parent()? == home.join("toolchains")
        && root.symlink_metadata().ok()?.is_dir()
        && root.join("lib/rustlib/multirust-config.toml").is_file())
    .then_some(name)
}

/// Return the selected prefix and whether missing cross tools can be fetched.
pub(super) fn sysroot(
    cmd: &mut Command,
    target: &str,
    args: &[OsString],
) -> Result<Option<(PathBuf, bool)>> {
    let cwd = env::current_dir()?;
    let home = |name, default| {
        env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(default)))
    };
    let cargo = home("CARGO_HOME", ".cargo");
    let policy = policy(&cwd, cargo.as_deref(), target, |name| {
        env::var_os(name).is_some()
    });
    if policy == Policy::Custom {
        return Ok(None);
    }
    let Some(rustup) = home("RUSTUP_HOME", ".rustup") else {
        return Ok(None);
    };
    // Ask the proxy in Cargo's working directory, not the machine default.
    let install = policy == Policy::Automatic
        && !matches!(
            env::var("JUSTRUST_TOOLCHAIN_AUTO_INSTALL").as_deref(),
            Ok("0" | "off" | "no" | "false")
        )
        && env::var_os("RUSTUP_AUTO_INSTALL").is_none_or(|v| v != "0")
        && !matches!(env::var("CARGO_NET_OFFLINE").as_deref(), Ok("true" | "1"))
        && !args
            .iter()
            .take_while(|s| *s != "--")
            .any(|s| s == "--offline" || s == "--frozen");
    let mut probe = Command::new("rustc");
    if let Some(channel) = args
        .first()
        .filter(|s| s.as_encoded_bytes().starts_with(b"+"))
    {
        probe.arg(channel);
    }
    if !install {
        probe.env("RUSTUP_AUTO_INSTALL", "0");
        cmd.env("RUSTUP_AUTO_INSTALL", "0");
    }
    let output = probe.args(["--print", "sysroot"]).output()?;
    if !output.status.success() {
        return Ok(None); // Let Cargo report the project's original rustup error.
    }
    let root = PathBuf::from(std::str::from_utf8(&output.stdout)?.trim());
    let Some(name) = distribution(&root, &rustup) else {
        return Ok(None);
    };
    let lib = root.join("lib/rustlib").join(target).join("lib");
    if !record::builds_std(args) && !record::has_core_in(&lib) {
        ensure!(
            install,
            "{name} lacks {target} and automatic installation is disabled"
        );
        let status = Command::new("rustup")
            .args(["target", "add", "--toolchain", name, target])
            .status()
            .context("installing the selected rustup target")?;
        ensure!(
            status.success() && record::has_core_in(&lib),
            "could not install {target} for {name}"
        );
    }
    Ok(Some((root, install)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const ARM: &str = "aarch64-apple-darwin";

    #[test]
    fn project_compiler_is_not_a_cross_tools_opt_out() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let cwd = root.join("nested");
        fs::create_dir(&cwd)?;
        let use_tools = |key: &str| policy(&cwd, None, ARM, |k| k == key) == Policy::Automatic;
        assert!(!use_tools(""));
        assert!(use_tools("RUSTUP_TOOLCHAIN"));
        fs::write(root.join("rust-toolchain"), "1.100.0")?;
        assert!(use_tools(""));
        for key in [
            "JUSTRUST_TOOLCHAIN",
            "RUSTC",
            "CC",
            "SDKROOT",
            "CC_aarch64-apple-darwin",
            "AR_aarch64_apple_darwin",
            "TARGET_CXX",
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER",
        ] {
            assert!(!use_tools(key), "{key}");
        }
        let config = root.join(".cargo/config.toml");
        fs::create_dir(root.join(".cargo"))?;
        for text in [
            "[target.aarch64-apple-darwin]\nlinker='custom'",
            "[target.'cfg(target_os = \"macos\")']\nlinker='custom'",
            "[build]\nrustc='custom'",
            "[env]\nRUSTUP_TOOLCHAIN='nightly'",
            "[env]\nCC_aarch64_apple_darwin='custom'",
            "include='other.toml'",
            "[broken",
        ] {
            fs::write(&config, text)?;
            assert_eq!(policy(&cwd, None, ARM, |_| false), Policy::Custom, "{text}");
        }
        fs::write(&config, "[net]\noffline=true")?;
        assert_eq!(policy(&cwd, None, ARM, |_| false), Policy::InstalledOnly);
        fs::write(
            &config,
            "[target.x86_64-unknown-linux-gnu]\nlinker='custom'",
        )?;
        assert!(use_tools(""));
        fs::write(root.join("justrust.toml"), "[toolchain]\nchannel='system'")?;
        assert!(!use_tools(""));
        Ok(())
    }

    #[test]
    fn only_matching_rustup_distributions_can_gain_a_target() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        let installed = home.join("toolchains");
        for channel in [
            "stable",
            "1.100",
            "1.100.0",
            "stable-2026-10-08",
            "nightly-2026-10-08",
            "custom",
            "1.100-custom",
            "jr-0123456789ab",
        ] {
            let name = format!("{channel}-{}", toolchain::TARGET);
            let path = installed.join(&name);
            fs::create_dir_all(path.join("lib/rustlib"))?;
            assert_eq!(distribution(&path, home), None);
            fs::write(path.join("lib/rustlib/multirust-config.toml"), "")?;
            assert_eq!(
                distribution(&path, home).is_some(),
                !matches!(channel, "custom" | "1.100-custom" | "jr-0123456789ab")
            );
            assert_eq!(distribution(&path, &home.join("elsewhere")), None);
        }
        let linked = installed.join(format!("beta-{}", toolchain::TARGET));
        symlink(
            installed.join(format!("stable-{}", toolchain::TARGET)),
            &linked,
        )?;
        assert_eq!(distribution(&linked, home), None);
        Ok(())
    }

    #[test]
    fn provision_exact_pin_and_recheck_target() -> Result<()> {
        const CHILD: &str = "JUSTRUST_TEST_DARWIN_RUSTUP_ROOT";
        if let Some(prefix) = env::var_os(CHILD) {
            let root = PathBuf::from(prefix);
            let select = |args: &[OsString]| sysroot(&mut Command::new("cargo"), ARM, args);
            if env::var_os("JUSTRUST_TOOLCHAIN").is_some() {
                assert_eq!(select(&[])?, None);
                assert!(!Path::new("probed").exists());
                return Ok(());
            }
            for flag in ["--offline", "--frozen"] {
                let mut cargo = Command::new("cargo");
                let error = sysroot(&mut cargo, ARM, &[flag.into()]).unwrap_err();
                assert!(error.to_string().contains("installation is disabled"));
                assert!(
                    cargo
                        .get_envs()
                        .any(|(k, v)| k == "RUSTUP_AUTO_INSTALL" && v == Some("0".as_ref()))
                );
                assert_eq!(fs::read_to_string("probed")?.trim(), "0");
            }
            assert_eq!(select(&["-Zbuild-std".into()])?, Some((root.clone(), true)));
            assert!(!Path::new("installed").exists());
            assert!(select(&[]).is_err(), "rustup success without libcore");
            fs::write("allow", "")?;
            assert_eq!(
                select(&["--".into(), "--offline".into()])?,
                Some((root.clone(), true))
            );
            fs::remove_file("rustup")?;
            assert_eq!(select(&["--offline".into()])?, Some((root, false)));
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let name = format!("1.100.0-{}", toolchain::TARGET);
        let prefix = tmp.path().join(".rustup/toolchains").join(&name);
        let lib = prefix.join("lib/rustlib");
        fs::create_dir_all(lib.join(ARM).join("lib"))?;
        fs::write(lib.join("multirust-config.toml"), "")?;
        let other = tmp.path().join(format!(
            ".rustup/toolchains/stable-{}/lib/rustlib/{ARM}/lib",
            toolchain::TARGET
        ));
        fs::create_dir_all(&other)?;
        fs::write(other.join("libcore-other.rlib"), "")?;
        fs::write(
            tmp.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel='1.100.0'",
        )?;
        let script = |file: &str, text: &str| -> Result<()> {
            let path = tmp.path().join(file);
            fs::write(&path, format!("#!/bin/sh\nset -eu\n{text}\n"))?;
            Ok(fs::set_permissions(
                path,
                fs::Permissions::from_mode(0o700),
            )?)
        };
        script(
            "rustc",
            &format!(
                "test \"$*\" = '--print sysroot'\necho \"${{RUSTUP_AUTO_INSTALL-default}}\" > probed\necho \"${CHILD}\""
            ),
        )?;
        script(
            "rustup",
            &format!(
                "test \"$*\" = 'target add --toolchain {name} {ARM}'\n: > installed\nif test -f allow; then : > \"${CHILD}/lib/rustlib/{ARM}/lib/libcore-test.rlib\"; fi"
            ),
        )?;
        for system in [true, false] {
            let mut child = Command::new(env::current_exe()?);
            child
                .args([
                    "--exact",
                    "darwin_cross::rustup::tests::provision_exact_pin_and_recheck_target",
                ])
                .env_clear()
                .env("HOME", tmp.path())
                .env("PATH", tmp.path())
                .env(CHILD, &prefix)
                .current_dir(tmp.path());
            if system {
                child.env("JUSTRUST_TOOLCHAIN", "system");
            }
            let out = crate::test_fork::output_fresh(|| child.output())?;
            assert!(out.status.success(), "{out:?}");
            assert_eq!(tmp.path().join("installed").exists(), !system);
        }
        Ok(())
    }
}
