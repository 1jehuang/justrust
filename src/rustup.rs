//! Avoid re-entering rustup for every local command when the installed
//! *default* toolchain and its exact launch environment have been observed.
//! This is not a toolchain resolver. Unknown versions/layouts, any override
//! and missing evidence all launch the user's original proxy as usual.

use crate::{depcache::H128, paths, sys};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const LOADER: &str = if cfg!(target_os = "macos") {
    "DYLD_FALLBACK_LIBRARY_PATH"
} else {
    "LD_LIBRARY_PATH"
};
const VARS: [&str; 7] = [
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "RUSTUP_TOOLCHAIN_SOURCE",
    "RUST_RECURSION_COUNT",
    "PATH",
    LOADER,
];

// The cache contains neither commands nor environment values. Only paths
// derived anew from rustup's controls can be selected. Replacing a proxy,
// Cargo or rustc (including preserving mtime) needs fresh evidence.
fn observation(proxy: &Path, cargo: &Path, env: &[OsString]) -> Option<String> {
    let mut h = H128::new();
    for p in [
        proxy.with_file_name("rustup"),
        cargo.to_owned(),
        cargo.with_file_name("rustc"),
    ] {
        let m = p.symlink_metadata().ok()?;
        if !m.is_file() || !sys::is_executable(&p) {
            return None;
        }
        // Cargo and rustc may both be links to a policy *script* named
        // rustup. Its extra environment changes must never be discarded.
        let mut magic = [0; 4];
        std::io::Read::read_exact(&mut fs::File::open(&p).ok()?, &mut magic).ok()?;
        if !matches!(
            &magic,
            b"\x7fELF" | b"\xcf\xfa\xed\xfe" | b"\xca\xfe\xba\xbe"
        ) {
            return None;
        }
        h.field(p.as_os_str().as_encoded_bytes());
        for value in [
            m.dev(),
            m.ino(),
            m.len(),
            m.ctime() as u64,
            m.ctime_nsec() as u64,
            m.mtime() as u64,
            m.mtime_nsec() as u64,
        ] {
            h.field(&value.to_le_bytes());
        }
    }
    for v in env {
        h.field(v.as_encoded_bytes());
    }
    Some(h.hex())
}

/// Called only by a confirmed Rustup shim answering its parent Cargo's
/// ordinary -vV probe. A configured wrapper is not evidence. A PID-scoped
/// receipt cannot be confused with another Cargo started by this run.
pub(crate) fn observe(dir: &Path, parent: u32) -> Option<()> {
    if std::env::var_os("RUSTUP_TOOLCHAIN_SOURCE")? != "default" {
        return None;
    }
    let proxy = PathBuf::from(std::env::var_os("JUSTRUST_REAL_RUSTC")?);
    let cargo = PathBuf::from(std::env::var_os("CARGO")?);
    let values = VARS
        .iter()
        .map(std::env::var_os)
        .collect::<Option<Vec<_>>>()?;
    let value = observation(&proxy, &cargo, &values)?;
    let receipt = dir.join(format!(".selector-{parent}"));
    if !receipt.exists() {
        fs::write(receipt, value).ok()?;
    }
    Some(())
}

// An empty, single-use ticket for the original child only. Merely seeing
// `cargo` in a process name or inheriting a run directory is not evidence.
fn print_ticket(dir: &Path, p: &crate::procfs::ProcStat, expected: &str) -> Option<PathBuf> {
    (p.start_ticks != 0).then(|| {
        dir.join(format!(
            ".host-print-{}-{}-{}-{expected}",
            p.ppid, p.pid, p.start_ticks
        ))
    })
}

