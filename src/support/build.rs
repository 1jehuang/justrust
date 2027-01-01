use super::Target;
use crate::remote_artifacts::{build_target, test_no_run};
use crate::remote_build;
use anyhow::{Result, ensure};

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
    pub(super) fn replay(args: Vec<String>) -> Result<Self> {
        ensure!(
            args.first().is_none_or(|s| s != "test") || test_no_run(&args),
            "support replay is compile-only"
        );
        let selected = build_target(&args);
        let target = match selected {
            None | Some("x86_64-unknown-linux-gnu") => Target::Linux,
            Some("aarch64-apple-darwin") => Target::Apple,
            Some("x86_64-apple-darwin") => Target::Intel,
            Some("wasm32-unknown-unknown") => Target::Wasm,
            _ => anyhow::bail!("unsupported hosted support target"),
        };
        let implicit = selected.is_none();
        let mut invocation = Self::new(args, target, true)?;
        // A synthetic --target changes Cargo's configuration, including
        // which build scripts see RUSTFLAGS. Keep an implicit Linux host.
        if implicit {
            let inserted = invocation
                .args
                .iter()
                .position(|a| a == "--target=x86_64-unknown-linux-gnu")
                .expect("an implicit target is made explicit for a watch");
            invocation.args.remove(inserted);
        }
        Ok(invocation)
    }

    pub(super) fn target(&self) -> Target {
        self.target
    }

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
        && (failure.is_some_and(|f| f.macos_sdk().is_some())
            || crate::failure::macos::saved(&summary, &dir).is_some())
    {
        return "sdk";
    }
    classify(&error, target)
}

pub(super) fn classify(text: &str, target: Target) -> &'static str {
    let text = text.to_ascii_lowercase();
    let any = |terms: &[&str]| terms.iter().any(|s| text.contains(s));
    if matches!(target, Target::Apple | Target::Intel)
        && text
            .lines()
            .any(|line| crate::failure::macos::line_issue(line).is_some())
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

#[cfg(test)]
mod replay_tests {
    use super::*;
    fn command(args: &str) -> Result<Invocation> {
        Invocation::replay(args.split_ascii_whitespace().map(String::from).collect())
    }

    #[test]
    fn replay_is_locked_and_preserves_implicit_target_and_trailing_flags() {
        let cmd = command("clippy -- -D warnings").unwrap();
        assert_eq!(cmd.target(), Target::Linux);
        assert_eq!(cmd.args, ["clippy", "--locked", "--", "-D", "warnings"]);
        let cmd = command("build --frozen --target=aarch64-apple-darwin --release").unwrap();
        assert_eq!(cmd.target(), Target::Apple);
        assert_eq!(
            cmd.args,
            [
                "build",
                "--frozen",
                "--target=aarch64-apple-darwin",
                "--release"
            ]
        );
        assert_eq!(
            command("test --no-run --target x86_64-apple-darwin")
                .unwrap()
                .label(),
            "test-no-run"
        );
    }
    #[test]
    fn replay_never_grants_arbitrary_commands_execution_or_multiple_targets() {
        for args in [
            "",
            "run",
            "test",
            "test -- --no-run",
            "rustc",
            "build --config=other",
            "build --manifest-path=unknown",
            "check --target=x86_64-pc-windows-msvc",
            "check --target=x86_64-apple-darwin --target=wasm32-unknown-unknown",
        ] {
            assert!(command(args).is_err(), "{args}");
        }
    }
}
