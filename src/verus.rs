//! Verus verification (`justrust verify --verus ...`).
//!
//! Routed like Kani verify (hosted by default). The running machine installs
//! the pinned Verus release (sha256-checked) and its Rust toolchain, verifies
//! each crate root, and optionally runs mutants that must fail verification
//! (so a vacuous spec or no-op proof cannot pass). Roots and mutants run in
//! parallel, sized to the machine's CPUs and memory.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

pub const VERUS_VERSION: &str = "0.2026.11.29.f823b28";
pub const VERUS_SHA256: &str = "1cb9ec46bb68674a46697f1abb50b2471eda7bd91604cc5fca616821678acb16";
pub const VERUS_RUST: &str = "1.100.0";

pub const HELP: &str = "\
Verus verification, compact verdict output.

Usage: justrust verify [--local|--remote] --verus [ROOT.rs...]
         [--mutants FILE] [--roots-by-path] [-j N] [-- VERUS ARGS...]

Verifies each crate root (default: crates/*/verus/*.rs) with the pinned
Verus 0.2026.11.29.f823b28 (Rust 1.100.0), installed on the running machine
if missing. Runs on hosted builds by default.

--mutants FILE  each line `root|file|old|new|what` (optionally inside double
                quotes, `\\&` means `&`, so a bash MUTANTS=(...) array such as
                rust-kernel's scripts/verify-verus.sh can be passed as is).
                The crate of `root` is copied, `old` replaced by `new` in
                `file` (must match exactly once), and verification must then
                report at least one error. A survivor, a missing pattern or a
                compile error (vacuous kill) fails the gate.
--roots-by-path roots may only include production files by #[path] mods.
-j N            parallel Verus processes (default: CPUs and memory, 3 GiB each).
Verus args default to `--triggers-mode silent`.

Exit: 0 all roots verified and all mutants killed, 1 otherwise, 2 setup failure.
";

#[derive(Debug, Default)]
pub struct Opts {
    pub roots: Vec<String>,
    pub mutants: Option<String>,
    pub roots_by_path: bool,
    pub jobs: Option<usize>,
    pub verus_args: Vec<String>,
}

pub fn parse(args: Vec<String>) -> Result<Opts> {
    let mut o = Opts::default();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--verus" => {}
            "--" => {
                o.verus_args.extend(it.by_ref());
                break;
            }
            "--mutants" => o.mutants = Some(it.next().context("--mutants needs a file")?),
            "--roots-by-path" => o.roots_by_path = true,
            "-j" | "--jobs" => {
                o.jobs = Some(it.next().context("-j needs N")?.parse().context("-j N")?)
            }
            _ => {
                if let Some(v) = a.strip_prefix("--mutants=") {
                    o.mutants = Some(v.into());
                } else if let Some(v) = a.strip_prefix("--jobs=") {
                    o.jobs = Some(v.parse().context("--jobs=N")?);
                } else if a.starts_with('-') {
                    anyhow::bail!("unknown --verus option {a} (Verus args go after --)");
                } else {
                    o.roots.push(a);
                }
            }
        }
    }
    Ok(o)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mutant {
    pub root: String,
    pub file: String,
    pub old: String,
    pub new: String,
    pub what: String,
}

/// Parse `root|file|old|new|what` lines, bare or double-quoted (bash array).
pub fn parse_mutants(text: &str) -> Vec<Mutant> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        let t = t
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .unwrap_or(t);
        if t.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = t.split('|').collect();
        if f.len() != 5 || !f[0].ends_with(".rs") || !f[1].ends_with(".rs") {
            continue;
        }
        let un = |s: &str| s.replace("\\&", "&");
        out.push(Mutant {
            root: f[0].into(),
            file: f[1].into(),
            old: un(f[2]),
            new: un(f[3]),
            what: f[4].into(),
        });
    }
    out
}

/// Root policy: only `#[path = "../src/.."]` mods, attributes, comments.
pub fn root_violations(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| {
            let t = l.trim();
            !(t.is_empty()
                || t.starts_with("//")
                || t.starts_with("#![")
                || (t.starts_with("#[path = \"../src/") && t.ends_with("\"]"))
                || is_mod_decl(t)
                || t == "fn main() {}")
        })
        .map(String::from)
        .collect()
}

fn is_mod_decl(t: &str) -> bool {
    let t = t.strip_prefix("pub ").unwrap_or(t);
    t.strip_prefix("mod ")
        .and_then(|r| r.strip_suffix(';'))
        .is_some_and(|n| {
            !n.is_empty()
                && n.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// `(verified, errors)` from Verus's `verification results:: N verified, M errors`.
pub fn results(out: &str) -> Option<(u64, u64)> {
    let i = out.rfind("verification results:: ")?;
    let rest = &out[i + "verification results:: ".len()..];
    let w: Vec<&str> = rest.split_whitespace().take(4).collect();
    let n = |s: &str| s.trim_end_matches(',').parse().ok();
    match w[..] {
        [v, "verified,", e, e2] if e2.starts_with("error") => Some((n(v)?, n(e)?)),
        _ => None,
    }
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("justrust-verus")
}

fn install(menv: &[(&str, std::ffi::OsString)]) -> Result<PathBuf> {
    let dir = cache_dir();
    let vdir = dir.join(VERUS_VERSION);
    let verus = vdir.join("verus-x86-linux/verus");
    if !verus.exists() {
        eprintln!("justrust verify: installing Verus {VERUS_VERSION} (one time)");
        std::fs::create_dir_all(&dir)?;
        let q = |p: &Path| crate::remote_build::shell_quote(&p.display().to_string());
        let url = format!(
            "https://github.com/verus-lang/verus/releases/download/release/{VERUS_VERSION}/verus-{VERUS_VERSION}-x86-linux.zip"
        );
        let script = format!(
            "set -e; cd {d}; exec 9>.install.lock; flock 9; \
             if [ ! -x {v}/verus-x86-linux/verus ]; then rm -rf dl.tmp; mkdir dl.tmp; \
               curl -fsSL --retry 3 -o dl.tmp/v.zip {url}; \
               echo '{sha}  dl.tmp/v.zip' | sha256sum -c - >&2; \
               (cd dl.tmp && python3 -c 'import zipfile; zipfile.ZipFile(\"v.zip\").extractall(\".\")'); \
               chmod +x dl.tmp/verus-x86-linux/verus dl.tmp/verus-x86-linux/rust_verify dl.tmp/verus-x86-linux/z3 dl.tmp/verus-x86-linux/cargo-verus; \
               rm -f dl.tmp/v.zip; rm -rf {v}; mv dl.tmp {v}; fi",
            d = q(&dir),
            v = VERUS_VERSION,
            sha = VERUS_SHA256,
        );
        let ok = Command::new("sh")
            .arg("-c")
            .arg(script)
            .status()
            .is_ok_and(|s| s.success());
        anyhow::ensure!(
            ok && verus.exists(),
            "failed to install Verus into {}",
            vdir.display()
        );
    }
    let has_rust = Command::new("rustup")
        .envs(menv.iter().map(|(k, v)| (*k, v)))
        .args(["run", VERUS_RUST, "rustc", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_rust {
        eprintln!("justrust verify: installing Rust {VERUS_RUST} for Verus (one time)");
        let ok = Command::new("rustup")
            .envs(menv.iter().map(|(k, v)| (*k, v)))
            .args(["toolchain", "install", VERUS_RUST, "--profile", "minimal"])
            .status()
            .is_ok_and(|s| s.success());
        anyhow::ensure!(ok, "failed to install Rust {VERUS_RUST} for Verus");
    }
    Ok(verus)
}

enum Job {
    Root(String),
    Mutant(Mutant),
}

enum Outcome {
    Pass(String),
    Fail(String, String),
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dst = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dst)?;
        } else {
            std::fs::copy(e.path(), dst)?;
        }
    }
    Ok(())
}

fn run_job(
    job: &Job,
    verus: &Path,
    vargs: &[String],
    menv: &[(&str, std::ffi::OsString)],
    roots_by_path: bool,
    scratch: &Path,
    idx: usize,
) -> Outcome {
    let verify = |root: &Path| -> (bool, String) {
        let out = Command::new(verus)
            .envs(menv.iter().map(|(k, v)| (*k, v)))
            .env_remove("RUSTC")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTUP_TOOLCHAIN")
            .args(vargs)
            .arg(root)
            .output();
        match out {
            Ok(o) => (
                o.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
            ),
            Err(e) => (false, format!("failed to run verus: {e}")),
        }
    };
    match job {
        Job::Root(r) => {
            if roots_by_path {
                let bad = root_violations(&std::fs::read_to_string(r).unwrap_or_default());
                if !bad.is_empty() {
                    return Outcome::Fail(
                        format!(
                            "{r}: roots may only include production files by #[path] (no copies)"
                        ),
                        bad.join("\n"),
                    );
                }
            }
            let t = Instant::now();
            let (ok, out) = verify(Path::new(r));
            let res = results(&out).map_or(String::new(), |(v, e)| {
                format!("{v} verified, {e} errors, ")
            });
            if ok {
                Outcome::Pass(format!("PASS {r} ({res}{:.0}s)", t.elapsed().as_secs_f64()))
            } else {
                let lines: Vec<&str> = out.lines().collect();
                Outcome::Fail(
                    format!("{r} ({res}{:.0}s)", t.elapsed().as_secs_f64()),
                    lines[lines.len().saturating_sub(40)..].join("\n"),
                )
            }
        }
        Job::Mutant(m) => {
            let tmp = scratch.join(format!("m{idx}"));
            let crate_dir: PathBuf = Path::new(&m.root).iter().take(2).collect();
            let setup = (|| -> std::io::Result<bool> {
                for sub in ["src", "verus"] {
                    let from = crate_dir.join(sub);
                    if from.is_dir() {
                        copy_dir(&from, &tmp.join(&crate_dir).join(sub))?;
                    }
                }
                let f = tmp.join(&m.file);
                let s = std::fs::read_to_string(&f)?;
                if s.matches(&m.old).count() != 1 {
                    return Ok(false);
                }
                std::fs::write(&f, s.replacen(&m.old, &m.new, 1))?;
                Ok(true)
            })();
            let r = match setup {
                Ok(true) => {
                    let (ok, out) = verify(&tmp.join(&m.root));
                    if ok {
                        Outcome::Fail(
                            format!("mutant survived: {} ({})", m.what, m.file),
                            String::new(),
                        )
                    } else if results(&out).is_some_and(|(_, e)| e > 0) {
                        Outcome::Pass(format!("killed mutant: {}", m.what))
                    } else {
                        let errs: Vec<&str> = out
                            .lines()
                            .filter(|l| l.starts_with("error"))
                            .take(5)
                            .collect();
                        Outcome::Fail(
                            format!(
                                "mutant '{}' did not reach verification (compile error, vacuous kill)",
                                m.what
                            ),
                            errs.join("\n"),
                        )
                    }
                }
                Ok(false) => Outcome::Fail(
                    format!(
                        "mutant '{}': pattern not found exactly once in {} (update the mutants)",
                        m.what, m.file
                    ),
                    String::new(),
                ),
                Err(e) => Outcome::Fail(
                    format!("mutant '{}': setup failed: {e}", m.what),
                    String::new(),
                ),
            };
            let _ = std::fs::remove_dir_all(&tmp);
            r
        }
    }
}

pub fn run_local(args: Vec<String>) -> Result<i32> {
    let mut o = parse(args)?;
    if o.roots.is_empty() {
        let mut v: Vec<String> = std::fs::read_dir("crates")
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|c| {
                std::fs::read_dir(c.path().join("verus"))
                    .into_iter()
                    .flatten()
                    .flatten()
            })
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "rs"))
            .map(|p| p.display().to_string())
            .collect();
        v.sort();
        o.roots = v;
    }
    anyhow::ensure!(
        !o.roots.is_empty(),
        "no Verus roots given and none in crates/*/verus/*.rs"
    );
    let mutants = match &o.mutants {
        Some(f) => {
            let m =
                parse_mutants(&std::fs::read_to_string(f).with_context(|| format!("reading {f}"))?);
            anyhow::ensure!(!m.is_empty(), "no mutants (root|file|old|new|what) in {f}");
            m
        }
        None => Vec::new(),
    };
    let menv = crate::verify::machine_toolchain_env();
    let verus = match install(&menv) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("justrust verify: ERROR: {e:#}");
            return Ok(2);
        }
    };
    let vargs = if o.verus_args.is_empty() {
        vec!["--triggers-mode".to_string(), "silent".to_string()]
    } else {
        o.verus_args.clone()
    };
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mem_jobs = (crate::verify::mem_usable_mb().unwrap_or(8192) / 3072).max(1) as usize;
    let jobs = o.jobs.unwrap_or(cpus.min(mem_jobs)).max(1);
    let n_roots = o.roots.len();
    let n_mut = mutants.len();
    let queue: Vec<Job> = o
        .roots
        .iter()
        .cloned()
        .map(Job::Root)
        .chain(mutants.into_iter().map(Job::Mutant))
        .collect();
    let scratch = std::env::temp_dir().join(format!("justrust-verus-{}", std::process::id()));
    std::fs::create_dir_all(&scratch)?;
    let start = Instant::now();
    let next = Mutex::new(0usize);
    let results_v: Mutex<Vec<(usize, Outcome)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..jobs.min(queue.len()) {
            s.spawn(|| {
                loop {
                    let i = {
                        let mut n = next.lock().unwrap();
                        let i = *n;
                        *n += 1;
                        i
                    };
                    let Some(job) = queue.get(i) else { break };
                    let r = run_job(job, &verus, &vargs, &menv, o.roots_by_path, &scratch, i);
                    results_v.lock().unwrap().push((i, r));
                }
            });
        }
    });
    let _ = std::fs::remove_dir_all(&scratch);
    let mut res = results_v.into_inner().unwrap();
    res.sort_by_key(|r| r.0);
    let mut fails = 0;
    let (mut roots_ok, mut killed) = (0, 0);
    for (i, r) in &res {
        match r {
            Outcome::Pass(m) => {
                if *i < n_roots {
                    roots_ok += 1;
                    println!("  {m}");
                } else {
                    killed += 1;
                }
            }
            Outcome::Fail(m, detail) => {
                fails += 1;
                if !detail.is_empty() {
                    for l in detail.lines() {
                        eprintln!("  | {l}");
                    }
                }
                eprintln!("justrust verify: FAIL {m}");
            }
        }
    }
    let secs = start.elapsed().as_secs_f64();
    let mutant_note = if n_mut > 0 {
        format!(", {killed}/{n_mut} mutants killed")
    } else {
        String::new()
    };
    if fails == 0 {
        println!(
            "justrust verify: ok: verus {VERUS_VERSION}: {roots_ok}/{n_roots} roots verified{mutant_note} in {secs:.0}s (-j {jobs})"
        );
        Ok(0)
    } else {
        eprintln!(
            "justrust verify: FAILED: verus: {roots_ok}/{n_roots} roots verified{mutant_note}, {fails} failures in {secs:.0}s"
        );
        Ok(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bash_mutant_array() {
        let t = "MUTANTS=(\n  \"crates/h/verus/a.rs|crates/h/src/a.rs|x \\& 3 != 0|x \\& 1 != 0|cpl\"\n  \"bad|line\"\n)\n";
        let m = parse_mutants(t);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].old, "x & 3 != 0");
        assert_eq!(m[0].new, "x & 1 != 0");
        assert_eq!(m[0].what, "cpl");
    }

    #[test]
    fn parses_verification_results() {
        assert_eq!(
            results("verification results:: 12 verified, 0 errors"),
            Some((12, 0))
        );
        assert_eq!(
            results("x\nverification results:: 3 verified, 1 errors\n"),
            Some((3, 1))
        );
        assert_eq!(results("error: cannot find"), None);
    }

    #[test]
    fn root_policy_allows_only_path_mods() {
        let ok = "// c\n#![allow(x)]\n#[path = \"../src/a.rs\"]\npub mod a;\nfn main() {}\n";
        assert!(root_violations(ok).is_empty());
        assert_eq!(root_violations("fn f() {}\n"), ["fn f() {}"]);
    }

    #[test]
    fn options_parse() {
        let o = parse(vec![
            "--verus".into(),
            "r.rs".into(),
            "--mutants".into(),
            "m".into(),
            "-j".into(),
            "4".into(),
        ])
        .unwrap();
        assert_eq!(o.roots, ["r.rs"]);
        assert_eq!(o.mutants.as_deref(), Some("m"));
        assert_eq!(o.jobs, Some(4));
    }
}