pub(crate) fn consume_host_print(
    dir: &Path,
    parent: &crate::procfs::ProcStat,
    proxy: &Path,
    cargo: &Path,
    env: &[(OsString, OsString)],
) -> Option<()> {
    if parent.comm != "cargo"
        || env.iter().any(|(k, _)| {
            blocked(k)
                && !VARS.iter().any(|v| k.as_os_str() == OsStr::new(v))
                && k != "RUSTC"
                && k != "JUSTRUST_REAL_RUSTC"
        })
    {
        return None;
    }
    let values = VARS
        .into_iter()
        .map(|name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
        .collect::<Option<Vec<_>>>()?;
    let expected = observation(proxy, cargo, &values)?;
    if fs::read_to_string(dir.join(format!(".selector-{}", parent.pid))).ok()? != expected {
        return None;
    }
    fs::rename(
        print_ticket(dir, parent, &expected)?,
        dir.join(format!(".used-host-print-{}", parent.pid)),
    )
    .ok()
}

pub(crate) struct DefaultCargo {
    exe: PathBuf,
    env: [OsString; 7],
    memo: PathBuf,
    expected: String,
    binding: String,
}

impl DefaultCargo {
    pub(crate) fn select(proxy: &Path, rustc: &Path, args: &[OsString]) -> Option<Self> {
        if !crate::depcache::enabled()
            || !supported(args)
            || std::env::vars_os().any(|(k, _)| blocked(&k))
        {
            return None;
        }
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let cargo_home = std::env::var_os("CARGO_HOME").map(PathBuf::from);
        let rustup = std::env::var_os("RUSTUP_HOME").map(PathBuf::from);
        let cwd = std::env::current_dir().ok()?;
        let path = std::env::var_os("PATH")?;
        let memo = paths::cache_root()?.join("rustup-default-v1");
        Self::at(proxy, rustc, &cwd, &home, cargo_home, rustup, &path, memo)
    }

    #[allow(clippy::too_many_arguments)]
    fn at(
        proxy: &Path,
        rustc: &Path,
        cwd: &Path,
        home: &Path,
        cargo_home: Option<PathBuf>,
        rustup: Option<PathBuf>,
        path: &OsStr,
        memo: PathBuf,
    ) -> Option<Self> {
        // The same projected environment can come from different proxy
        // inputs (e.g. an unset CARGO_HOME or a PATH with bin prepended).
        // A receipt vouches only for the inputs it actually saw. Keep one
        // bounded memo even when a caller changes PATH frequently.
        let mut binding = H128::new();
        binding.field(home.as_os_str().as_encoded_bytes());
        binding.field(&[cargo_home.is_some() as u8, rustup.is_some() as u8]);
        binding.field(path.as_encoded_bytes());
        let cargo_home = cargo_home.unwrap_or_else(|| home.join(".cargo"));
        let rustup = rustup.unwrap_or_else(|| home.join(".rustup"));
        let bin = proxy.parent()?;
        if !home.is_absolute()
            || !cargo_home.is_absolute()
            || !rustup.is_absolute()
            || !bin.is_absolute()
            || proxy.file_name()? != "cargo"
            || rustc != bin.join("rustc")
            || (bin != cargo_home.join("bin") && bin != rustup.parent()?.join(".cargo/bin"))
            || !paths::is_rustup_proxy(proxy)
            || !paths::is_rustup_proxy(rustc)
        {
            return None;
        }
        let absent = |p: PathBuf| matches!(p.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        let clean = |dir: &Path| absent(dir.join("config")) && absent(dir.join("config.toml"));
        if !clean(&cargo_home)
            || !cwd.ancestors().all(|dir| {
                absent(dir.join("rust-toolchain"))
                    && absent(dir.join("rust-toolchain.toml"))
                    && clean(&dir.join(".cargo"))
            })
        {
            return None;
        }
        let file = rustup.join("settings.toml");
        let info = file.symlink_metadata().ok()?;
        if !info.is_file() || info.len() > 65536 {
            return None;
        }
        let contents = fs::read_to_string(file).ok()?;
        binding.field(contents.as_bytes());
        let settings: toml::Table = toml::from_str(&contents).ok()?;
        let toolchain = settings.get("default_toolchain")?.as_str()?;
        if toolchain != format!("stable-{}", crate::toolchain::TARGET)
            || settings.get("version")?.as_str()? != "12"
            || !settings.get("overrides")?.as_table()?.is_empty()
            || !settings.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "version" | "profile" | "default_toolchain" | "overrides"
                )
            })
            || !matches!(
                settings.get("profile")?.as_str()?,
                "default" | "minimal" | "complete"
            )
        {
            return None;
        }
        let root = rustup.join("toolchains").join(toolchain);
        for dir in [root.as_path(), &root.join("bin"), &root.join("lib")] {
            if !dir.symlink_metadata().ok()?.is_dir() {
                return None;
            }
        }
        let exe = root.join("bin/cargo");
        let cb = cargo_home.join("bin");
        let path = if std::env::split_paths(path).any(|d| d == cb) {
            path.to_owned()
        } else {
            std::env::join_paths(std::iter::once(cb).chain(std::env::split_paths(path))).ok()?
        };
        let mut loader = vec![root.join("lib")];
        if cfg!(target_os = "macos") {
            loader.extend([home.join("lib"), "/usr/local/lib".into(), "/usr/lib".into()]);
        }
        let env = [
            cargo_home.into(),
            rustup.into(),
            toolchain.into(),
            "default".into(),
            "1".into(),
            path,
            std::env::join_paths(loader).ok()?,
        ];
        let expected = observation(proxy, &exe, &env)?;
        binding.field(expected.as_bytes());
        Some(Self {
            binding: binding.hex(),
            exe,
            env,
            memo,
            expected,
        })
    }

    pub(crate) fn command(&self) -> Option<Command> {
        let info = self.memo.symlink_metadata().ok()?;
        if !info.is_file()
            || info.len() != self.binding.len() as u64
            || fs::read_to_string(&self.memo).ok()? != self.binding
        {
            return None;
        }
        let mut cmd = Command::new(&self.exe);
        cmd.envs(VARS.into_iter().zip(&self.env));
        Some(cmd)
    }

    pub(crate) fn arm_host_print(&self, dir: &Path, pid: i32) -> Option<()> {
        let p = crate::procfs::read_stat(pid)?;
        if p.ppid != std::process::id() as i32 {
            return None;
        }
        fs::File::create_new(print_ticket(dir, &p, &self.expected)?)
            .ok()
            .map(drop)
    }

    pub(crate) fn remember(&self, dir: &Path, parent: u32) -> Option<()> {
        let receipt = dir.join(format!(".selector-{parent}"));
        if fs::read_to_string(receipt).ok()? != self.expected {
            return None;
        }
        let root = self.memo.parent()?;
        fs::create_dir_all(root).ok()?;
        let f = tempfile::NamedTempFile::new_in(root).ok()?;
        fs::write(f.path(), &self.binding).ok()?;
        f.persist(&self.memo).ok()?;
        Some(())
    }
}

