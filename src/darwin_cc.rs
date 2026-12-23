//! Compile C dependencies with the pinned Zig, independently of rustc's Darwin linker.
use anyhow::{Context, Result, bail, ensure};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn publish(dir: &Path, name: &str, script: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    if fs::symlink_metadata(&path).is_ok_and(|m| {
        m.is_file() && m.permissions().mode() & 0o7777 == 0o700 && m.len() == script.len() as u64
    }) && fs::read(&path).is_ok_and(|bytes| bytes == script.as_bytes())
    {
        return Ok(path);
    }

    // Never truncate a running wrapper or follow a pre-existing temporary symlink.
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let tmp = dir.join(format!(".{name}-{}-{nonce}", std::process::id()));
    let mut file = fs::File::create_new(&tmp)?;
    let result = (|| {
        file.write_all(script.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
        drop(file);
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result?;
    Ok(path)
}

/// Only the two target-specific cc-rs spellings are set. Host build dependencies
/// and rustc keep their own compiler, linker and SDK settings.
pub(crate) fn apply(cmd: &mut Command, target: &str, root: &Path) -> Result<()> {
    // Zig otherwise selects generic Armv8, unlike clang and rustc on macOS.
    // Match their Apple Silicon baseline, but let explicit -mcpu flags win.
    let (arch, cpu, major, minor) = match target {
        "aarch64-apple-darwin" => ("aarch64", " -mcpu=apple_m1", 11, 0),
        "x86_64-apple-darwin" => ("x86_64", "", 10, 12),
        _ => bail!("unsupported pinned Darwin C target: {target}"),
    };
    let dir = std::path::absolute(root)?.join(format!("cc-{target}"));
    if let Err(err) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && err.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(err).with_context(|| format!("creating {}", dir.display()));
    }
    let metadata = dir.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o022 == 0,
        "unsafe Darwin C wrapper directory: {}",
        dir.display()
    );

    // Use the wrapper's absolute location, not PATH or shell-interpolated paths.
    // Keep Zig's libc headers and add only the pinned target framework path.
    // Read deployment at execution time (including Cargo [env]) and mirror rustc's
    // floors. Zig 0.13 uses the last -target, overriding cc-rs's Apple Clang
    // --target=arm64-apple-macosx etc. without re-parsing arbitrary arguments.
    let cc = format!(
        r#"#!/bin/sh
unset SDKROOT ZIG_LIB_DIR ZIG_LIBC
version=${{MACOSX_DEPLOYMENT_TARGET:-{major}.{minor}}}
case "$version" in
    *[!0-9.]*|.*|*..*|*.|*.*.*.*) echo "invalid MACOSX_DEPLOYMENT_TARGET: $version" >&2; exit 1 ;;
    *.*) ;;
    *) version=$version.0 ;;
