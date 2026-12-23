//! Recognize missing Apple build inputs, not merely an Apple target or a panic.
//! Never put a tool's output, SDK path, header or framework name on the wire.

use super::{Class, Failure};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) struct Issue {
    pub detail: &'static str,
    pub reason: &'static str,
    pub help: &'static str,
}

const TOOL: Issue = Issue {
    detail: "macos_sdk_tool",
    reason: "macOS SDK: Xcode tool unavailable",
    help: "Build on a Mac with the required Xcode tools. A final link on a Mac cannot run a build script that needs xcrun.",
};
const SDK: Issue = Issue {
    detail: "macos_sdk_missing",
    reason: "macOS SDK not found",
    help: "Check `xcrun --sdk macosx --show-sdk-path` on a Mac. Hosted Linux cross-builds do not include the full Apple SDK.",
};
const HEADER: Issue = Issue {
    detail: "macos_sdk_header",
    reason: "macOS SDK header not found",
    help: "Compile on a Mac with the required SDK headers. A final link on a Mac cannot supply compile-time headers.",
};
const FRAMEWORK: Issue = Issue {
    detail: "macos_sdk_framework",
    reason: "macOS framework not found at link time",
    help: "Check the framework and search paths. For a final SDK link only, use `justrust macos-link build` with a trusted Mac.",
};

impl Issue {
    fn failure(&self) -> Failure {
        Failure {
            class: Class::Toolchain,
            reason: self.reason.into(),
            evidence: None,
        }
    }
}

impl Failure {
    // Reuse the existing summary and hosted failure_reason protocol, including
    // when the initiating client and the worker are on different releases.
    pub(crate) fn macos_sdk(&self) -> Option<&'static Issue> {
        [&TOOL, &SDK, &HEADER, &FRAMEWORK]
            .into_iter()
            .find(|issue| self.class == Class::Toolchain && self.reason == issue.reason)
    }

    pub(crate) fn needs_stock_verification(&self) -> bool {
        // A different rustc cannot supply Apple build tools or headers. Never
        // replay a build script just because we now recognize this limitation.
        self.class == Class::Toolchain && self.macos_sdk().is_none()
    }
}

pub(crate) fn line_issue(line: &str) -> Option<&'static Issue> {
    let line = line.trim_start();
    if line.is_empty()
        || line.starts_with(['|', '^'])
        || line.len() > 16 * 1024
        || line.starts_with(|c: char| c.is_ascii_digit()) && line.contains('|')
        || [
            "warning:",
            "cargo:warning=",
            "cargo::warning=",
            "Running `",
            "Fresh ",
            "Compiling ",
            "Checking ",
            "error: failed to run custom build command",
            "error: could not compile ",
            "error: linking with ",
            "process didn't exit successfully:",
            "= note: \"",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
    {
        return None;
    }
    let text = line.to_ascii_lowercase();
    let any = |words: &[&str]| words.iter().any(|word| text.contains(word));
    if any(&[
        "framework not found",
        "could not find framework",
        "unable to find framework",
    ]) || (text.contains("framework '") && text.contains("' not found"))
    {
        return Some(&FRAMEWORK);
    }
    if any(&["file not found", "no such file or directory"])
        && text.contains(".h")
        && any(&[
            "corefoundation/",
            "foundation/",
            "appkit/",
            "security/security.h",
            "objc/objc.h",
            "coregraphics/",
            "cocoa/",
            "iokit/",
            "metal/",
            "systemconfiguration/",
            "dispatch/dispatch.h",
            "targetconditionals.h",
            "availability.h",
            "macosx.sdk/usr/include/",
        ])
    {
        return Some(&HEADER);
    }
    let absent = any(&[
        "not found",
        "no such file",
        "notfound",
        "not installed",
        "cannot find",
        "could not find",
        "couldn't find",
        "failed to",
        "unable to",
        "missing",
        "cannot be located",
        "could not locate",
        "not available",
        "not set",
        "not configured",
        "requires ",
        "is required",
        "no macos sdk",
        "no apple sdk",
        " failed",
        "not be found",
    ]);
    let tool = any(&[
        "xcrun",
        "xcodebuild",
        "xcode-select",
        "requires xcode",
        "xcode is required",
        "xcode is not installed",
    ]);
    if tool
        && any(&[
            "no such file or directory",
            "notfound",
            "command not found",
            "failed to execute",
            "os error 2",
        ])
    {
        return Some(&TOOL);
    }
    if absent
        && (any(&[
            "macos sdk",
            "macosx sdk",
            "apple sdk",
            "macosx.sdk",
            "sdkroot",
            "sdk \"macosx\"",
            "sdk 'macosx'",
        ]) || (text.contains("sdk path") && text.contains("macosx")))
    {
        return Some(&SDK);
    }
    if any(&[
        "xcrun: error:",
        "xcode-select: error:",
        "invalid active developer path",
    ]) || (absent && tool)
    {
        return Some(&TOOL);
    }
    None
}

