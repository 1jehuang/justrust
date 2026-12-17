//! Build ordinary macOS targets on a Linux agent, without Xcode or a Mac.
//!
//! rustc drives the selected compiler's own Mach-O LLD, not a host C driver.
//! Zig ships the libSystem interface as one text stub. Expose only that stub
//! at the conventional Darwin library names. In particular, no pretending to
//! provide Apple frameworks or allowing unresolved imports at runtime.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

// From the archive pinned by release_tools. A change to the ABI interface
// requires a conscious update, including the Cargo linker fingerprint below.
const LIBSYSTEM_SHA256: &str = "6675883e06f43ed434f632d9a4d259cfa5e2c91368a024b4ecbf75295686bf1a";
const LIBS: &[&str] = &["System", "c", "m", "pthread", "dl"];

pub(crate) fn apply(
    cmd: &mut Command,
    tc: &crate::toolchain::Toolchain,
    target: &str,
) -> Result<()> {
    let lld = tc
        .dir
        .join("lib/rustlib")
        .join(crate::toolchain::TARGET)
        .join("bin/rust-lld");
    ensure!(lld.is_file(), "missing Mach-O linker in {}", tc.id);
    let tools = crate::release_tools::ensure()?;
    let zig = tools
        .get(1)
        .context("missing pinned Zig directory")?
        .canonicalize()?;
    let metadata = zig.join("lib/libc/darwin");
    let stub = fs::read(metadata.join("libSystem.tbd")).context("missing Zig libSystem stub")?;
    ensure!(
        format!("{:x}", Sha256::digest(&stub)) == LIBSYSTEM_SHA256,
        "unexpected libSystem stub in pinned Zig {}",
        crate::release_tools::ZIG_VERSION
    );
    let root = prepare(
        &zig,
        &lld.canonicalize()?,
        &stub,
        std::env::var_os("MACOSX_DEPLOYMENT_TARGET").as_deref(),
    )?;
    configure(cmd, target, &root);
    crate::darwin_cc::apply(cmd, target, &zig)
}

fn configure(cmd: &mut Command, target: &str, root: &Path) {
    let key = target.replace('-', "_").to_ascii_uppercase();
    cmd.env(format!("CARGO_TARGET_{key}_LINKER"), root.join("rust-lld"))
        .env("SDKROOT", root)
        .env("JUSTRUST_LINKER", "off");
}

fn prepare(
    zig: &Path,
    lld: &Path,
    stub: &[u8],
    deployment: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    // Cargo fingerprints the linker path, but rustc does not record changes
    // to MACOSX_DEPLOYMENT_TARGET in dep-info. Separate even warm artifacts.
    let mut hash = Sha256::new();
    hash.update(lld.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(stub);
    if let Some(version) = deployment {
        hash.update([1]);
        hash.update(version.as_encoded_bytes());
    }
    let parent = zig.join("justrust-darwin-v1");
    fs::create_dir_all(&parent)?;
    let root = parent.join(format!("{:x}", hash.finalize()));
    if !root.try_exists()? {
        let stage = parent.join(format!(
            ".stage-{}-{}",
            std::process::id(),
            crate::record::new_run_id()
        ));
        fs::create_dir(&stage)?;
        let res = (|| -> Result<()> {
            let lib = stage.join("usr/lib");
            fs::create_dir_all(&lib)?;
            let system = lib.join("libSystem.tbd");
            fs::write(&system, stub)?;
            for name in &LIBS[1..] {
                fs::hard_link(&system, lib.join(format!("lib{name}.tbd")))?;
            }
            fs::copy(
                zig.join("lib/libc/darwin/SDKSettings.json"),
                stage.join("SDKSettings.json"),
            )?;
            symlink(lld, stage.join("rust-lld"))?;
            if let Err(error) = fs::rename(&stage, &root)
                && !root.is_dir()
            {
                return Err(error.into());
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(&stage);
        res?;
    }
    ensure!(
        fs::read_link(root.join("rust-lld"))? == lld,
        "unexpected Darwin linker"
    );
    let lib = root.join("usr/lib");
    for name in LIBS {
        let path = lib.join(format!("lib{name}.tbd"));
        ensure!(
            path.symlink_metadata()?.is_file() && fs::read(&path)? == stub,
            "invalid macOS library interface: {}",
            path.display()
        );
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_scoped_linker_with_versioned_and_verified_stubs() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("jr-darwin-{}", crate::record::new_run_id()));
        let metadata = dir.join("lib/libc/darwin");
        fs::create_dir_all(&metadata)?;
        fs::write(metadata.join("SDKSettings.json"), "{}")?;
        let lld = dir.join("compiler/rust-lld");
        let make = |version: &str| prepare(&dir, &lld, b"ABI", Some(version.as_ref()));
        let root = make("11.0")?;
        assert_eq!(root, make("11.0")?);
        assert_ne!(root, make("12.3")?);
        assert_ne!(root, prepare(&dir, &lld, b"other", Some("11.0".as_ref()))?);
        let mut cmd = Command::new("cargo");
        configure(&mut cmd, "aarch64-apple-darwin", &root);
        let vars: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            vars[std::ffi::OsStr::new("CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER")],
            Some(root.join("rust-lld").as_os_str())
        );
        assert_eq!(vars.len(), 3);
        assert!(!root.join("System/Library/Frameworks").exists());
        fs::write(root.join("usr/lib/libc.tbd"), b"tampered")?;
        assert!(make("11.0").is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
