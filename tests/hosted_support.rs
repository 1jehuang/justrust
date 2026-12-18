//! Exercise the foreground support CLI without a login, Cargo or a remote service.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::fs;
use std::process::Command;
use tempfile::TempDir;

const TARGET: &str = "--target=aarch64-apple-darwin";

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(project.join("Cargo.lock"), "").unwrap();
    dir
}

fn isolated(dir: &TempDir, program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir.path().join("project")).env_clear();
    // Keep Git discoverable, but never inherit hosted credentials or agent flags.
    for name in ["PATH", "SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.env("HOME", dir.path())
        .env("JCODE_HOME", dir.path().join("jcode"))
        .env("JUSTRUST_HOME", dir.path().join("state"))
        .env("JUSTRUST_LOCAL", "off")
        .env("JUSTRUST_NO_UPDATE", "1")
        .env("JUSTRUST_NO_TELEMETRY", "1");
    cmd
}

fn support(dir: &TempDir, args: &[&str], code: i32) -> (String, String) {
    let out = isolated(dir, env!("CARGO_BIN_EXE_justrust"))
        .arg("support")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
    assert!(!dir.path().join("project/target").exists());
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn offline_preview_lists_only_included_tracked_files() {
    let dir = fixture();
    let project = dir.path().join("project");
    fs::write(project.join("local-only.txt"), "excluded").unwrap();
    for args in [["init", "-q", "--template="], ["add", "-f", "."]] {
        let git = isolated(&dir, "git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args(args)
            .output()
            .unwrap();
        assert!(git.status.success(), "{args:?}: {git:?}");
    }
    fs::write(project.join(".justrustignore"), "local-only.txt\n").unwrap();
    fs::write(project.join("untracked.txt"), "untracked").unwrap();
    let (preview, _) = support(&dir, &["preview"], 0);
    for path in ["Cargo.toml", "Cargo.lock"] {
        assert!(preview.lines().any(|line| line == path), "{preview}");
    }
    assert!(!preview.contains("local-only.txt") && !preview.contains("untracked.txt"));
    assert!(preview.contains("2 tracked files") && preview.contains("SHA-256"));
    assert!(preview.contains("No upload"));
}

#[test]
fn watch_help_and_retry_limits_work_before_login() {
    let dir = fixture();
    let (help, _) = support(&dir, &["watch", "--help"], 0);
    for option in ["--target", "--retries", "support stop"] {
        assert!(help.contains(option), "{help}");
    }
    for retries in ["0", "6"] {
        let args = ["watch", TARGET, "--retries", retries, "--", "check"];
        let (_, error) = support(&dir, &args, 2);
        assert!(
            error.contains("invalid value") && error.contains("--retries"),
            "{error}"
        );
    }
}

#[test]
fn signed_out_start_and_watch_cannot_enroll_the_project() {
    let dir = fixture();
    let remote = dir.path().join("state/remote");
    fs::create_dir_all(&remote).unwrap();
    fs::write(remote.join("backend.json"), r#"{"kind":"hosted"}"#).unwrap();
    for args in [
        &["start", TARGET][..],
        &["watch", TARGET, "--retries=1", "--", "check"],
        &["watch", TARGET, "--retries=5", "--", "check"],
    ] {
        let (_, error) = support(&dir, args, 1);
        assert!(error.contains("signed-in hosted account"), "{error}");
    }
    let (_, status) = support(&dir, &["status"], 0);
    assert!(status.contains("no active approval"), "{status}");
}

#[test]
fn unenrolled_status_and_stop_are_offline_and_idempotent() {
    let dir = fixture();
    // Exercise local removal rather than the shortcut for a missing support home.
    fs::create_dir_all(dir.path().join("state/support")).unwrap();
    for cmd in ["status", "stop", "stop", "status"] {
        let (_, message) = support(&dir, &[cmd], 0);
        assert!(message.contains("no active approval"), "{message}");
    }
}
