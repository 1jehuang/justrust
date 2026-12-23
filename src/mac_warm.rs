//! One-shot Mac warming, deliberately not a port of the Linux build daemon.
//! No listener, serialized environment, client routing, or verdict replay.
//! The foreground Cargo invocation always owns its target and runs normally.
//! The guess may only fill the content-checked workspace cache.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// An explicit local request is not consent to run background work.
fn permitted(local: bool, mut get: impl FnMut(&str) -> Option<OsString>) -> bool {
    local
        && get("JUSTRUST_BUILDD_PREBUILD").as_deref() == Some(OsStr::new("1"))
        && get("JUSTRUST_BUILDD").is_none_or(|v| v == "1")
        && get("JUSTRUST_LOCAL_REASON").is_some_and(|v| !v.to_string_lossy().trim().is_empty())
        && [
            "CI",
            "JUSTRUST_ON_REMOTE_AGENT",
            "JUSTRUST_RUN_DIR",
            "JUSTRUST_RUN_ID_OVERRIDE",
            "JUSTRUST_BUILDD_CHILD",
            "JUSTRUST_BUILDD_GUESS",
            "JUSTRUST_REMOTE_REQUIRED",
            "JUSTRUST_DEPCACHE_DIR",
            "JUSTRUST_LOCALCACHE_DIR",
            "JUSTRUST_LOCALCACHE_MAX",
            "JUSTRUST_LOCALCACHE_PORTABLE",
            "JUSTRUST_LOCALCACHE_TARGET_BOUND",
            "JUSTRUST_REAL_CARGO",
            "JUSTRUST_REAL_RUSTC",
            "JUSTRUST_DEPCACHE_NAMESPACE",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_BUILD_TARGET",
            "CARGO_INCREMENTAL",
            "JUSTRUST_SHARED_INCREMENTAL_DIR",
            "RUSTC",
            "RUSTUP_TOOLCHAIN",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTC_BOOTSTRAP",
        ]
        .iter()
        .all(|k| get(k).is_none())
}

/// Never pass arbitrary options to the second Cargo. A test request predicts
/// compilation only. Never execute a test or forward test arguments.
fn compile_only(args: &[OsString]) -> Option<Vec<OsString>> {
    let (sub, rest) = args.split_first()?;
    if !matches!(sub.to_str()?, "build" | "check" | "test") {
        return None;
    }
    let mut out = vec![sub.clone(), "--frozen".into()];
    if sub == "test" {
        out.push("--no-run".into());
    }
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.to_str()? {
            "--locked" | "--offline" | "--frozen" => (),
            "--no-run" if sub == "test" => (),
            "--" if sub == "test" => break,
            "--lib"
            | "--bins"
            | "--tests"
            | "--release"
            | "--all-features"
            | "--no-default-features" => out.push(arg.clone()),
            "-p" | "--package" | "--bin" | "--test" => {
                let value = it.next()?.to_str()?;
                if value.is_empty()
                    || value.len() > 128
                    || value.starts_with('-')
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return None;
                }
                out.extend([arg.clone(), value.into()]);
            }
            _ => return None,
        }
    }
    // Debug test executables contain paths into the private target and
    // cannot be transferred. Do not pay for a known cache refusal.
    (sub != "test" || out.iter().any(|arg| arg == "--release")).then_some(out)
}

fn ac_report(ok: bool, report: &[u8]) -> bool {
    ok && report.split(|b| *b == b'\n').next() == Some(&b"Now drawing from 'AC Power'"[..])
}

