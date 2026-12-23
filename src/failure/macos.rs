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

// Clang names the missing include immediately after `error:`, even when
// bindgen wraps the diagnostic. Don't match a similarly named project path.
fn audio_header(text: &str) -> bool {
    let message = text.rsplit_once("error: ").map_or(text, |(_, msg)| msg);
    let include = message
        .strip_prefix("file not found: ")
        .or_else(|| message.strip_prefix("no such file or directory: "))
        .unwrap_or(message)
        .split_ascii_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(['\'', '"', '<', '>', ':']);
    let Some((framework, name)) = include.split_once('/') else {
        return false;
    };
    matches!(framework, "audiounit" | "audiotoolbox" | "coreaudio") && name.ends_with(".h")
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
        && (audio_header(&text)
            || any(&[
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
            ]))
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

enum Scope {
    General,
    AfterBuildError,
}

fn scan<S: AsRef<str>>(lines: impl Iterator<Item = S>, scope: Scope) -> Option<&'static Issue> {
    // Cargo echoes a failing build script's stdout *on stderr*. Don't mistake
    // arbitrary stdout, including rerun-if-env-changed lines, for a diagnosis.
    let mut stdout = false;
    let mut stderr = lines.filter(|line| {
        match line.as_ref().trim() {
            "--- stdout" => stdout = true,
            "--- stderr" => stdout = false,
            _ => return !stdout,
        }
        false
    });
    if matches!(scope, Scope::AfterBuildError) {
        // Require Cargo's first top-level error, not a warning, quoted source
        // or a build script's own indented output, to confirm a build ran.
        let first = stderr.find(|line| line.as_ref().starts_with("error: "))?;
        if !first
            .as_ref()
            .starts_with("error: failed to run custom build command for ")
        {
            return None;
        }
    }
    stderr.find_map(|line| line_issue(line.as_ref()))
}

fn eligible(args: &[String], tests_failed: u64, f: &Failure) -> Option<Scope> {
    let evidence = f.evidence.as_deref().unwrap_or_default();
    if tests_failed != 0
        || !crate::remote_artifacts::build_target(args).is_some_and(crate::darwin_tools::supported)
        || !matches!(f.class, Class::UserCode | Class::Unknown)
        || evidence.contains("error[E")
    {
        return None;
    }
    match f.reason.as_str() {
        "a test or build script panicked"
        | "build script failed"
        | "build script panicked"
        | "compile error in the code"
        | "no recognized cause" => Some(Scope::General),
        // Older clients treated a stale profile override as a usage error.
        // Require a real script failure in the retained log as well.
        "cargo rejected the command" if evidence.starts_with("warning: profile package spec ") => {
            Some(Scope::AfterBuildError)
        }
        _ => None,
    }
}

pub(super) fn refine(args: &[String], input: &super::Input<'_>, f: &Failure) -> Option<Failure> {
    let scope = eligible(args, input.tests_failed, f)?;
    scan(input.lines.iter().copied(), scope).map(Issue::failure)
}

// Older clients only retained a generic cause. `show` can refine it offline
// without changing the saved summary, uploading logs or running Cargo again.
pub(crate) fn saved(summary: &crate::summary::Summary, dir: &Path) -> Option<Failure> {
    if summary.exit == 0 {
        return None;
    }
    let scope = eligible(
        &summary.args,
        summary.tests.failed,
        summary.diagnostics.failure.as_ref()?,
    )?;
    let file = std::fs::File::open(dir.join("output.jsonl")).ok()?;
    saved_issue(file, scope).ok().flatten().map(Issue::failure)
}

