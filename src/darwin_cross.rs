//! Build ordinary macOS targets on a Linux agent, without Xcode or a Mac.
//!
//! rustc drives the selected compiler's own Mach-O LLD, not a host C driver.
//! Zig provides Darwin libc. Our independently specified framework subset
//! supplies only allowlisted imports and declarations, never an Apple SDK.
mod interfaces;
mod rustup;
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
    pinned: Option<&crate::toolchain::Toolchain>,
    target: &str,
    args: &[std::ffi::OsString],
) -> Result<()> {
    let (sysroot, allow_install) = match pinned {
        Some(tc) => (tc.dir.clone(), true),
        None => match rustup::sysroot(cmd, target, args)? {
            Some(selection) => selection,
            None => return Ok(()),
        },
    };
    let lld = sysroot
        .join("lib/rustlib")
        .join(crate::toolchain::TARGET)
        .join("bin/rust-lld");
    ensure!(
        lld.is_file(),
        "missing Mach-O linker in {}",
        sysroot.display()
    );
    let tools = crate::release_tools::ensure_with_install(allow_install)?;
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
    crate::darwin_cc::apply(cmd, target, &root)
}

fn configure(cmd: &mut Command, target: &str, root: &Path) {
    let key = target.replace('-', "_").to_ascii_uppercase();
    cmd.env(format!("CARGO_TARGET_{key}_LINKER"), root.join("rust-lld"))
        .env("SDKROOT", root)
        // coreaudio-sys asks xcrun instead of reading SDKROOT. Give its
        // bindgen invocation the same verified -isysroot as the linker,
        // without changing global clang flags for other build scripts.
        .env("COREAUDIO_SDK_PATH", root)
        .env("JUSTRUST_LINKER", "off");
}

fn prepare(
    zig: &Path,
    lld: &Path,
    stub: &[u8],
    deployment: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    let settings = fs::read(zig.join("lib/libc/darwin/SDKSettings.json"))?;
    // New paths invalidate both the Cargo linker fingerprint and cc-rs's
    // rerun-if-env-changed tracking, even with warm caches or old clients.
    let files = interfaces::files();
    let mut hash = Sha256::new();
    for bytes in [
        lld.as_os_str().as_encoded_bytes(),
        stub,
        &settings,
        include_bytes!("darwin_cc.rs"),
    ] {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    for (name, data) in &files {
        hash.update(name);
        hash.update([0]);
        hash.update((data.len() as u64).to_le_bytes());
        hash.update(data);
    }
    if let Some(version) = deployment {
        hash.update([1]);
        hash.update(version.as_encoded_bytes());
    }
    let parent = zig.join("justrust-darwin-v2");
    fs::create_dir_all(&parent)?;
    ensure!(
        parent.symlink_metadata()?.is_dir(),
        "redirected Darwin tool store"
    );
    let root = parent.join(format!("{:x}", hash.finalize()));
    if !root.try_exists()? {
        let stage = tempfile::Builder::new()
            .prefix(".stage-")
            .tempdir_in(&parent)?;
        for (name, data) in &files {
            let path = stage.path().join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, data)?;
        }
        let lib = stage.path().join("usr/lib");
        let system = lib.join("libSystem.tbd");
        fs::write(&system, stub)?;
        for name in &LIBS[1..] {
            fs::hard_link(&system, lib.join(format!("lib{name}.tbd")))?;
        }
        fs::write(stage.path().join("SDKSettings.json"), &settings)?;
        symlink(lld, stage.path().join("rust-lld"))?;
        // Another build may publish the identical SDK concurrently. Validate
        // the winner in either case. TempDir only removes a losing stage.
        if let Err(error) = fs::rename(stage.path(), &root)
            && !root.is_dir()
        {
            return Err(error.into());
        }
    }
    ensure!(
        root.symlink_metadata()?.is_dir() && fs::read_link(root.join("rust-lld"))? == lld,
        "unexpected Darwin linker or root"
    );
    let mut expected: std::collections::BTreeMap<PathBuf, &[u8]> = files
        .iter()
        .map(|(name, data)| (PathBuf::from(name), data.as_slice()))
        .collect();
    for name in LIBS {
        expected.insert(format!("usr/lib/lib{name}.tbd").into(), stub);
    }
    verify(&root, Path::new("usr"), &mut expected)?;
    verify(&root, Path::new("System"), &mut expected)?;
    let metadata = root.join("SDKSettings.json");
    ensure!(
        expected.is_empty()
            && metadata.symlink_metadata()?.is_file()
            && fs::read(metadata)? == settings,
        "incomplete Darwin tool interfaces"
    );
    Ok(root)
}

// Validate the entire linker search tree, not just the known files. Otherwise
// a stray dylib, framework or symlink could take precedence over a pinned stub.
fn verify(
    root: &Path,
    dir: &Path,
    expected: &mut std::collections::BTreeMap<PathBuf, &[u8]>,
) -> Result<()> {
    let full = root.join(dir);
    ensure!(
        full.symlink_metadata()?.is_dir() && expected.keys().any(|p| p.starts_with(dir)),
        "unexpected macOS framework directory: {}",
        dir.display()
    );
    for entry in fs::read_dir(full)? {
        let entry = entry?;
        let name = dir.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            verify(root, &name, expected)?;
        } else {
            let bytes = expected
                .remove(&name)
                .context("unexpected file in macOS framework search path")?;
            ensure!(
                entry.file_type()?.is_file()
                    && entry.metadata()?.len() == bytes.len() as u64
                    && fs::read(entry.path())? == bytes,
                "invalid macOS interface: {}",
                name.display()
            );
        }
    }
    Ok(())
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
        assert_eq!(vars.len(), 4);
        assert_eq!(
            vars[std::ffi::OsStr::new("COREAUDIO_SDK_PATH")],
            Some(root.as_os_str())
        );
        for name in ["AudioUnit", "CoreAudio"] {
            let dir = root.join(format!("System/Library/Frameworks/{name}.framework"));
            assert!(dir.join(format!("Headers/{name}.h")).is_file());
            assert!(dir.join(format!("{name}.tbd")).is_file());
        }
        let fw = root.join("System/Library/Frameworks/CoreFoundation.framework");
        let tbd = fw.join("CoreFoundation.tbd");
        let api = fs::read_to_string(&tbd)?;
        assert!(api.contains("_CFAbsoluteTimeGetCurrent"));
        assert!(api.contains("CoreFoundation.framework/Versions/A/CoreFoundation"));
        assert!(fs::read_to_string(fw.join("Headers/CoreFoundation.h"))?.contains("CFStringRef"));
        fs::write(fw.join("CoreFoundation"), "untracked dylib")?;
        assert!(make("11.0").is_err());
        fs::remove_file(fw.join("CoreFoundation"))?;
        fs::write(&tbd, "tampered")?;
        assert!(make("11.0").is_err());
        fs::write(&tbd, api)?;
        let header = fw.join("Headers/CFBase.h");
        let saved = fs::read(&header)?;
        fs::remove_file(&header)?;
        symlink(&tbd, &header)?;
        assert!(make("11.0").is_err());
        fs::remove_file(&header)?;
        fs::write(header, saved)?;
        assert_eq!(make("11.0")?, root);
        fs::write(root.join("usr/lib/libc.tbd"), b"tampered")?;
        assert!(make("11.0").is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
