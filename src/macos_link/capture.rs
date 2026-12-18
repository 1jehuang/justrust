//! Linux-only compatibility entry point for stock rustc. The special profile's
//! linker collects only the inputs it understands, without ever running them.
use super::bundle::{self, Input, Plan};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};

pub(crate) fn capture() -> Result<()> {
    let mut args = std::env::args_os()
        .skip(1)
        .map(|a| {
            a.into_string()
                .map_err(|_| anyhow::anyhow!("non-UTF-8 linker argument"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut linux_first = false;
    for arg in &mut args {
        if let Some(job) = arg.strip_prefix("--jr-linux-first=") {
            linux_first = true;
            *arg = format!("--jr-job={job}");
        }
    }
    let (plan, paths, out) = parse(&args)?;
    ensure!(
        std::env::var(super::CAPTURE)? == plan.job,
        "link job ID mismatch"
    );
    if linux_first && try_linux(&args, &plan)? {
        return super::image::save(&plan.job, &plan.target, &out);
    }
    let destination = super::job_dir(&plan.job)?.join(super::FILE);
    bundle::write(&plan, &paths, &out)?;
    // Cargo can replace the profile output immediately after the build. Pin
    // this run's immutable snapshot outside target/, never a scan by mtime.
    if let Err(error) = std::fs::hard_link(&out, &destination) {
        if error.kind() != std::io::ErrorKind::CrossesDevices {
            return Err(error.into());
        }
        std::io::copy(
            &mut std::fs::File::open(out)?,
            &mut crate::sys::create_private(&destination)?,
        )?;
    }
    Ok(())
}

// Only the last link is intercepted. The build script, proc macros, C and
// Rust codegen have already completed. Do not compile anything a second time.
fn try_linux(args: &[String], plan: &Plan) -> Result<bool> {
    use std::io::Write;
    let root =
        PathBuf::from(std::env::var_os("SDKROOT").context("missing managed Darwin sysroot")?);
    ensure!(
        root.is_absolute()
            && root.parent().and_then(Path::file_name) == Some("justrust-darwin-v2".as_ref())
            && args
                .windows(2)
                .any(|w| w[0] == "-syslibroot" && Path::new(&w[1]) == root),
        "hybrid links require the managed Linux cross toolchain"
    );
    let output = std::process::Command::new(root.join("rust-lld"))
        .args(args.iter().filter(|a| !a.starts_with("--jr-job=")))
        .output()
        .context("running the managed Mach-O linker")?;
    std::io::stderr().write_all(&output.stdout)?;
    if output.status.success() {
        std::io::stderr().write_all(&output.stderr)?;
        return Ok(true);
    }
    let note = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(1) && sdk_miss(plan, &note) {
        // The client reports the handoff. Any output here becomes a rustc
        // linker_messages warning and would break -D warnings builds.
        return Ok(false);
    }
    bail!(
        "Linux link failed ({}), not deferring: {note}",
        output.status
    )
}

// Never retry infrastructure failures, malformed inputs or general linker
// errors on the second (separately admitted) host. Unknown API references
// require an explicit framework/system-library request in the checked plan.
fn sdk_miss(plan: &Plan, diagnostics: &str) -> bool {
    if !plan.inputs.iter().any(|i| match i {
        Input::Framework(_) => true,
        Input::Library(name) => matches!(
            name.as_str(),
            "c++" | "objc" | "iconv" | "resolv" | "z" | "sqlite3"
        ),
        _ => false,
    }) {
        return false;
    }
    let mut miss = false;
    for error in diagnostics
        .lines()
        .filter_map(|l| l.split_once(": error: ").map(|(_, e)| e))
    {
        if !(error.starts_with("framework not found for -framework ")
            || error.starts_with("library not found for -l")
            || error.starts_with("undefined symbol: "))
        {
            return false;
        }
        miss = true;
    }
    miss
}

#[test]
fn only_sdk_link_errors_can_reach_the_mac() {
    let mut p = Plan {
        job: "test".into(),
        target: "aarch64-apple-darwin".into(),
        minimum: "12.3".into(),
        dead_strip: true,
        inputs: vec![Input::Object(100), Input::Library("System".into())],
    };
    let miss = "rust-lld: error: framework not found for -framework CoreMedia";
    assert!(!sdk_miss(&p, miss));
    p.inputs.push(Input::Framework("CoreMedia".into()));
    assert!(sdk_miss(&p, miss));
    assert!(sdk_miss(
        &p,
        "rust-lld: error: undefined symbol: _CMClockGetHostTimeClock"
    ));
    for diagnostic in [
        "",
        "rust-lld: warning: invalid input",
        "rust-lld: error: duplicate symbol: foo",
        "rust-lld: error: unable to write output",
        "rust-lld: error: malformed archive",
    ] {
        assert!(!sdk_miss(&p, diagnostic));
        if diagnostic.contains("error:") {
            assert!(!sdk_miss(&p, &format!("{miss}\n{diagnostic}")));
        }
    }
}

enum Pending<'a> {
    Local(&'a str),
    Library(&'a str),
    Framework(&'a str),
}

// rustc can emit -lfoo *before* -L<build script OUT_DIR>. Resolve the
// archive on Linux only. No -L, file name or path reaches the Mac linker.
fn search_dirs(dirs: &[&str], output: &Path) -> Result<Vec<PathBuf>> {
    if dirs.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(dirs.len() <= 128, "too many native search paths");
    let root = output
        .ancestors()
        .find(|p| {
            p.file_name()
                .is_some_and(|name| name == super::PROFILE_NAME)
        })
        .context("native search paths require a Cargo link profile")?
        .canonicalize()?;
    dirs.iter()
        .map(|dir| {
            let dir = Path::new(dir)
                .canonicalize()
                .context("missing native search directory")?;
            ensure!(
                dir.is_dir() && dir.starts_with(root.join("build")),
                "only native libraries in this profile's Cargo build directory can be deferred"
            );
            Ok(dir)
        })
        .collect()
}

fn static_library(dirs: &[PathBuf], name: &str) -> Result<Option<PathBuf>> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'+' | b'.')),
        "invalid library name"
    );
    for dir in dirs {
        for ext in ["dylib", "tbd", "so", "a"] {
            let path = dir.join(format!("lib{name}.{ext}"));
            let meta = match path.symlink_metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            ensure!(
                ext == "a" && meta.is_file(),
                "only regular static archives can be deferred: {name}"
            );
            return Ok(Some(path));
        }
    }
    Ok(None)
}

pub(super) fn parse(args: &[String]) -> Result<(Plan, Vec<PathBuf>, PathBuf)> {
    let mut args = args.iter().map(String::as_str);
    ensure!(
        args.next() == Some("-flavor") && args.next() == Some("darwin"),
        "expected rustc's Darwin link"
    );
    let (mut target, mut minimum, mut out, mut job) = (None, None, None, None);
    let mut pending = Vec::new();
    let mut dirs = Vec::new();
    let mut dead_strip = false;
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .with_context(|| format!("missing value for {arg}"))
        };
        match arg {
            "-arch" if target.is_none() => {
                target = Some(match value()? {
                    "arm64" => "aarch64-apple-darwin",
                    "x86_64" => "x86_64-apple-darwin",
                    _ => bail!("unsupported macOS architecture"),
                });
            }
            "-platform_version" if minimum.is_none() => {
                ensure!(value()? == "macos", "expected macOS deployment target");
                minimum = Some(value()?.to_owned());
                ensure!(bundle::version(value()?), "invalid SDK version");
            }
            // The Mac must resolve its own SDK. Never send the Linux sysroot.
            "-syslibroot" => {
                value()?;
            }
            "-o" if out.is_none() => out = Some(PathBuf::from(value()?)),
            "-dead_strip" => dead_strip = true,
            _ if arg.starts_with("--jr-job=") && job.is_none() => job = Some(arg[9..].to_owned()),
            "-framework" => pending.push(Pending::Framework(value()?)),
            "-L" => dirs.push(value()?),
            _ if arg.starts_with("-l") => pending.push(Pending::Library(&arg[2..])),
            _ if !arg.starts_with(['@', '-'])
                && (arg.ends_with(".o") || arg.ends_with(".rlib") || arg.ends_with(".a")) =>
            {
                pending.push(Pending::Local(arg));
            }
            _ => bail!("cannot defer unsupported linker argument {arg:?}; use a native Mac build"),
        }
    }
    let out = out.context("missing linker output")?;
    let dirs = search_dirs(&dirs, &out)?;
    let mut paths = Vec::new();
    let mut inputs = Vec::new();
    for item in pending {
        let path = match item {
            Pending::Local(arg) => PathBuf::from(arg),
            Pending::Framework(name) => {
                inputs.push(Input::Framework(name.into()));
                continue;
            }
            Pending::Library(name) => match static_library(&dirs, name)? {
                Some(path) => path,
                None => {
                    inputs.push(Input::Library(name.into()));
                    continue;
                }
            },
        };
        let meta = path
            .metadata()
            .with_context(|| format!("opening input {}", path.display()))?;
        ensure!(meta.is_file(), "invalid input {}", path.display());
        let size = usize::try_from(meta.len())?;
        inputs.push(if path.extension().is_some_and(|e| e == "o") {
            Input::Object(size)
        } else {
            Input::Archive(size)
        });
        paths.push(path);
    }
    let plan = Plan {
        job: job.context("missing link job ID")?,
        target: target.context("missing architecture")?.into(),
        minimum: minimum.context("missing deployment version")?,
        dead_strip,
        inputs,
    };
    plan.validate()?;
    Ok((plan, paths, out))
}