/// Only path settings needed to find this exact user and installed tools.
/// Do not inherit credentials, wrappers, a caller PATH or loader variables.
fn clean(
    cmd: &mut Command,
    bin: &Path,
    mut get: impl FnMut(&str) -> Option<OsString>,
) -> Option<()> {
    cmd.env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for k in ["HOME", "CARGO_HOME", "RUSTUP_HOME", "JUSTRUST_HOME"] {
        if let Some(p) = get(k) {
            if !Path::new(&p).is_absolute() {
                return None;
            }
            cmd.env(k, p);
        } else if k == "HOME" {
            return None;
        }
    }
    cmd.env(
        "PATH",
        std::env::join_paths([
            bin,
            Path::new("/usr/bin"),
            Path::new("/bin"),
            Path::new("/usr/sbin"),
            Path::new("/sbin"),
        ])
        .ok()?,
    )
    .env("RUSTUP_AUTO_INSTALL", "0")
    .env("JUSTRUST_REMOTE", "off")
    .env("JUSTRUST_BUILDD", "0")
    .env("JUSTRUST_CARGO_ROUTE", "0")
    .env("JUSTRUST_NO_UPDATE", "1")
    .env("JUSTRUST_NO_TELEMETRY", "1")
    .env("JUSTRUST_PREBUILT", "off")
    .env("JUSTRUST_REMOTE_CACHE", "0")
    .env("JUSTRUST_PEER_CACHE", "0")
    .env("JUSTRUST_BUILD_SCRIPT_CACHE", "0");
    Some(())
}

fn owned_dir(path: &Path, private: bool) -> Option<()> {
    let m = fs::symlink_metadata(path).ok()?;
    let forbidden = if private { 0o077 } else { 0o022 };
    // SAFETY: geteuid has no preconditions.
    (m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & forbidden == 0).then_some(())
}

/// A zero-byte cancellation token per user. Every newer agent request (also
/// one with prediction disabled) revokes the previous watcher. No socket,
/// command file, pid to signal, or persisted workspace / environment data.
fn permit_path(home: &Path, create: bool) -> Option<PathBuf> {
    if !home.is_absolute() {
        return None;
    }
    owned_dir(home, false)?;
    let dir = home.join("mac-warm");
    if create {
        let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
    }
    owned_dir(&dir, true)?;
    Some(dir.join("permit"))
}

fn identity(file: &Path) -> Option<String> {
    let m = fs::symlink_metadata(file).ok()?;
    Some(format!(
        "{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.ctime(),
        m.ctime_nsec()
    ))
}

fn renew(home: &Path, enable: bool) -> Option<String> {
    let file = permit_path(home, enable)?;
    if let Ok(m) = fs::symlink_metadata(&file) {
        if !m.is_file() || m.len() != 0 || m.nlink() != 1 || m.mode() & 0o077 != 0 {
            return None;
        }
        if !enable {
            fs::remove_file(&file).ok()?;
        }
    }
    if !enable {
        return None;
    }
    // Allocate before replacing the previous file. Even on filesystems
    // with coarse timestamps its inode cannot be reused by the next call.
    let held = tempfile::NamedTempFile::new_in(file.parent()?)
        .ok()?
        .persist(&file)
        .ok()?;
    let id = identity(&file)?;
    (held.metadata().ok()?.nlink() == 1).then_some(id)
}

fn active(home: &Path, id: &str) -> bool {
    absent(&home.join("no-local"))
        && permit_path(home, false)
            .and_then(|p| identity(&p))
            .as_deref()
            == Some(id)
}

