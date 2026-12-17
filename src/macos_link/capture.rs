//! Linux-only compatibility entry point for stock rustc. The special profile's
//! linker collects only the inputs it understands, without ever running them.
use super::bundle::{self, Input, Plan};
use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;

pub(crate) fn capture() -> Result<()> {
    let args = std::env::args_os()
        .skip(1)
        .map(|a| {
            a.into_string()
                .map_err(|_| anyhow::anyhow!("non-UTF-8 linker argument"))
        })
        .collect::<Result<Vec<_>>>()?;
    let (plan, paths, out) = parse(&args)?;
    ensure!(
        std::env::var(super::CAPTURE)? == plan.job,
        "link job ID mismatch"
    );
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

fn parse(args: &[String]) -> Result<(Plan, Vec<PathBuf>, PathBuf)> {
    let mut args = args.iter().map(String::as_str);
    ensure!(
        args.next() == Some("-flavor") && args.next() == Some("darwin"),
        "expected rustc's Darwin link"
    );
    let (mut target, mut minimum, mut out, mut job) = (None, None, None, None);
    let mut inputs = Vec::new();
    let mut paths = Vec::new();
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
            "-framework" => inputs.push(Input::Framework(value()?.to_owned())),
            _ if arg.starts_with("-l") => inputs.push(Input::Library(arg[2..].to_owned())),
            _ if !arg.starts_with(['@', '-'])
                && (arg.ends_with(".o") || arg.ends_with(".rlib") || arg.ends_with(".a")) =>
            {
                let path = PathBuf::from(arg);
                let meta = path
                    .metadata()
                    .with_context(|| format!("opening input {arg}"))?;
                ensure!(meta.is_file(), "invalid input {arg}");
                let size = usize::try_from(meta.len())?;
                inputs.push(if arg.ends_with(".o") {
                    Input::Object(size)
                } else {
                    Input::Archive(size)
                });
                paths.push(path);
            }
            _ => bail!("cannot defer unsupported linker argument {arg:?}; use a native Mac build"),
        }
    }
    let plan = Plan {
        job: job.context("missing link job ID")?,
        target: target.context("missing architecture")?.into(),
        minimum: minimum.context("missing deployment version")?,
        dead_strip,
        inputs,
    };
    plan.validate()?;
    Ok((plan, paths, out.context("missing linker output")?))
}
