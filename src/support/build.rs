use super::Target;
use crate::remote_artifacts::{build_target, test_no_run};
use crate::remote_build;
use anyhow::{Result, ensure};
use std::io::{Read, Seek, SeekFrom};

// Nothing here accepts a command or a path from the service. A watch holds
// this exact invocation for its lifetime, including the customer's options.
pub(super) struct Invocation {
    pub(super) args: Vec<String>,
    target: Target,
}

pub(super) struct Outcome {
    pub id: Option<String>,
    pub exit: i32,
    pub category: &'static str,
}

impl Invocation {
    pub fn new(mut args: Vec<String>, target: Target, watch: bool) -> Result<Self> {
        ensure!(
            matches!(
                args.first().map(String::as_str),
                Some("build" | "check" | "clippy" | "test")
            ),
            "support accepts a build, check, clippy or test command only"
        );
        let mut opts = args.iter().take_while(|s| s.as_str() != "--");
        ensure!(
            !opts.clone().any(|s| matches!(
                s.split('=').next().unwrap_or_default(),
                "--manifest-path"
                    | "--config"
                    | "--target-dir"
                    | "--artifact-dir"
                    | "--out-dir"
                    | "--build-dir"
                    | "--lockfile-path"
                    | "--host-platform"
                    | "--platform"
                    | "--local"
                    | "--auto"
                    | "--remote"
                    | "--help"
                    | "-h"
                    | "-C"
            ) || s.starts_with("-Z")
                || s.starts_with("-C")
                || s.starts_with('@')),
            "support needs the project root, unmodified output paths and no route or config overrides"
        );
        ensure!(
            args[0] != "test"
                || target == Target::Linux
                || (target != Target::Wasm && test_no_run(&args)),
            "hosted Linux cannot execute this target's tests. For macOS, use 'test --no-run' to compile them and run the executables on a Mac"
        );
        let locked = opts.any(|s| matches!(s.as_str(), "--locked" | "--frozen"));
        match build_target(&args) {
            Some(t) => ensure!(
                t == target.name(),
                "expected only --target {}",
                target.name()
            ),
            None => args.insert(1, format!("--target={}", target.name())),
        }
        if watch && !locked {
            args.insert(1, "--locked".into());
        }
        Ok(Self { args, target })
    }

    pub fn label(&self) -> &str {
        if test_no_run(&self.args) {
            "test-no-run"
        } else {
            &self.args[0]
        }
    }

    pub fn execute(&self) -> Outcome {
        eprintln!("justrust: remote (authorized hosted support, no local fallback)");
        match remote_build::run_remote(&self.args[0], &self.args[1..], true) {
            Ok(Ok(run)) => {
                let category = if run.cancelled {
                    "cancelled"
                } else if run.code == 0 {
                    "ok"
                } else {
                    reason(&run.run_id, self.target)
                };
                if category == "sdk" {
                    eprintln!(
                        "justrust support: this Linux worker has no Apple SDK. If frameworks are only needed at link time, use 'justrust macos-link prepare'. SDK-dependent build scripts require a Mac."
                    );
                }
                Outcome {
                    id: Some(run.run_id),
                    exit: run.code,
                    category,
                }
            }
            Ok(Err(failure)) => {
                eprintln!(
                    "justrust support: {}",
                    crate::nolocal::without_local_promise(&failure.0)
                );
                let category = if failure.is_billing() {
                    "billing"
                } else if failure.is_client_side() {
                    "client"
                } else {
                    "infra"
                };
                Outcome {
                    id: None,
                    exit: 1,
                    category,
                }
            }
            Err(e) => {
                eprintln!("justrust support: hosted build failed: {e:#}");
                Outcome {
                    id: None,
                    exit: 1,
                    category: "infra",
                }
            }
        }
    }
}

// Only report a fixed diagnostic category. Even when a compiler message
// contains a path, a token or a line of source, it stays in normal build logs.
fn reason(run: &str, target: Target) -> &'static str {
    let Ok(dir) = crate::paths::runs_dir() else {
        return "build";
    };
    let dir = dir.join(run);
    let Ok(data) = std::fs::read(dir.join("summary.json")) else {
        return "build";
    };
    let Ok(summary) = serde_json::from_slice::<crate::summary::Summary>(&data) else {
        return "build";
    };
    let failure = summary.diagnostics.failure.as_ref();
    if failure.is_some_and(|f| f.class == crate::failure::Class::Infra) {
        return "infra";
    }
    if summary.tests.failed > 0 {
        return "test";
    }
    let error = [
        summary.diagnostics.first_error.as_deref(),
        failure.map(|f| f.reason.as_str()),
        failure.and_then(|f| f.evidence.as_deref()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    // rustc's first line is often just 'linking ... failed'. The missing
    // framework or SDK header is identified in a later build-script note.
    if matches!(target, Target::Apple | Target::Intel)
        && let Ok(file) = std::fs::File::open(dir.join("output.jsonl"))
        && sdk_note(file).unwrap_or(false)
    {
        return "sdk";
    }
    classify(&error)
}

pub(super) fn sdk_note(mut file: impl Read + Seek) -> std::io::Result<bool> {
    const LIMIT: u64 = 256 * 1024;
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(size.saturating_sub(LIMIT)))?;
    let mut data = Vec::new();
    file.take(LIMIT).read_to_end(&mut data)?;
    Ok(classify(&String::from_utf8_lossy(&data)) == "sdk")
}

pub(super) fn classify(text: &str) -> &'static str {
    let text = text.to_ascii_lowercase();
    let any = |terms: &[&str]| terms.iter().any(|s| text.contains(s));
    if any(&[
        "framework not found",
        "could not find framework",
        "apple sdk",
        "macosx.sdk",
        "xcrun:",
        "xcode-select:",
        "requires xcode",
    ]) || (text.contains("file not found")
        && any(&[
            "corefoundation/",
            "foundation/",
            "appkit/",
            "security/security.h",
            "objc/objc.h",
        ]))
    {
        "sdk"
    } else if any(&["linking with", "linker", "undefined symbol", "ld64"]) {
        "link"
    } else if any(&[
        "target may not be installed",
        "unknown target",
        "unsupported target",
    ]) {
        "target"
    } else if any(&[
        "failed to download",
        "dependency",
        "failed to fetch",
        "lock file",
    ]) {
        "dependency"
    } else if any(&["error[e", "compile error", "rustc"]) {
        "rust"
    } else {
        "build"
    }
}