fn saved_issue(
    mut file: impl Read + Seek,
    scope: Scope,
) -> std::io::Result<Option<&'static Issue>> {
    // Concurrent build scripts can emit more than 256 KiB after the first failure.
    const LIMIT: u64 = 512 * 1024;
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(size.saturating_sub(LIMIT)))?;
    let mut data = Vec::new();
    file.take(LIMIT).read_to_end(&mut data)?;
    let lines = data
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<crate::record::OutputLine>(line).ok())
        .filter(|line| line.s == "e")
        .map(|line| line.l);
    Ok(scan(lines, scope))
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
    const AUDIO_ERROR: &str =
        "  /private/wrapper.h:1:10: fatal error: 'AudioUnit/AudioUnit.h' file not found";
    const BINDGEN: &str = r#"  Unable to generate bindings: ClangDiagnostic("/private/wrapper.h:1:10: fatal error: 'AudioUnit/AudioUnit.h' file not found\n")"#;
    const PROFILE_WARNING: &str =
        "warning: profile package spec `unused` in profile `dev` did not match any packages";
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
                APPLE,
                vec![
                    PROFILE_WARNING,
                    BUILD,
                    "--- stdout",
                    "cargo:rerun-if-changed=wrapper.h",
                    "--- stderr",
                    PANIC,
                    BINDGEN,
                    BUILD,
                ],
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
    fn missing_audio_includes_survive_a_later_build_failure() {
        for error in [
            AUDIO_ERROR,
            "fatal error: 'AudioToolbox/AudioServices.h' file not found",
            "fatal error: CoreAudio/CoreAudio.h: No such file or directory",
            "clang: error: no such file or directory: 'AudioToolbox/AudioToolbox.h'",
        ] {
            let lines = [BUILD, "--- stderr", error, PANIC, BUILD];
            assert_eq!(
                classify(APPLE, &lines, 101, 0),
                Some(HEADER.failure()),
                "{error}"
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
            "warning: 'AudioUnit/AudioUnit.h' file not found",
            "cargo:warning=fatal error: 'AudioToolbox/AudioToolbox.h' file not found",
            "12 | panic!(\"fatal error: 'CoreAudio/CoreAudio.h' file not found\");",
            "#include <AudioUnit/AudioUnit.h>",
            "fatal error: 'MyCoreAudio/Private.h' file not found",
            "fatal error: 'AudioUnit/AudioUnit.hpp' file not found",
            "fatal error: 'private.h' file not found while including 'AudioUnit/AudioUnit.h'",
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
    fn historical_usage_warning_needs_a_real_build_failure_before_sdk_stderr() {
        let indented = format!("  {BUILD}");
        let usage = "error: unexpected argument '--bad'";
        let dependency = "error: no matching package named `missing` found";
        for lines in [
            vec![PROFILE_WARNING, AUDIO_ERROR],
            vec![PROFILE_WARNING, AUDIO_ERROR, BUILD, PANIC],
            vec![PROFILE_WARNING, indented.as_str(), AUDIO_ERROR],
            vec![
                PROFILE_WARNING,
                "--- stdout",
                BUILD,
                "--- stderr",
                AUDIO_ERROR,
            ],
            vec![
                PROFILE_WARNING,
                BUILD,
                "--- stdout",
                AUDIO_ERROR,
                "--- stderr",
                PANIC,
            ],
            vec![PROFILE_WARNING, usage, BUILD, AUDIO_ERROR],
        ] {
            assert!(
                scan(lines.iter(), Scope::AfterBuildError).is_none(),
                "{lines:?}"
            );
        }
        for lines in [
            vec![PROFILE_WARNING, usage, BUILD, AUDIO_ERROR],
            vec![BUILD, usage, AUDIO_ERROR],
            vec![BUILD, dependency, AUDIO_ERROR],
        ] {
            let f = classify(APPLE, &lines, 101, 0).unwrap();
            assert_eq!(f.reason, "cargo rejected the command", "{lines:?}");
        }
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
        let row = |s: &str, l: &str| serde_json::json!({"t":1.0,"s":s,"l":l}).to_string();
        let stdout = row("o", FRAMEWORK_ERROR);
        let stderr = row("e", FRAMEWORK_ERROR);
        let data = format!("bad json\n{stdout}\n{stderr}\n");
        let parse = |input: &str| saved_issue(Cursor::new(input), Scope::General).unwrap();
        assert_eq!(parse(&data).unwrap().detail, FRAMEWORK.detail);
        assert!(parse(&stdout).is_none());
        let large = data + &" ".repeat(512 * 1024);
        assert!(parse(&large).is_none());

        let tmp = tempfile::tempdir().unwrap();
        let mut summary = crate::summary::Summary {
            exit: 101,
            args: APPLE.split_whitespace().map(String::from).collect(),
            ..Default::default()
        };
        summary.diagnostics.failure = classify(APPLE, &[PANIC], 101, 0);
        assert!(saved(&summary, tmp.path()).is_none());
        let log = tmp.path().join("output.jsonl");
        std::fs::write(&log, &stderr).unwrap();
        assert_eq!(
            saved(&summary, tmp.path()).unwrap().reason,
            FRAMEWORK.reason
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap(), stderr);
        summary.diagnostics.failure = Some(Failure {
            class: Class::UserCode,
            reason: "cargo rejected the command".into(),
            evidence: Some(PROFILE_WARNING.into()),
        });
        assert!(saved(&summary, tmp.path()).is_none());
        let warm = format!(
            "{}\n{}\n{}\n{}",
            row("e", BUILD),
            row("e", "--- stderr"),
            row("e", BINDGEN),
            " ".repeat(280 * 1024)
        );
        std::fs::write(&log, warm).unwrap();
        assert_eq!(saved(&summary, tmp.path()).unwrap(), HEADER.failure());
        summary.exit = 0;
        assert!(saved(&summary, tmp.path()).is_none());
    }
}