fn absent(p: &Path) -> bool {
    matches!(fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Restrict the watcher to a standalone root. Do not execute code from a
/// member, a path or git dependency, or a custom workspace build script.
fn standalone(src: &str) -> bool {
    fn supported(value: &toml::Value) -> bool {
        match value {
            toml::Value::Table(t) => t.iter().all(|(k, v)| {
                !matches!(
                    k.as_str(),
                    "path" | "git" | "proc-macro" | "proc_macro" | "include"
                ) && supported(v)
            }),
            toml::Value::Array(a) => a.iter().all(supported),
            _ => true,
        }
    }
    let Ok(parsed) = toml::from_str::<toml::Value>(src) else {
        return false;
    };
    let Some(package) = parsed.get("package").and_then(toml::Value::as_table) else {
        return false;
    };
    package
        .get("build")
        .is_none_or(|v| v.as_bool() == Some(false))
        && !package.contains_key("workspace")
        && parsed.get("project").is_none()
        && parsed
            .get("workspace")
            .is_none_or(|v| v.as_table().is_some_and(|t| t.is_empty()))
        && supported(&parsed)
}

/// Check the same controls at permission, watcher startup and launch. The
/// two required files must be unchanged. All optional controls must remain
/// absent, including those Cargo discovers from ancestors.
fn unchanged_controls(cwd: &Path, cargo_home: &Path, start: f64) -> Option<()> {
    owned_dir(cwd, false)?;
    for name in ["Cargo.toml", "Cargo.lock"] {
        let m = fs::symlink_metadata(cwd.join(name)).ok()?;
        if !m.is_file()
            || !crate::sys::predates_build(&m, start)
            || (name == "Cargo.toml" && m.len() > 256 * 1024)
        {
            return None;
        }
    }
    if !absent(&cwd.join("build.rs"))
        || !standalone(&fs::read_to_string(cwd.join("Cargo.toml")).ok()?)
    {
        return None;
    }
    for p in cwd.ancestors() {
        if (p != cwd && !absent(&p.join("Cargo.toml")))
            || !absent(&p.join("rust-toolchain"))
            || !absent(&p.join("rust-toolchain.toml"))
        {
            return None;
        }
    }
    for dir in cwd
        .ancestors()
        .map(|p| p.join(".cargo"))
        .chain([cargo_home.to_owned()])
    {
        if !absent(&dir.join("config")) || !absent(&dir.join("config.toml")) {
            return None;
        }
    }
    Some(())
}

/// A fresh private target cannot run a Cargo build script or a procedural
/// macro if we decline the executable itself *before* any cache lookup.
/// Dependencies may only restore ordinary Rust libraries. Even a cached
/// custom-build executable would let Cargo run code with the user's HOME.
pub(crate) fn unsafe_unit(args: &[OsString], primary: bool, name: &str, types: &[String]) -> bool {
    if name.starts_with("build_script_")
        || (!primary && !matches!(types, [t] if matches!(t.as_str(), "lib" | "rlib")))
    {
        return true;
    }
    args.iter().any(|v| {
        let s = v.to_string_lossy();
        s.ends_with(".dylib") || s.split(['=', ',']).any(|v| v == "proc-macro")
    })
}

/// A bounded hint, not a freshness proof. Do not follow project links.
/// Only edits under the selected package's src/ can spend this one guess.
fn sources(root: &Path, start: f64) -> Option<(Vec<PathBuf>, bool)> {
    let mut work = vec![root.join("src")];
    let mut dirs = Vec::new();
    let mut dirty = false;
    let mut budget = 8192usize;
    while let Some(dir) = work.pop() {
        if dirs.len() >= 512 {
            return None;
        }
        owned_dir(&dir, false)?;
        for entry in fs::read_dir(&dir).ok()? {
            budget = budget.checked_sub(1)?;
            let p = entry.ok()?.path();
            let m = fs::symlink_metadata(&p).ok()?;
            if m.is_dir() {
                work.push(p);
            } else if !m.is_file() {
                return None;
            } else if p.extension().is_some_and(|e| e == "rs")
                && !crate::sys::predates_build(&m, start)
            {
                dirty = true;
            }
        }
        dirs.push(dir);
    }
    Some((dirs, dirty))
}

#[cfg(target_os = "macos")]
pub(crate) use live::{ARG, arm, request, revoke, watch};

#[cfg(target_os = "macos")]
mod live {
    use super::*;
    use crate::sys::Detach;
    use std::time::{Duration, Instant};

    pub(crate) const ARG: &str = "__mac-warm";
    static ID: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

    fn env(k: &str) -> Option<OsString> {
        std::env::var_os(k)
    }

    pub(crate) fn revoke() {
        if let Ok(home) = crate::paths::home() {
            renew(&home, false);
        }
    }

    /// Called before routing: even a request served without invoking local
    /// Cargo must retire the preceding prediction.
    pub(crate) fn request(args: &[OsString]) {
        if env("JUSTRUST_RUN_DIR").is_some() || env(crate::route::ON_AGENT).is_some() {
            return;
        }
        let Ok(home) = crate::paths::home() else {
            return;
        };
        let enable = permitted(
            crate::route::requested_mode() == crate::route::Mode::Off,
            env,
        ) && !crate::nolocal::disabled()
            && crate::localcache::enabled()
            && compile_only(args).is_some();
        if enable && !home.exists() {
            let _ = fs::DirBuilder::new().mode(0o700).create(&home);
        }
        let key = enable.then(approval_key).flatten();
        if let Some(id) = renew(&home, key.is_some())
            && let Some(key) = key
        {
            let _ = ID.set((id, key));
        }
    }

    fn approval_key() -> Option<String> {
        let cargo = crate::paths::real_cargo().ok()?;
        let rustc = crate::paths::find_on_path("rustc", &std::env::current_exe().ok()?)?;
        let cwd = std::env::current_dir().ok()?;
        unchanged_controls(&cwd, &crate::depcache::cargo_home(), crate::paths::now())?;
        selection(&cwd, &cargo, &rustc)
    }

    fn selection(cwd: &Path, cargo: &Path, rustc: &Path) -> Option<String> {
        let (dev, inode) = crate::sys::file_id(&fs::metadata(cwd).ok()?);
        Some(format!(
            "{dev}:{inode}/{}/{}/{}",
            identity(&cwd.join("Cargo.toml"))?,
            identity(&cwd.join("Cargo.lock"))?,
            tools(cargo, rustc)?.1
        ))
    }

    /// No synchronous power probes or source scans in the foreground.
    pub(crate) fn arm(args: &[OsString], start: f64, cargo: &Path, rustc: &Path) -> Option<()> {
        let (id, key) = ID.get()?;
        let home = crate::paths::home().ok()?;
        if !active(&home, id)
            || crate::nolocal::disabled()
            || !crate::route::local_reason()?.starts_with("JUSTRUST_REMOTE=off:")
        {
            return None;
        }
        let mut cmd = Command::new(std::env::current_exe().ok()?);
        clean(&mut cmd, tools(cargo, rustc)?.0, env)?;
        cmd.arg(ARG)
            .arg(id)
            .arg(key)
            .arg(start.to_string())
            .arg(cargo)
            .arg(rustc)
            .args(compile_only(args)?)
            .detached();
        crate::procfs::close_inherited_fds(&mut cmd);
        cmd.spawn().ok()?;
        Some(())
    }

    // Only rustup's own proxies or its installed tool pair, not arbitrary
    // commands named cargo/rustc from a workspace or a wrapper directory.
    fn tools<'a>(cargo: &'a Path, rustc: &Path) -> Option<(&'a Path, String)> {
        if !cargo.is_absolute() || cargo.parent() != rustc.parent() {
            return None;
        }
        let bin = cargo.parent()?;
        let dir = bin.canonicalize().ok()?;
        owned_dir(&dir, false)?;
        let rustup = env("RUSTUP_HOME")
            .map(PathBuf::from)
            .unwrap_or(PathBuf::from(env("HOME")?).join(".rustup"));
        let proxy = crate::depcache::cargo_home()
            .join("bin")
            .canonicalize()
            .ok()
            .is_some_and(|d| d == dir);
        if !proxy
            && (dir.file_name()? != "bin"
                || dir.parent()?.parent()? != rustup.join("toolchains").canonicalize().ok()?)
        {
            return None;
        }
        let mut key = identity(&dir)?;
        for (p, name) in [(cargo, "cargo"), (rustc, "rustc")] {
            let real = p.canonicalize().ok()?;
            let m = fs::metadata(&real).ok()?;
            if p.file_name()? != name
                || real.parent()? != dir
                || !m.is_file()
                || m.mode() & 0o022 != 0
            {
                return None;
            }
            if proxy {
                if crate::sys::file_id(&m)
                    != crate::sys::file_id(&fs::metadata(dir.join("rustup")).ok()?)
                {
                    return None;
                }
            } else if real.file_name()? != name {
                return None;
            }
            key.push('/');
            key.push_str(&identity(&real)?);
        }
        Some((bin, key))
    }

    fn on_ac() -> bool {
        power_reading() == Some(true)
    }

    fn power_reading() -> Option<bool> {
        use std::os::unix::fs::FileExt;
        // No blocking read of a pipe that another process could hold open.
        let out = tempfile::tempfile().ok()?;
        let mut process = Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .env_clear()
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(out.try_clone().ok()?)
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let began = Instant::now();
        loop {
            match process.try_wait() {
                Ok(Some(status)) => {
                    let mut buf = [0u8; 128];
                    let n = out.read_at(&mut buf, 0).ok()?;
                    return Some(ac_report(status.success(), &buf[..n]));
                }
                Ok(None) if began.elapsed() < Duration::from_millis(500) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => {
                    let _ = process.kill();
                    let _ = process.wait();
                    return None;
                }
            }
        }
    }

    pub(crate) fn watch() {
        let _ = watch_once();
    }

    fn watch_once() -> Option<()> {
        let mut values = std::env::args_os().skip(2);
        let id = values.next()?.into_string().ok()?;
        let key = values.next()?.into_string().ok()?;
        let start = values.next()?.to_str()?.parse::<f64>().ok()?;
        let cargo = PathBuf::from(values.next()?);
        let rustc = PathBuf::from(values.next()?);
        let mut args = compile_only(&values.collect::<Vec<_>>())?;
        let home = crate::paths::home().ok()?;
        let cwd = std::env::current_dir().ok()?;
        // Debug links are target-bound too. A mixed project can still
        // reuse its library; a standalone binary cannot.
        if args.first()? == "build" && !args.iter().any(|arg| arg == "--release") {
            if !cwd.join("src/lib.rs").is_file()
                || args.iter().any(|arg| {
                    matches!(
                        arg.to_str(),
                        Some("--bin" | "--bins" | "--tests" | "--test")
                    )
                })
            {
                return None;
            }
            if !args.iter().any(|arg| arg == "--lib") {
                args.push("--lib".into());
            }
        }
        let cargo_home = crate::depcache::cargo_home();
        if !start.is_finite()
            || start <= 0.0
            || env("JUSTRUST_REMOTE")?.as_os_str() != "off"
            || !active(&home, &id)
            || crate::nolocal::disabled()
            || !on_ac()
        {
            return None;
        }
        if key != selection(&cwd, &cargo, &rustc)? {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let exe_id = identity(&exe)?;
        unchanged_controls(&cwd, &cargo_home, start)?;
        let (send, recv) = std::sync::mpsc::channel();
        let watcher = crate::remote_watch::Watcher::new(send).ok()?;
        let (dirs, _) = sources(&cwd, start)?;
        watcher.watch_all(&dirs);
        // Scan again *after* registration to catch in-place edits at startup
        // and during the foreground compile. A missed wake only loses a guess.
        let since = Instant::now();
        let timeout = Duration::from_secs(90);
        while !sources(&cwd, start)?.1 {
            loop {
                if since.elapsed() >= timeout || !active(&home, &id) {
                    return None;
                }
                match recv.recv_timeout(Duration::from_secs(1)) {
                    Ok(_) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                    Err(_) => return None,
                }
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        if !active(&home, &id)
            || since.elapsed() >= timeout
            || !sources(&cwd, start)?.1
            || key != selection(&cwd, &cargo, &rustc)?
            || exe_id != identity(&exe)?
            || std::env::current_dir().ok()? != cwd
        {
            return None;
        }
        unchanged_controls(&cwd, &cargo_home, start)?;
        // Launch Cargo directly, never the client frontend or router. Frozen
        // resolution, private target and a bounded lifespan. Foreground Cargo
        // rechecks all arguments and cache inputs and never trusts this exit.
        let scratch = tempfile::tempdir_in(permit_path(&home, false)?.parent()?).ok()?;
        let shim = crate::paths::ensure_rustc_shim_for(&rustc).ok()?;
        let mut cmd = Command::new(&cargo);
        clean(&mut cmd, tools(&cargo, &rustc)?.0, env)?;
        cmd.args(args)
            .arg("--jobs=2")
            .arg("--target-dir")
            .arg(scratch.path().join("target"))
            .env("RUSTC", shim)
            .env("JUSTRUST_REAL_RUSTC", &rustc)
            .env("JUSTRUST_RUN_DIR", scratch.path())
            .env(crate::buildd::GUESS_ENV, "mac-warm")
            .detached();
        crate::procfs::close_inherited_fds(&mut cmd);
        if !on_ac() || !active(&home, &id) || key != selection(&cwd, &cargo, &rustc)? {
            return None;
        }
        unchanged_controls(&cwd, &cargo_home, start)?;
        crate::sys::lower_priority();
        let mut child = cmd.spawn().ok()?;
        let began = Instant::now();
        let mut power = Instant::now();
        loop {
            let status = child.try_wait();
            if let Ok(Some(_)) = status {
                return Some(());
            }
            if status.is_err()
                || !active(&home, &id)
                || began.elapsed() >= Duration::from_secs(60)
                || (power.elapsed() >= Duration::from_secs(1) && {
                    power = Instant::now();
                    !on_ac() || unchanged_controls(&cwd, &cargo_home, start).is_none()
                })
            {
                // The unreaped child is still the leader of our private
                // process group. Stop Cargo and its compilers together.
                let pid = child.id() as i32;
                if pid > 1 {
                    // SAFETY: kill takes a numeric process group and signal.
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(125));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn args(s: &str) -> Vec<OsString> {
        s.split_ascii_whitespace().map(Into::into).collect()
    }

    #[test]
    fn only_opted_in_explicit_local_foregrounds() {
        let policy = |local, key, value: &str| {
            permitted(local, |k| match k {
                x if x == key => Some(value.into()),
                "JUSTRUST_BUILDD_PREBUILD" => Some("1".into()),
                "JUSTRUST_LOCAL_REASON" => Some("native".into()),
                _ => None,
            })
        };
        assert!(policy(true, "", ""));
        assert!(!policy(false, "", ""));
        assert!(!permitted(true, |_| None));
        for key in [
            "JUSTRUST_BUILDD_PREBUILD",
            "JUSTRUST_BUILDD",
            "CI",
            "JUSTRUST_REMOTE_REQUIRED",
            "JUSTRUST_ON_REMOTE_AGENT",
            "JUSTRUST_RUN_DIR",
            "RUSTC",
            "JUSTRUST_REAL_CARGO",
            "JUSTRUST_REAL_RUSTC",
            "JUSTRUST_LOCALCACHE_MAX",
            "RUSTC_WRAPPER",
            "CARGO_TARGET_DIR",
        ] {
            assert!(!policy(true, key, "0"), "{key}");
        }
        assert!(!policy(true, "JUSTRUST_LOCAL_REASON", " "));
    }

    #[test]
    fn no_custom_targets_flags_or_test_execution() {
        for reject in [
            "test --doc",
            "test --lib -- --release",
            "test --locked --lib",
            "build --workspace",
            "build --remote",
            "run",
            "install",
            "test --target x",
            "build --target-dir elsewhere",
            "build --config env.TOKEN=XXX",
            "check -p --remote",
            "build -p a/b",
            "build --",
            "build --manifest-path evil",
        ] {
            assert!(compile_only(&args(reject)).is_none(), "{reject}");
        }
        let v = compile_only(&args(
            "test --release --locked --offline -p small --lib -- private --run",
        ))
        .unwrap();
        assert_eq!(v, args("test --frozen --no-run --release -p small --lib"));
        assert_eq!(compile_only(&v), Some(v));
    }

    #[test]
    fn require_positive_external_power() {
        let ac = b"Now drawing from 'AC Power'\n -InternalBattery-0; charging";
        assert!(ac_report(true, ac));
        assert!(!ac_report(false, ac));
        for s in [
            "",
            "AC Power",
            "Now drawing from 'Battery Power'\nAC Power",
            "Now drawing from 'UPS Power'",
            "Now drawing from 'AC Power' ?",
        ] {
            assert!(!ac_report(true, s.as_bytes()));
        }
    }

    #[test]
    fn reject_untrusted_paths_and_strip_secrets() {
        let mut cmd = Command::new("cargo");
        cmd.env("JUSTRUST_API_KEY", "secret");
        clean(&mut cmd, Path::new("/trusted/bin"), |k| {
            Some(if k == "HOME" { "/home/a" } else { "/other" }.into())
        })
        .unwrap();
        let env: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap()))
            .collect();
        assert_eq!(env["JUSTRUST_REMOTE"], "off");
        assert_eq!(env["JUSTRUST_PEER_CACHE"], "0");
        assert_eq!(env["JUSTRUST_REMOTE_CACHE"], "0");
        assert_eq!(env["JUSTRUST_PREBUILT"], "off");
        for key in [
            "DYLD_INSERT_LIBRARIES",
            "JUSTRUST_API_KEY",
            "SSH_AUTH_SOCK",
            "AWS_SESSION_TOKEN",
            "CARGO_REGISTRIES_PRIVATE_TOKEN",
        ] {
            assert!(!env.contains_key(key));
        }
        assert!(clean(&mut cmd, Path::new("/a:/b"), |_| Some("/h".into())).is_none());
        assert!(clean(&mut cmd, Path::new("/a"), |_| Some("relative".into())).is_none());
    }

    #[test]
    fn revoke_on_new_request_prohibition_and_insecure_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let id = renew(home, true).unwrap();
        assert!(active(home, &id));
        let file = permit_path(home, false).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"");
        let new_id = renew(home, true).unwrap();
        assert!(!active(home, &id));
        assert!(active(home, &new_id));
        fs::write(home.join("no-local"), "stop").unwrap();
        assert!(!active(home, &new_id));
        fs::remove_file(home.join("no-local")).unwrap();
        assert!(renew(home, false).is_none());
        assert!(!active(home, &new_id));
        let dir = file.parent().unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(renew(home, true).is_none());
        fs::remove_dir(dir).unwrap();
        symlink(home, dir).unwrap();
        assert!(renew(home, true).is_none());
        assert!(!home.join("permit").exists());
    }

    #[test]
    fn no_script_workspace_or_untracked_macro_guesses() {
        let pkg = "[package]\nname='local'\n";
        assert!(standalone(pkg));
        assert!(standalone(&format!("{pkg}[workspace]\n")));
        for other in [
            "build='src/generate.rs'",
            "workspace='..'",
            "[workspace]\nmembers=['dep']",
            "[dependencies]\nx={path='x'}",
            "[lib]\nproc-macro=true",
            "[patch.crates-io]\nx={git='repo'}",
        ] {
            assert!(!standalone(&format!("{pkg}{other}")), "{other}");
        }
        let lib = args("--crate-type lib --extern foo=libfoo.rlib");
        let types = ["lib".to_owned()];
        assert!(!unsafe_unit(&lib, false, "foo", &types));
        assert!(!unsafe_unit(&lib, true, "app", &[]));
        assert!(unsafe_unit(&lib, false, "foo", &[]));
        assert!(unsafe_unit(&lib, false, "custom", &["bin".into()]));
        assert!(unsafe_unit(
            &lib,
            true,
            "build_script_build",
            &["bin".into()]
        ));
        for a in [
            "--crate-type proc-macro",
            "--crate-type=proc-macro",
            "--extern foo=foo.dylib",
        ] {
            assert!(unsafe_unit(&args(a), true, "foo", &types));
        }
    }

    #[test]
    fn bounded_scan_and_control_file_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cargo_home = root.join("cargo-home");
        fs::create_dir(&cargo_home).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname='plain'\n").unwrap();
        fs::write(root.join("Cargo.lock"), "").unwrap();
        fs::create_dir_all(root.join("src/inner")).unwrap();
        fs::write(root.join("src/inner/lib.rs"), "x").unwrap();
        let start = crate::paths::now() + 1.;
        unchanged_controls(root, &cargo_home, start).unwrap();
        assert!(!sources(root, start).unwrap().1);
        assert!(sources(root, 0.).unwrap().1);
        assert!(unchanged_controls(root, &cargo_home, 0.).is_none());
        fs::write(root.join("build.rs"), "").unwrap();
        assert!(unchanged_controls(root, &cargo_home, start).is_none());
        fs::remove_file(root.join("build.rs")).unwrap();
        fs::write(cargo_home.join("config.toml"), "").unwrap();
        assert!(unchanged_controls(root, &cargo_home, start).is_none());
        symlink(root, root.join("src/loop")).unwrap();
        assert!(sources(root, start).is_none());
    }
}