// Cargo echoes a failing build script's stdout *on stderr*. Don't mistake
// arbitrary stdout, including rerun-if-env-changed lines, for a diagnosis.
fn scan<'a>(lines: impl Iterator<Item = &'a str>) -> Option<&'static Issue> {
    let mut stdout = false;
    for line in lines {
        match line.trim() {
            "--- stdout" => stdout = true,
            "--- stderr" => stdout = false,
            _ if !stdout => {
                if let Some(issue) = line_issue(line) {
                    return Some(issue);
                }
            }
            _ => {}
        }
    }
    None
}

fn eligible(args: &[String], tests_failed: u64, f: &Failure) -> bool {
    tests_failed == 0
        && crate::remote_artifacts::build_target(args).is_some_and(crate::darwin_tools::supported)
        && matches!(f.class, Class::UserCode | Class::Unknown)
        && matches!(
            f.reason.as_str(),
            "a test or build script panicked"
                | "build script failed"
                | "build script panicked"
                | "compile error in the code"
                | "no recognized cause"
        )
        && !f
            .evidence
            .as_deref()
            .is_some_and(|line| line.contains("error[E"))
}

pub(super) fn refine(args: &[String], input: &super::Input<'_>, f: &Failure) -> Option<Failure> {
    if !eligible(args, input.tests_failed, f) {
        return None;
    }
    scan(input.lines.iter().copied()).map(Issue::failure)
}

// Older clients only retained a generic cause. `show` can refine it offline
// without changing the saved summary, uploading logs or running Cargo again.
pub(crate) fn saved(summary: &crate::summary::Summary, dir: &Path) -> Option<Failure> {
    if summary.exit == 0
        || !eligible(
            &summary.args,
            summary.tests.failed,
            summary.diagnostics.failure.as_ref()?,
        )
    {
        return None;
    }
    let file = std::fs::File::open(dir.join("output.jsonl")).ok()?;
    saved_issue(file).ok().flatten().map(Issue::failure)
}

