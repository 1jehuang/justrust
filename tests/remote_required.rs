//! CI must never silently replace a requested hosted build with a local build.
use std::process::Command;

#[test]
fn macos_link_local_commands_stay_offline_and_prepare_requires_hosted_linux() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    // Account polling deletes an expired login. Neither offline command
    // should touch it, even if telemetry is disabled in the test environment.
    let pending = home.join("remote/hosted/pending-login.json");
    std::fs::create_dir_all(pending.parent().unwrap()).unwrap();
    std::fs::write(
        &pending,
        r#"{"base":"https://api.invalid","device_code":"expired","url":"","interval":1,"expires_at":0}"#,
    )
    .unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_justrust"));
        cmd.current_dir(dir.path())
            .arg("macos-link")
            .env("JCODE_HOME", dir.path())
            .env("JUSTRUST_HOME", &home)
            .env_remove("JCODE_API_KEY")
            .env_remove("JUSTRUST_ON_REMOTE_AGENT")
            .env("JUSTRUST_NO_TELEMETRY", "1")
            .env("JUSTRUST_NO_UPDATE", "1")
            .env("JUSTRUST_LOCAL", "off");
        cmd
    };
    for args in [
        vec!["inspect", "missing"],
        vec!["finish", "missing", "--out", "app"],
    ] {
        let out = cli().args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(pending.is_file());
        assert!(!dir.path().join("app").exists());
    }
    // Retired platform preferences cannot change the preparation worker or
    // authorize a different backend. A hosted login is still required.
    for (platform, backend, error) in [
        (
            "macos",
            r#"{"kind":"hosted"}"#,
            "not signed in for hosted builds",
        ),
        (
            "windows",
            r#"{"kind":"hosted"}"#,
            "not signed in for hosted builds",
        ),
        (
            "linux",
            r#"{"kind":"ssh","host":"not-used.invalid"}"#,
            "requires the hosted Linux backend",
        ),
    ] {
        std::fs::write(home.join("remote/backend.json"), backend).unwrap();
        let out = cli()
            .args(["prepare", "--bin", "app"])
            .env("JUSTRUST_REMOTE", "force")
            .env("JUSTRUST_HOST_PLATFORM", platform)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(error),
            "{out:?}"
        );
        assert!(!dir.path().join("target").exists());
    }
    assert!(
        !pending.exists(),
        "prepare goes through normal account startup"
    );
}

#[test]
fn strict_remote_rejects_local_and_unsupported_builds_before_cargo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for args in [
        vec!["build", "--local", "--release"],
        vec!["build", "--remote"],
        vec!["test", "--local", "--no-run"],
        vec!["test", "--remote", "--target=x86_64-pc-windows-gnu"],
        vec![
            "test",
            "--remote",
            "--target=x86_64-pc-windows-gnu",
            "--",
            "--no-run",
        ],
        vec![
            "test",
            "--remote",
            "--no-run",
            "--target=x86_64-pc-windows-msvc",
        ],
        vec![
            "test",
            "--remote",
            "--no-run",
            "--target=wasm32-unknown-unknown",
        ],
        vec![
            "test",
            "--remote",
            "--no-run",
            "--target=aarch64-unknown-linux-musl",
        ],
        vec![
            "build",
            "--remote",
            "--release",
            "--target=wasm32-unknown-unknown",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_justrust"))
            .args(&args)
            .current_dir(root)
            .env("JUSTRUST_HOME", root.join("home"))
            // A daemon can outlive a rejected command and race home cleanup.
            .env("JUSTRUST_BUILDD", "0")
            .env("JUSTRUST_NO_TELEMETRY", "1")
            .env("JUSTRUST_NO_UPDATE", "1")
            .env("JUSTRUST_REQUIRE_LOCAL_REASON", "0")
            .env("JUSTRUST_REMOTE_REQUIRED", "1")
            .env_remove("JUSTRUST_ON_REMOTE_AGENT")
            .env_remove("JUSTRUST_RUN_ID_OVERRIDE")
            .env_remove("JCODE_API_KEY")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("remote required, refusing local build"),
            "{args:?}: {output:?}"
        );
        assert!(!root.join("target").exists());
    }
    assert!(
        !root.join("home/buildd").exists(),
        "routing guard test started a background build daemon"
    );
    dir.close().unwrap();
}

#[test]
fn strict_toolchain_rejects_system_and_uninstalled_pins_before_cargo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"strict-toolchain-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
    std::fs::write(root.join("lib.rs"), "pub fn fixture() {}\n").unwrap();
    for (pin, disable) in [
        ("system", "0"),
        ("0.0.0", "0"),
        ("system", "1"),
        ("0.0.0", "1"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_justrust"))
            .args(["build", "--local", "--release"])
            .current_dir(root)
            .env("JUSTRUST_HOME", root.join("home"))
            // Exercise the toolchain guard without a detached build daemon.
            .env("JUSTRUST_BUILDD", "0")
            .env("JUSTRUST_NO_TELEMETRY", "1")
            .env("JUSTRUST_NO_UPDATE", "1")
            .env("JUSTRUST_REQUIRE_LOCAL_REASON", "0")
            .env("JUSTRUST_TOOLCHAIN", pin)
            .env("JUSTRUST_TOOLCHAIN_REQUIRED", "1")
            .env("JUSTRUST_TOOLCHAIN_AUTO_INSTALL", "0")
            .env_remove("JUSTRUST_REMOTE_REQUIRED")
            .env_remove("JUSTRUST_RUN_DIR")
            .env("JUSTRUST_DISABLE", disable)
            .env_remove("JUSTRUST_ON_REMOTE_AGENT")
            .env_remove("JUSTRUST_RUN_ID_OVERRIDE")
            .env_remove("JCODE_API_KEY")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{pin}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("toolchain required"),
            "{pin}: {output:?}"
        );
        assert!(!root.join("target").exists());
    }
    assert!(
        !root.join("home/buildd").exists(),
        "toolchain guard test started a background build daemon"
    );
    dir.close().unwrap();
}
