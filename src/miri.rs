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
        let base = |extra: &[String]| {
            let mut c = cargo();
            c.args(["miri", "test", "-p", k]);
            if !targeted {
                c.arg("--lib");
            }
            c.args(&o.cargo).arg("--");
            c.args(skips_for(&skip_text, k)).args(&o.test).args(extra);
            c.env("MIRIFLAGS", &flags);
            c
        };
        // Miri runs one test at a time: shard the test list across processes.
        let names = if o.test.is_empty() && !targeted {
            base(&["--list".into(), "--format".into(), "terse".into()])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| test_names(&String::from_utf8_lossy(&o.stdout)))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let n = shard_count(
            names.len(),
            crate::procfs::ncpu(),
            crate::verify::mem_usable_mb(),
        );
        let cmds: Vec<Command> = if n <= 1 {
            vec![base(&[])]
        } else {
            eprintln!(
                "justrust verify: miri {k}: {} tests in {n} shards",
                names.len()
            );
            shards(&names, n)
                .into_iter()
                .map(|chunk| {
                    let mut extra = vec!["--exact".to_string()];
                    extra.extend(chunk);
                    base(&extra)
                })
                .collect()
        };
        let (status, text) = run_streaming(cmds, k).context("failed to run cargo miri")?;
        let log = dir.join(format!("{k}.log"));
        let _ = std::fs::write(&log, &text);
        let (p, f, i) = count_results(&text);
        let secs = start.elapsed().as_secs_f64();
        if status.success() {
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

/// The test Miri is in: the last `test NAME ...` line without a result yet.
pub fn current_test(text: &str) -> Option<&str> {
    let l = text.lines().rev().find(|l| l.starts_with("test "))?;
    let rest = l.strip_prefix("test ")?;
    let (name, tail) = rest.split_once(" ...").unwrap_or((rest, ""));
    tail.trim().is_empty().then_some(name.trim())
}

/// Test names from `--list --format terse` (`name: test`).
pub fn test_names(list: &str) -> Vec<String> {
    list.lines()
        .filter_map(|l| l.strip_suffix(": test"))
        .map(str::to_string)
        .collect()
}

/// Shards: one per test at most, a core each, 768 MiB each (Miri test
/// processes are small), 32 max.
pub fn shard_count(tests: usize, cpus: usize, mem_mb: Option<u64>) -> usize {
    let mem = mem_mb.map_or(usize::MAX, |m| (m / 768) as usize);
    tests.min(cpus).min(mem).clamp(1, 32)
}

/// Round-robin, so slow neighbouring tests (same module) spread out.
pub fn shards(names: &[String], n: usize) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new(); n.max(1)];
    for (i, t) in names.iter().enumerate() {
        let k = i % out.len();
        out[k].push(t.clone());
    }
    out
}

/// Run the shard commands concurrently, collecting output, with one progress
/// line every 30 s (elapsed, passed/failed, tests in progress) so a hang is
/// told from slow work. Fails if any shard fails.
fn run_streaming(
    cmds: Vec<Command>,
    krate: &str,
) -> std::io::Result<(std::process::ExitStatus, String)> {
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    let mut running = Vec::new();
    for mut c in cmds {
        let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let buf = Arc::new(Mutex::new(String::new()));
        let pump = |mut r: Box<dyn Read + Send>| {
            let buf = buf.clone();
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                while let Ok(n) = r.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut b) = buf.lock() {
                        b.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    }
                }
            })
        };
        let t1 = pump(Box::new(child.stdout.take().expect("piped")));
        let t2 = pump(Box::new(child.stderr.take().expect("piped")));
        running.push((child, buf, [t1, t2], None));
    }
    let start = Instant::now();
    let mut last = Instant::now();
    loop {
        for (child, _, _, st) in running.iter_mut() {
            if st.is_none() {
                *st = child.try_wait()?;
            }
        }
        if running.iter().all(|r| r.3.is_some()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        if last.elapsed().as_secs() >= 30 {
            last = Instant::now();
            let (mut p, mut f, mut cur) = (0, 0, Vec::new());
            for (_, buf, _, st) in &running {
                let b = buf.lock().map(|b| b.clone()).unwrap_or_default();
                let (bp, bf, _) = count_results(&b);
                let (lp, lf) = count_lines(&b);
                p += bp.max(lp);
                f += bf.max(lf);
                if st.is_none()
                    && let Some(t) = current_test(&b)
                {
                    cur.push(t.to_string());
                }
            }
            let shown = cur.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
            let more = cur.len().saturating_sub(4);
            eprintln!(
                "justrust verify: miri {krate}: {:.0}s, {p} passed, {f} failed, running: {}{}",
                start.elapsed().as_secs_f64(),
                if shown.is_empty() {
                    "(building or between tests)".into()
                } else {
                    shown
                },
                if more > 0 {
                    format!(" +{more}")
                } else {
                    String::new()
                }
            );
        }
    }
    let mut text = String::new();
    let mut status = None;
    for (_, buf, threads, st) in running {
        for t in threads {
            let _ = t.join();
        }
        text.push_str(&buf.lock().map(|b| b.clone()).unwrap_or_default());
        let st = st.expect("finished");
        if status.is_none_or(|s: std::process::ExitStatus| s.success()) {
            status = Some(st);
        }
    }
    Ok((status.expect("at least one command"), text))
}

/// Finished `test NAME ... ok|FAILED` lines: (passed, failed).
fn count_lines(text: &str) -> (u64, u64) {
    let (mut p, mut f) = (0, 0);
    for l in text.lines().filter(|l| l.starts_with("test ")) {
        if l.ends_with(" ok") {
            p += 1;
        } else if l.ends_with(" FAILED") {
            f += 1;
        }
    }
    (p, f)
}

#[cfg(test)]
mod tests {
    #[test]
    fn shards_spread_tests_round_robin_within_limits() {
        let names =
            super::test_names("a::x: test\na::y: test\nb::z: test\n\n3 tests, 0 benchmarks\n");
        assert_eq!(names, ["a::x", "a::y", "b::z"]);
        assert_eq!(super::shard_count(3, 96, Some(64 * 1024)), 3);
        assert_eq!(super::shard_count(500, 96, Some(16 * 1024)), 21);
        assert_eq!(super::shard_count(500, 96, None), 32);
        assert_eq!(super::shard_count(0, 96, None), 1);
        assert_eq!(
            super::shards(&names, 2),
            vec![vec!["a::x".to_string(), "b::z".into()], vec!["a::y".into()]]
        );
    }

    #[test]
    fn current_test_is_the_unfinished_one() {
        assert_eq!(
            super::current_test("test a::x ... ok\ntest a::y ... "),
            Some("a::y")
        );
        assert_eq!(super::current_test("test a::x ... ok\n"), None);
        assert_eq!(super::current_test("Compiling hal"), None);
    }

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