fn saved_issue(mut file: impl Read + Seek) -> std::io::Result<Option<&'static Issue>> {
    const LIMIT: u64 = 256 * 1024;
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(size.saturating_sub(LIMIT)))?;
    let mut data = Vec::new();
    file.take(LIMIT).read_to_end(&mut data)?;
    let lines: Vec<_> = data
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<crate::record::OutputLine>(line).ok())
        .filter(|line| line.s == "e")
        .collect();
    Ok(scan(lines.iter().map(|line| line.l.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::{Input, classify_command, verdict_tag, wire};
    use std::io::Cursor;

    fn classify(args: &str, lines: &[&str], exit: i32, tests_failed: u64) -> Option<Failure> {
        let args = args
            .split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>();
        let compile = lines
            .iter()
            .any(|l| l.starts_with("error: linking") || l.starts_with("error[E"));
        classify_command(
            &args,
            &Input {
                exit,
                subcommand: &args[0],
                lines,
                compile_failed: compile,
                compile_errors: usize::from(compile),
                environment_fault: None,
                tests_failed,
                unit_exits: &[],
                units_ran: 1,
            },
        )
    }

    const APPLE: &str = "build --locked --target aarch64-apple-darwin";
    const BUILD: &str = "error: failed to run custom build command for private-package";
    const PANIC: &str = "thread 'main' panicked at /private/source/build.rs:7:14:";
    const XCRUN: &str = "failed to find macOS SDK via xcrun: Os { code: 2, kind: NotFound, message: \"No such file or directory\" }";
    const FRAMEWORK_ERROR: &str =
        " = note: rust-lld: error: framework not found for -framework PrivateFramework";

    #[test]
    fn sdk_failures_have_fixed_safe_reasons_and_stage_specific_help() {
        for (command, lines, issue) in [
            (
                APPLE,
                vec![
                    BUILD,
                    "--- stdout",
                    "cargo:rerun-if-changed=build.rs",
                    "--- stderr",
                    PANIC,
                    XCRUN,
                ],
                &TOOL,
            ),
            (
                APPLE,
                vec![
                    BUILD,
                    PANIC,
                    "xcrun: error: SDK \"macosx\" cannot be located",
                ],
                &SDK,
            ),
            (
                APPLE,
                vec![BUILD, "fatal error: 'AppKit/AppKit.h' file not found"],
                &HEADER,
            ),
            (
                "build --target=x86_64-apple-darwin",
                vec!["error: linking with /private/ld failed", FRAMEWORK_ERROR],
                &FRAMEWORK,
            ),
        ] {
            let f = classify(command, &lines, 101, 0).unwrap();
            assert_eq!(f.macos_sdk().unwrap().detail, issue.detail);
            assert_eq!(wire(&f, 1, 0), (Class::Toolchain, issue.reason.to_string()));
            assert!(!f.needs_stock_verification());
            assert!(f.evidence.is_none());
            let tag = verdict_tag(&f);
            assert!(tag.contains(issue.help));
            assert!(!tag.contains("JUSTRUST_REMOTE") && !tag.to_lowercase().contains("private"));
            assert_eq!(
                tag.contains("macos-link build"),
                issue.detail == FRAMEWORK.detail
            );
        }
    }

    #[test]
    fn sdk_requires_a_single_apple_target_and_specific_failure_evidence() {
        for args in [
            "build",
            "build --target x86_64-unknown-linux-gnu",
            "test -- --target=aarch64-apple-darwin",
            "build --target=x86_64-apple-darwin --target aarch64-apple-darwin",
            "build --target /private/aarch64-apple-darwin.json",
        ] {
            let f = classify(args, &[BUILD, PANIC, XCRUN], 101, 0).unwrap();
            assert_eq!(f.reason, "build script panicked", "{args}");
        }
        for note in [
            "assertion failed",
            "SDKROOT=/Applications/Xcode.app/MacOSX.sdk",
            "xcrun --sdk macosx",
            "warning: xcrun: error: ignored",
            "14 | panic!(\"macOS SDK not found\");",
            "file not found: private.h",
            "error: failed to run custom build command for xcrun-helper",
            "process didn't exit successfully: xcrun-helper failed",
            "note: macOS SDK header support",
        ] {
            assert_eq!(
                classify(APPLE, &[BUILD, PANIC, note], 101, 0)
                    .unwrap()
                    .reason,
                "build script panicked",
                "{note}"
            );
        }
        let linker = "error: linking with /private/MacOSX.sdk/rust-lld failed";
        let f = classify(APPLE, &[linker], 101, 0).unwrap();
        assert_eq!(f.reason, "compile error in the code");
        assert_eq!(wire(&f, 1, 0).1, "compile error");
        assert!(classify(APPLE, &[XCRUN], 0, 0).is_none());
        assert!(
            classify(
                APPLE,
                &[BUILD, "--- stdout", XCRUN, "--- stderr", PANIC],
                101,
                0
            )
            .unwrap()
            .macos_sdk()
            .is_none()
        );
    }

    #[test]
    fn sdk_does_not_override_stronger_failures() {
        for (line, exit, tests, expected) in [
            (
                "error[E0308]: mismatched types",
                101,
                0,
                "compile error in the code",
            ),
            (
                "error: internal compiler error",
                101,
                0,
                "rustc internal compiler error",
            ),
            ("No space left on device", 101, 0, "disk full"),
            (PANIC, 101, 1, "tests failed"),
            (PANIC, 143, 0, "interrupted"),
        ] {
            let f = classify(APPLE, &[line, XCRUN], exit, tests).unwrap();
            assert_eq!(f.reason, expected);
            assert_eq!(
                f.needs_stock_verification(),
                expected == "rustc internal compiler error"
            );
        }
    }

    #[test]
    fn historical_sdk_notes_are_parsed_from_bounded_stderr_records_only() {
        let row = |s: &str| serde_json::json!({"t":1.0,"s":s,"l":FRAMEWORK_ERROR}).to_string();
        let data = format!("bad json\n{}\n{}\n", row("o"), row("e"));
        assert_eq!(
            saved_issue(Cursor::new(&data)).unwrap().unwrap().detail,
            FRAMEWORK.detail
        );
        assert!(saved_issue(Cursor::new(row("o"))).unwrap().is_none());
        let large = data + &" ".repeat(256 * 1024);
        assert!(saved_issue(Cursor::new(large)).unwrap().is_none());

        let tmp = tempfile::tempdir().unwrap();
        let mut summary = crate::summary::Summary {
            exit: 101,
            args: APPLE.split_whitespace().map(String::from).collect(),
            ..Default::default()
        };
        summary.diagnostics.failure = classify(APPLE, &[PANIC], 101, 0);
        assert!(saved(&summary, tmp.path()).is_none());
        let log = tmp.path().join("output.jsonl");
        std::fs::write(&log, row("e")).unwrap();
        assert_eq!(
            saved(&summary, tmp.path()).unwrap().reason,
            FRAMEWORK.reason
        );
        assert_eq!(std::fs::read_to_string(log).unwrap(), row("e"));
        summary.exit = 0;
        assert!(saved(&summary, tmp.path()).is_none());
    }
}