fn supported(args: &[OsString]) -> bool {
    matches!(
        args.first().and_then(|v| v.to_str()),
        Some("build" | "check" | "test")
    ) && !args.iter().take_while(|a| *a != "--").any(|a| {
        let arg = a.as_encoded_bytes();
        // Platform-tool selection may change PATH *before* rustup does.
        arg.starts_with(b"--config") || arg == b"--target" || arg.starts_with(b"--target=")
    })
}

fn blocked(k: &OsStr) -> bool {
    let Some(k) = k.to_str() else { return true };
    (k.starts_with("RUSTUP_") && k != "RUSTUP_HOME")
        || k.starts_with("DYLD_")
        || k.starts_with("LD_")
        || matches!(
            k,
            "CARGO"
                | "RUST_RECURSION_COUNT"
                | "RUSTC"
                | "RUSTC_WRAPPER"
                | "RUSTC_WORKSPACE_WRAPPER"
                | "CARGO_BUILD_TARGET"
                | "CARGO_BUILD_RUSTC"
                | "CARGO_BUILD_RUSTC_WRAPPER"
                | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                | "JUSTRUST_REAL_CARGO"
                | "JUSTRUST_REAL_RUSTC"
                | "JUSTRUST_ON_REMOTE_AGENT"
                | "JUSTRUST_BUILDD_GUESS"
                | "JUSTRUST_CARGO_RESIDENT_DIR"
                | "RUSTC_LOG"
                | "RUSTC_OVERRIDE_VERSION_STRING"
                | "CARGO_CACHE_RUSTC_INFO"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn overrides_disable_default_launch() {
        let ok = |words: &str| {
            supported(
                &words
                    .split_whitespace()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        assert!(ok("test --lib -- --target"));
        for case in [
            "+nightly build",
            "build --target wasm32-unknown-unknown",
            "build --target=x86_64-pc-windows-msvc",
            "check --config a",
            "clippy",
        ] {
            assert!(!ok(case), "{case}");
        }
        for k in [
            "CARGO",
            "JUSTRUST_REAL_CARGO",
            "RUST_RECURSION_COUNT",
            "RUSTUP_TOOLCHAIN",
            "RUSTUP_LOG",
            "RUSTUP_TRACE_DIR",
            "RUSTUP_AUTO_INSTALL",
            "LD_PRELOAD",
            "DYLD_FALLBACK_LIBRARY_PATH",
            "RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "JUSTRUST_ON_REMOTE_AGENT",
        ] {
            assert!(blocked(k.as_ref()), "{k}");
        }
        for k in ["RUSTUP_HOME", "HOME", "CARGO_HOME", "PATH"] {
            assert!(!blocked(k.as_ref()));
        }
    }

    #[test]
    fn host_print_needs_the_original_cargo_observation_and_one_unused_ticket() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let proxy = dir.join("rustc");
        let cargo = dir.join("tc/cargo");
        fs::create_dir(dir.join("tc")).unwrap();
        for exe in [
            dir.join("rustup"),
            cargo.clone(),
            cargo.with_file_name("rustc"),
        ] {
            fs::write(&exe, b"\x7fELF tool").unwrap();
            sys::set_mode(&exe, 0o755).unwrap();
        }
        let p = crate::procfs::ProcStat {
            pid: 7,
            ppid: 3,
            comm: "cargo".into(),
            start_ticks: 91,
            cpu_ticks: 0,
            rss_pages: 0,
        };
        let values =
            ["/ch", "/rh", "stable-host", "default", "1", "bin", "lib"].map(OsString::from);
        let env: Vec<(OsString, OsString)> = VARS
            .into_iter()
            .map(OsString::from)
            .zip(values.clone())
            .collect();
        let expected = observation(&proxy, &cargo, &values).unwrap();
        let ticket = print_ticket(dir, &p, &expected).unwrap();
        let claim = |parent: &crate::procfs::ProcStat, vars: &[(OsString, OsString)]| {
            consume_host_print(dir, parent, &proxy, &cargo, vars).is_some()
        };
        fs::write(&ticket, b"").unwrap();
        assert!(!claim(&p, &env));
        fs::write(dir.join(".selector-7"), "different").unwrap();
        assert!(!claim(&p, &env));
        fs::write(dir.join(".selector-7"), &expected).unwrap();
        fs::write(dir.join(".selector-8"), &expected).unwrap();
        for other in [
            crate::procfs::ProcStat {
                pid: 8,
                ..p.clone()
            },
            crate::procfs::ProcStat {
                ppid: 5,
                ..p.clone()
            },
            crate::procfs::ProcStat {
                comm: "helper".into(),
                ..p.clone()
            },
            crate::procfs::ProcStat {
                start_ticks: 92,
                ..p.clone()
            },
        ] {
            assert!(!claim(&other, &env));
        }
        for hook in [
            "CARGO",
            "RUSTUP_LOG",
            "RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
        ] {
            let mut modified = env.clone();
            modified.push((hook.into(), "custom".into()));
            assert!(!claim(&p, &modified), "{hook}");
        }
        for i in 0..VARS.len() {
            let mut modified = env.clone();
            modified[i].1 = "changed".into();
            assert!(!claim(&p, &modified));
        }
        assert!(claim(&p, &env));
        assert!(!claim(&p, &env));
        assert_eq!(
            fs::read_to_string(dir.join(".selector-7")).unwrap(),
            expected
        );
    }

    #[test]
    fn only_current_default_with_matching_live_observation() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let ch = home.join(".cargo");
        let rh = home.join(".rustup");
        let bin = ch.join("bin");
        let proxy = bin.join("cargo");
        let rustc = bin.join("rustc");
        let ws = home.join("project");
        let cwd = ws.join("sub");
        let stable = format!("stable-{}", crate::toolchain::TARGET);
        let tc = rh.join("toolchains").join(&stable);
        for dir in [&cwd, &bin, &tc.join("bin"), &tc.join("lib")] {
            fs::create_dir_all(dir).unwrap();
        }
        for exe in [
            bin.join("rustup"),
            tc.join("bin/cargo"),
            tc.join("bin/rustc"),
        ] {
            fs::write(&exe, b"\x7fELF tool").unwrap();
            sys::set_mode(&exe, 0o755).unwrap();
        }
        fs::hard_link(bin.join("rustup"), &proxy).unwrap();
        symlink("rustup", &rustc).unwrap();
        let settings = format!(
            "version=\"12\"\ndefault_toolchain=\"{stable}\"\nprofile=\"default\"\n[overrides]\n"
        );
        let config = rh.join("settings.toml");
        fs::write(&config, &settings).unwrap();
        let select = |cargo, rustup, path: &OsStr| {
            DefaultCargo::at(
                &proxy,
                &rustc,
                &cwd,
                &home,
                cargo,
                rustup,
                path,
                home.join("cache/memo"),
            )
        };
        let raw = OsStr::new("/usr/bin");
        let get = || select(Some(ch.clone()), Some(rh.clone()), raw);
        fs::write(bin.join("rustup"), b"#!/bin/sh\nexec rustup").unwrap();
        assert!(get().is_none());
        fs::write(bin.join("rustup"), b"\x7fELF tool").unwrap();
        let original = get().unwrap();
        assert!(original.command().is_none());
        fs::write(home.join(".selector-9"), &original.expected).unwrap();
        assert!(original.remember(&home, 7).is_none());
        original.remember(&home, 9).unwrap();
        let launch = || get().and_then(|v| v.command());
        let cmd = launch().unwrap();
        assert_eq!(cmd.get_program(), tc.join("bin/cargo"));
        let vars = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap()))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            vars["PATH"],
            std::env::join_paths([bin.as_path(), Path::new("/usr/bin")]).unwrap()
        );
        for other in [
            select(None, Some(rh.clone()), raw),
            select(Some(ch.clone()), None, raw),
            select(None, None, raw),
            select(Some(ch.clone()), Some(rh.clone()), vars["PATH"]),
        ] {
            let other = other.unwrap();
            assert_eq!(other.expected, original.expected);
            assert!(other.command().is_none());
        }
        fs::write(&config, settings.replace("default\"", "minimal\"")).unwrap();
        assert!(launch().is_none());
        fs::write(&config, &settings).unwrap();
        assert_eq!(vars["RUSTUP_TOOLCHAIN_SOURCE"], "default");
        assert_eq!(vars["RUSTUP_TOOLCHAIN"], OsStr::new(&stable));
        assert_eq!(vars["RUST_RECURSION_COUNT"], "1");
        assert_eq!(
            std::env::split_paths(vars[LOADER]).next().unwrap(),
            tc.join("lib")
        );
        for file in [
            cwd.join("rust-toolchain"),
            ws.join("rust-toolchain.toml"),
            ws.join(".cargo/config.toml"),
            ch.join("config"),
        ] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            symlink("dangling", &file).unwrap();
            assert!(get().is_none());
            fs::remove_file(&file).unwrap();
        }
        for change in [
            settings.replace("stable-", "custom-"),
            settings.replace("12", "11"),
            format!("{settings}workspace='stable'"),
            String::new(),
        ] {
            fs::write(&config, change).unwrap();
            assert!(get().is_none());
        }
        fs::write(&config, &settings).unwrap();
        assert!(launch().is_some());
        let real = tc.join("bin/cargo");
        let old = real.metadata().unwrap().modified().unwrap();
        fs::write(&real, b"\x7fELF edit").unwrap();
        fs::File::open(&real).unwrap().set_modified(old).unwrap();
        assert!(launch().is_none());
        fs::remove_file(&real).unwrap();
        symlink("rustc", &real).unwrap();
        assert!(get().is_none());
    }
}