esac
major=${{version%%.*}}
rest=${{version#*.}}
if [ "$major" -lt {major} ] || {{ [ "$major" -eq {major} ] && [ "${{rest%%.*}}" -lt {minor} ]; }}; then
    version={major}.{minor}
fi
exec "${{0%/*}}/../../../zig" cc{cpu} "$@" -F"${{0%/*}}/../System/Library/Frameworks" -target "{arch}-macos.$version"
"#
    );
    let cxx = publish(&dir, "c++", &cc.replace(" cc ", " c++ "))?;
    let cc = publish(&dir, "cc", &cc)?;
    let ar = publish(
        &dir,
        "ar",
        "#!/bin/sh\nexec \"${0%/*}/../../../zig\" ar \"$@\"\n",
    )?;
    for (name, path) in [("CC", cc), ("CXX", cxx), ("AR", ar)] {
        cmd.env(format!("{name}_{target}"), &path)
            .env(format!("{name}_{}", target.replace('-', "_")), path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn fixture() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("justrust Darwin's Zig {nonce}"));
        fs::create_dir(&dir).unwrap();
        publish(
            &dir,
            "zig",
            "#!/bin/sh\nprintf '%s\\n' \"${SDKROOT-unset}\" \"$@\"\n",
        )
        .unwrap();
        let root = dir.join("justrust-darwin-v2/test");
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn run(cmd: &mut Command) -> String {
        let out = crate::test_fork::output_fresh(|| cmd.output()).unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn only_target_c_uses_zig_headers_and_rust_deployment_floor() {
        let dir = fixture();
        for (arch, clang, floor) in [("aarch64", "arm64", "11.0"), ("x86_64", "x86_64", "10.12")] {
            let target = format!("{arch}-apple-darwin");
            let suffix = target.replace('-', "_");
            let linker = format!("CARGO_TARGET_{}_LINKER", suffix.to_ascii_uppercase());
            let mut cargo = Command::new("cargo");
            cargo.env(&linker, "/rust-lld").env("SDKROOT", "/link/sdk");
            apply(&mut cargo, &target, &dir).unwrap();
            let vars: std::collections::BTreeMap<_, _> = cargo
                .get_envs()
                .map(|(k, v)| (k.to_str().unwrap().to_owned(), v.unwrap()))
                .collect();
            assert_eq!(vars.len(), 8); // No host, PATH or global CC/AR changes.
            assert_eq!(vars[&linker], "/rust-lld");
            assert_eq!(vars["SDKROOT"], "/link/sdk");
            for tool in ["CC", "AR", "CXX"] {
                assert_eq!(
                    vars[&format!("{tool}_{target}")],
                    vars[&format!("{tool}_{suffix}")]
                );
            }
            let flag = format!("--target={clang}-apple-macosx");
            let cpu = if arch == "aarch64" {
                "-mcpu=apple_m1\n"
            } else {
                ""
            };
            let mut cc = Command::new(vars[&format!("CC_{target}")]);
            cc.env("SDKROOT", "/link/sdk")
                .env_remove("MACOSX_DEPLOYMENT_TARGET")
                .args([flag.as_str(), "-c", "input file.c"]);
            for (deployment, expected) in [
                (None, floor),
                (Some("10.7"), floor),
                (Some("12"), "12.0"),
                (Some("13.2.1"), "13.2.1"),
            ] {
                if let Some(version) = deployment {
                    cc.env("MACOSX_DEPLOYMENT_TARGET", version);
                }
                assert_eq!(
                    run(&mut cc),
                    format!(
                        "unset\ncc\n{cpu}{flag}\n-c\ninput file.c\n-F{}/cc-{target}/../System/Library/Frameworks\n-target\n{arch}-macos.{expected}\n",
                        dir.display()
                    )
                );
            }
            let mut cxx = Command::new(vars[&format!("CXX_{target}")]);
            cxx.arg("-mcpu=baseline");
            assert!(run(&mut cxx).starts_with(&format!("unset\nc++\n{cpu}-mcpu=baseline\n")));
            let mut ar = Command::new(vars[&format!("AR_{target}")]);
            ar.env("SDKROOT", "/link/sdk")
                .args(["cq", "lib name.a", "input file.o"]);
            assert_eq!(
                run(&mut ar),
                "/link/sdk\nar\ncq\nlib name.a\ninput file.o\n"
            );
        }
        fs::remove_dir_all(dir.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn wrappers_are_reused_but_not_redirected() {
        let dir = fixture();
        let mut cmd = Command::new("cargo");
        assert!(apply(&mut cmd, "../other", &dir).is_err());
        let target = "aarch64-apple-darwin";
        apply(&mut cmd, target, &dir).unwrap();
        let path = dir.join(format!("cc-{target}/cc"));
        let before = fs::metadata(&path).unwrap();
        apply(&mut cmd, target, &dir).unwrap();
        assert_eq!(before.ino(), fs::metadata(&path).unwrap().ino());
        let moved = dir.join("elsewhere");
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        apply(&mut cmd, target, &dir).unwrap();
        assert!(!path.is_symlink());
        assert_eq!(fs::read(&path).unwrap(), fs::read(&moved).unwrap());
        let wrappers = path.parent().unwrap();
        let other = dir.join("other");
        fs::rename(wrappers, &other).unwrap();
        symlink(&other, wrappers).unwrap();
        assert!(apply(&mut cmd, target, &dir).is_err());
        fs::remove_dir_all(dir.parent().unwrap().parent().unwrap()).unwrap();
    }
}
