//! Miri undefined-behavior checking (`justrust verify --miri ...`).
//!
//! Routed like Kani verify (hosted by default). The running machine installs
//! the pinned nightly with the miri and rust-src components if missing, runs
//! `cargo +NIGHTLY miri test` per crate and prints a compact verdict.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::Command;
use std::time::Instant;

pub const DEFAULT_TOOLCHAIN: &str = "nightly-2026-10-08";

pub const HELP: &str = "\
Miri undefined-behavior checking of unit tests, compact verdict output.

Usage: justrust verify [--local|--remote] --miri -p CRATE [-p CRATE...]
         [--toolchain NIGHTLY] [--skip-file FILE] [--flags MIRIFLAGS]
         [CARGO TEST ARGS...] [-- TEST ARGS...]

Runs `cargo +NIGHTLY miri test -p CRATE` for each crate (default --lib when
no target selection is given) on hosted builds by default. The nightly
(default nightly-2026-10-08, or JUSTRUST_MIRI_TOOLCHAIN) and its miri and
rust-src components are installed on the running machine if missing.
--flags sets MIRIFLAGS (default -Zmiri-strict-provenance). --skip-file reads
lines `<crate> <test-filter>  # reason` and passes `--skip <filter>` for that
crate.

Exit: 0 all crates clean, 1 UB or a failing test, 2 setup failure.
";

#[derive(Debug, Default, PartialEq)]
pub struct Opts {
    pub crates: Vec<String>,
    pub toolchain: Option<String>,
    pub skip_file: Option<String>,
    pub flags: Option<String>,
    pub cargo: Vec<String>,
    pub test: Vec<String>,
}

pub fn parse(args: Vec<String>) -> Result<Opts> {
    let mut o = Opts::default();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match a.as_str() {
            "--miri" => {}
            "--" => {
                o.test.extend(it.by_ref());
                break;
            }
            "-p" | "--package" => o.crates.push(val("-p")?),
            "--toolchain" => o.toolchain = Some(val("--toolchain")?),
            "--skip-file" => o.skip_file = Some(val("--skip-file")?),
            "--flags" => o.flags = Some(val("--flags")?),
            _ => {
                if let Some(v) = a.strip_prefix("--package=") {
                    o.crates.push(v.into())
                } else if let Some(v) = a.strip_prefix("-p").filter(|v| !v.is_empty()) {
                    o.crates.push(v.into())
                } else if let Some(v) = a.strip_prefix("--toolchain=") {
                    o.toolchain = Some(v.into())
                } else if let Some(v) = a.strip_prefix("--skip-file=") {
                    o.skip_file = Some(v.into())
                } else if let Some(v) = a.strip_prefix("--flags=") {
                    o.flags = Some(v.into())
                } else {
                    o.cargo.push(a)
                }
            }
        }
    }
    Ok(o)
}

/// `--skip FILTER` args for `krate` from a miri-skip.txt style file.
pub fn skips_for(text: &str, krate: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut w = line.split_whitespace();
        let (Some(c), Some(f)) = (w.next(), w.next()) else {
            continue;
        };
        if c.starts_with('#') || c != krate || f.starts_with('#') {
            continue;
        }
        out.push("--skip".into());
        out.push(f.into());
    }
    out
}

/// Sum `test result:` lines: (passed, failed, ignored).
pub fn count_results(out: &str) -> (u64, u64, u64) {
    let (mut p, mut f, mut i) = (0, 0, 0);
    for l in out.lines() {
        let Some(rest) = l.trim().strip_prefix("test result: ") else {
            continue;
        };
        for part in rest.split(';') {
            let w: Vec<&str> = part.split_whitespace().collect();
            let [.., n, k] = w[..] else {
                continue;
            };
            let n: u64 = n.parse().unwrap_or(0);
            match k {
                "passed" => p += n,
                "failed" => f += n,
                "ignored" => i += n,
                _ => {}
            }
        }
    }
    (p, f, i)
}

fn first_ub(out: &str) -> Option<String> {
    let lines: Vec<&str> = out.lines().collect();
    let i = lines
        .iter()
        .position(|l| l.contains("Undefined Behavior") || l.contains("unsupported operation"))?;
    Some(lines[i..lines.len().min(i + 25)].join("\n"))
}

fn rustup(menv: &[(&str, OsString)]) -> Command {
    let mut c = Command::new("rustup");
    c.envs(menv.iter().map(|(k, v)| (*k, v)));
    c
}

