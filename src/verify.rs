//! Native Kani formal verification subcommand (`justrust verify`).
//!
//! Runs `cargo kani` with pass-through arguments (`-p`, `--harness`, etc.),
//! parses CBMC/Kani verification output, and prints a concise `justrust` verdict
//! with failing harness names and counterexample/check details on failure.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::Command;
use std::time::Instant;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct KaniSummary {
    pub passed: usize,
    pub failed: usize,
    pub total: usize,
    pub failed_lines: Vec<String>,
}

/// Parse `cargo kani` stdout/stderr into a structured verification summary.
pub fn parse_kani_output(output: &str) -> KaniSummary {
    let mut summary = KaniSummary::default();
    let mut current_harness: Option<String> = None;

    for raw in output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("Checking harness ") {
            current_harness = Some(rest.trim_end_matches("...").to_string());
        } else if line.contains("VERIFICATION:- SUCCESSFUL") {
            summary.passed += 1;
            summary.total += 1;
        } else if line.contains("VERIFICATION:- FAILED") {
            summary.failed += 1;
            summary.total += 1;
            if let Some(ref h) = current_harness {
                summary.failed_lines.push(format!("FAIL harness {h}"));
            }
        } else if line.starts_with("Failed Checks:")
            || line.starts_with("** ") && line.contains("FAILED")
            || line.starts_with("Status: FAILURE")
        {
            summary.failed_lines.push(line.to_string());
        }
    }

    summary
}

/// Execute `justrust verify <args...>` via `cargo kani`.
pub fn run(args: Vec<OsString>) -> Result<i32> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let start = Instant::now();

    let out = Command::new(&cargo)
        .arg("kani")
        .args(&args)
        .output()
        .with_context(|| "failed to invoke `cargo kani`")?;

    let elapsed = start.elapsed().as_secs_f64();
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    if !out.status.success()
        && (combined.contains("no such command: `kani`")
            || combined.contains("error: no such subcommand: `kani`"))
    {
        eprintln!(
            "justrust verify: kani-verifier is not installed. Run:\n  cargo install --locked kani-verifier && cargo kani setup"
        );
        return Ok(127);
    }

    let summary = parse_kani_output(&combined);
    let code = out.status.code().unwrap_or(1);

    if out.status.success() {
        println!(
            "justrust verify: ok: {} harness{} verified in {:.1}s",
            summary.passed,
            if summary.passed == 1 { "" } else { "es" },
            elapsed
        );
    } else {
        if summary.failed_lines.is_empty() {
            // Surface compiler/setup errors verbatim when Kani failed before verification.
            eprint!("{}", String::from_utf8_lossy(&out.stderr));
        } else {
            for line in &summary.failed_lines {
                eprintln!("  {line}");
            }
        }
        eprintln!(
            "justrust verify: FAILED: {} of {} harness{} failed in {:.1}s",
            summary.failed,
            summary.total,
            if summary.total == 1 { "" } else { "es" },
            elapsed
        );
    }

    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_successful_kani_run() {
        let sample = "\
Checking harness proofs::prove_uaccess_never_crosses_kernel_boundary...
VERIFICATION:- SUCCESSFUL
Checking harness proofs::prove_page_flags_wx_invariant...
VERIFICATION:- SUCCESSFUL
Complete - 2 successfully verified harnesses, 0 failures, 2 total.
";
        let s = parse_kani_output(sample);
        assert_eq!(s.passed, 2);
        assert_eq!(s.failed, 0);
        assert_eq!(s.total, 2);
        assert!(s.failed_lines.is_empty());
    }

    #[test]
    fn parses_failed_kani_run_with_failed_checks() {
        let sample = "\
Checking harness proofs::prove_bad_invariant...
Status: FAILURE
Failed Checks: valid user range must never overflow u64
VERIFICATION:- FAILED
";
        let s = parse_kani_output(sample);
        assert_eq!(s.passed, 0);
        assert_eq!(s.failed, 1);
        assert_eq!(s.total, 1);
        assert!(
            s.failed_lines
                .iter()
                .any(|l| l.contains("prove_bad_invariant"))
        );
        assert!(s.failed_lines.iter().any(|l| l.contains("Failed Checks:")));
    }
}