pub fn run_local(args: Vec<String>) -> Result<i32> {
    let o = parse(args)?;
    anyhow::ensure!(!o.crates.is_empty(), "--miri needs at least one -p CRATE");
    let tc = o
        .toolchain
        .clone()
        .or_else(|| std::env::var("JUSTRUST_MIRI_TOOLCHAIN").ok())
        .unwrap_or_else(|| DEFAULT_TOOLCHAIN.into());
    let menv = crate::verify::machine_toolchain_env();
    let cargo = || {
        let mut c = Command::new("cargo");
        c.envs(menv.iter().map(|(k, v)| (*k, v)));
        // The hosted build env pins RUSTC/RUSTC_WRAPPER to the stable client;
        // Miri must use its own nightly driver.
        for k in [
            "RUSTC",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTUP_TOOLCHAIN",
        ] {
            c.env_remove(k);
        }
        c.arg(format!("+{tc}"));
        c
    };
    let have = cargo()
        .args(["miri", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !have {
        eprintln!("justrust verify: installing {tc} with miri and rust-src (one time)");
        let ok = rustup(&menv)
            .args([
                "toolchain",
                "install",
                &tc,
                "--profile",
                "minimal",
                "--component",
                "miri,rust-src",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("justrust verify: ERROR: could not install {tc} with miri");
            return Ok(2);
        }
    }
    let setup = cargo().args(["miri", "setup"]).output();
    if !setup.as_ref().is_ok_and(|o| o.status.success()) {
        if let Ok(o) = &setup {
            eprint!("{}", String::from_utf8_lossy(&o.stderr));
        }
        eprintln!("justrust verify: ERROR: `cargo +{tc} miri setup` failed");
        return Ok(2);
    }
    let skip_text = match &o.skip_file {
        Some(f) => std::fs::read_to_string(f).with_context(|| format!("reading {f}"))?,
        None => String::new(),
    };
    let flags = o
        .flags
        .clone()
        .unwrap_or_else(|| "-Zmiri-strict-provenance".into());
    let targeted = o.cargo.iter().any(|a| {
        matches!(
            a.as_str(),
            "--lib" | "--bins" | "--tests" | "--all-targets" | "--doc"
        ) || ["--test", "--bin", "--example", "--bench"]
            .iter()
            .any(|p| a == p || a.starts_with(&format!("{p}=")))
    });
    let dir = std::env::temp_dir().join("justrust-miri");
    std::fs::create_dir_all(&dir)?;
    let mut rc = 0;
    let mut summary = Vec::new();
    let total = Instant::now();
    for k in &o.crates {
        let start = Instant::now();
        let mut c = cargo();
        c.args(["miri", "test", "-p", k]);
        if !targeted {
            c.arg("--lib");
        }
        c.args(&o.cargo).arg("--");
        c.args(skips_for(&skip_text, k)).args(&o.test);
        c.env("MIRIFLAGS", &flags);
        let out = c.output().context("failed to run cargo miri")?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let log = dir.join(format!("{k}.log"));
        let _ = std::fs::write(&log, &text);
        let (p, f, i) = count_results(&text);
        let secs = start.elapsed().as_secs_f64();
        if out.status.success() {
            summary.push(format!("{k}: {p} passed, {i} ignored ({secs:.0}s)"));
            continue;
        }
        rc = 1;
        if let Some(ub) = first_ub(&text) {
            eprintln!("{ub}");
        } else {
            let lines: Vec<&str> = text.lines().collect();
            for l in &lines[lines.len().saturating_sub(40)..] {
                eprintln!("  | {l}");
            }
        }
        eprintln!(
            "justrust verify: FAIL: miri {k}: {p} passed, {f} failed in {secs:.0}s. Full log: {}",
            log.display()
        );
        summary.push(format!("{k}: FAIL"));
    }
    if rc == 0 {
        println!(
            "justrust verify: ok: miri clean ({tc}, MIRIFLAGS={flags}) in {:.0}s: {}",
            total.elapsed().as_secs_f64(),
            summary.join("; ")
        );
    } else {
        eprintln!("justrust verify: FAILED: miri: {}", summary.join("; "));
    }
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_crates_and_options() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = parse(a(&[
            "--miri",
            "-p",
            "hal",
            "-pkernel",
            "--skip-file",
            "s.txt",
            "--release",
            "--",
            "x",
        ]))
        .unwrap();
        assert_eq!(o.crates, a(&["hal", "kernel"]));
        assert_eq!(o.skip_file.as_deref(), Some("s.txt"));
        assert_eq!(o.cargo, a(&["--release"]));
        assert_eq!(o.test, a(&["x"]));
    }

    #[test]
    fn skip_file_filters_by_crate() {
        let t = "# header\nhal foo::bar  # asm\nkernel baz\n\nhal qux # r\n";
        assert_eq!(skips_for(t, "hal"), ["--skip", "foo::bar", "--skip", "qux"]);
        assert_eq!(skips_for(t, "kernel"), ["--skip", "baz"]);
    }

    #[test]
    fn counts_test_results() {
        let o = "test result: ok. 12 passed; 0 failed; 3 ignored; 0 measured; 1 filtered out\n\
                 test result: FAILED. 4 passed; 2 failed; 0 ignored; 0 measured";
        assert_eq!(count_results(o), (16, 2, 3));
    }
}
