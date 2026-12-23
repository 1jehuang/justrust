//! Exercise public worker selection with isolated homes and no account, real
//! machine or network. Platform names must not change admission or transport.
#![cfg(unix)]
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["home", "state/remote", "state/platform"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        Self(root)
    }

    fn command(&self) -> Command {
        let root = self.0.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_justrust"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .env("JUSTRUST_HOME", root.join("state"))
            .env("JCODE_HOME", root.join("jcode"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("JUSTRUST_NO_UPDATE", "1")
            .env("JUSTRUST_NO_TELEMETRY", "1")
            .env("JUSTRUST_BUILDD", "0")
            // This is a source-only fixture. An installed /usr/bin/cargo would
            // otherwise reject the missing manifest before Windows admission.
            .env("JUSTRUST_REAL_CARGO", root.join("absent-cargo"))
            .env("JUSTRUST_REQUIRE_LOCAL_REASON", "0")
            .current_dir(root);
        command
    }

    fn hosted() -> Self {
        let f = Self::new();
        fs::write(
            f.0.path().join("state/remote/backend.json"),
            r#"{"kind":"hosted"}"#,
        )
        .unwrap();
        f
    }

    fn rejected(&self, args: &[&str], hint: &str) {
        let out = self.command().args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(stderr(&out).contains(hint), "{args:?}: {}", stderr(&out));
        assert!(!self.0.path().join("target").exists());
        assert!(!self.0.path().join("state/remote/daemon.sock").exists());
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn removed_flags_fail_before_backend_changes_or_a_build() {
    let f = Fixture::new();
    let remote = f.0.path().join("state/remote");
    let backend = r#"{"kind":"ssh","host":"unused.invalid","opts":[]}"#;
    fs::write(remote.join("backend.json"), backend).unwrap();
    for sub in ["check", "test", "clippy", "build"] {
        f.rejected(
            &[sub, "--remote", "--host-platform", "macos"],
            "--target aarch64-apple-darwin",
        );
        f.rejected(
            &[
                "remote",
                sub,
                "--host-platform=macos",
                "--",
                "--host-platform=windows",
            ],
            "--target aarch64-apple-darwin",
        );
        f.rejected(
            &[sub, "--host-platform=windows", "--auto"],
            "--target x86_64-pc-windows-msvc",
        );
    }
    for args in [
        vec![
            "build",
            "--host-platform",
            "linux",
            "--target=aarch64-apple-darwin",
        ],
        vec!["run", "--host-platform=macos"],
        vec!["zigbuild", "--host-platform=windows"],
        vec![
            "remote",
            "test",
            "--host-platform=windows",
            "--host-platform=macos",
        ],
        vec!["remote", "check", "--platform=linux"],
        vec!["remote", "up", "--platform", "macos"],
        vec!["remote", "up", "--host-platform=windows"],
        vec!["daemon", "prebuild", "--", "check", "--host-platform=macos"],
        vec!["remote", "use", "hosted", "--platform=macos"],
        vec!["remote", "use", "hosted", "--host-platform", "linux"],
        vec!["remote", "use", "hosted", "--target=x86_64-pc-windows-msvc"],
        vec!["setup", "set", "host-platform", "macos"],
        vec!["setup", "set", "host-platform", "linux"],
    ] {
        f.rejected(&args, "chooses the hosted worker automatically");
    }
    assert_eq!(
        fs::read_to_string(remote.join("backend.json")).unwrap(),
        backend
    );
    assert!(!remote.join("hosted-platform.json").exists());
    assert!(!f.0.path().join("state/platform/config.json").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn mac_prebuild_checks_worker_options_but_not_test_arguments() {
    let f = Fixture::hosted();
    f.rejected(
        &["daemon", "prebuild", "--", "test", "--platform", "windows"],
        "--target x86_64-pc-windows-msvc",
    );
    f.rejected(
        &[
            "daemon",
            "prebuild",
            "--",
            "test",
            "--",
            "--host-platform=macos",
        ],
        "Linux-only",
    );
    f.rejected(&["daemon", "start"], "Linux-only");
    assert!(!f.0.path().join("state/buildd").exists());
    assert!(!f.0.path().join("state/mac-warm/permit").exists());
}

#[test]
fn old_preferences_cannot_override_the_target_or_block_setup() {
    let f = Fixture::new();
    let state = f.0.path().join("state");
    let file = state.join("platform/config.json");
    let saved = state.join("remote/hosted-platform.json");
    let config = r#"{"values":{"host-platform":"macos","install-llvm-tools":"0"}}"#;
    fs::write(&file, config).unwrap();
    fs::write(state.join("remote/backend.json"), r#"{"kind":"hosted"}"#).unwrap();
    for (platform, value) in [
        ("windows", "\"macos\""),
        ("macos", "\"windows\""),
        ("invalid", "null"),
    ] {
        fs::write(&saved, value).unwrap();
        let out = f
            .command()
            .env("JUSTRUST_HOST_PLATFORM", platform)
            .args([
                "build",
                "--remote",
                "--target=aarch64-apple-darwin",
                "--target-dir=out",
            ])
            .output()
            .unwrap();
        // This local validation happens only on the Linux cross-build route.
        assert!(!out.status.success());
        assert!(
            stderr(&out).contains("--target-dir requires build --release"),
            "{out:?}"
        );
        assert_eq!(fs::read_to_string(&saved).unwrap(), value);
    }
    let show = f.command().args(["setup", "show"]).output().unwrap();
    assert!(show.status.success(), "{show:?}");
    let expected = serde_json::json!({"values": {"install-llvm-tools":"0"}});
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&show.stdout).unwrap(),
        expected
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), config);
    let unset = f
        .command()
        .args(["setup", "unset", "host-platform"])
        .output()
        .unwrap();
    assert!(unset.status.success(), "{unset:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(file).unwrap()).unwrap(),
        expected
    );
}

#[test]
fn native_operations_validate_before_admission_and_keep_application_arguments() {
    let f = Fixture::hosted();
    for prefix in [["test", "--remote"], ["remote", "test"]] {
        let [first, second] = prefix;
        f.rejected(
            &[
                first,
                second,
                "--target=aarch64-apple-darwin",
                "--config=x",
                "--",
                "--no-run",
                "--help",
                "--platform=linux",
            ],
            "native macOS builds cannot",
        );
        f.rejected(
            &[
                first,
                second,
                "--target",
                "x86_64-pc-windows-msvc",
                "--config=x",
                "--",
                "--host-platform=linux",
            ],
            "native Windows hosted does not accept",
        );
    }
}

#[test]
fn hosted_commands_refuse_ambiguous_or_implicit_targets() {
    let f = Fixture::hosted();
    for [a, b] in [["test", "--remote"], ["remote", "test"]] {
        let native = "--target=x86_64-unknown-linux-gnu";
        for args in [
            vec![a, b, native, native],
            vec![a, b, "--target"],
            vec![a, b, "--target="],
            vec![a, b, "--target=aarch64-apple-darwin", native],
        ] {
            f.rejected(&args, "one explicit --target");
        }
        f.rejected(
            &[a, b, "--target=x86_64-apple-darwin", "--", "--no-run"],
            "test --no-run",
        );
        f.rejected(
            &[a, b, "--target=aarch64-pc-windows-msvc"],
            "unsupported hosted target",
        );
    }
    for [a, b] in [["build", "--remote"], ["remote", "build"]] {
        f.rejected(
            &[a, b, "--target=x86_64-pc-windows-msvc"],
            "require --release",
        );
    }
    for args in [
        vec!["build", "--remote", "--release"],
        vec!["remote", "build", "--release"],
        vec!["test", "--remote"],
        vec!["remote", "test"],
    ] {
        let out = f
            .command()
            .env("CARGO_BUILD_TARGET", "x86_64-pc-windows-msvc")
            .args(args)
            .output()
            .unwrap();
        assert!(
            !out.status.success() && stderr(&out).contains("CARGO_BUILD_TARGET"),
            "{out:?}"
        );
    }
    assert!(!f.0.path().join("target").exists());
}

#[test]
fn cargo_help_never_submits_or_provisions_a_build() {
    let f = Fixture::hosted();
    for (args, expected) in [
        (
            vec![
                "test",
                "--remote",
                "--target=aarch64-apple-darwin",
                "--help",
            ],
            "test --help",
        ),
        (
            vec!["remote", "test", "-h", "--target=aarch64-apple-darwin"],
            "test -h",
        ),
        (
            vec!["check", "--target=x86_64-pc-windows-msvc", "--help"],
            "check --help",
        ),
        (
            vec!["remote", "build", "--target=aarch64-apple-darwin", "-h"],
            "build -h",
        ),
    ] {
        let out = f
            .command()
            .env("JUSTRUST_REAL_CARGO", "/bin/echo")
            .env("CARGO_BUILD_TARGET", "x86_64-pc-windows-msvc")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
    assert!(!f.0.path().join("state/remote/hosted").exists());
}

#[test]
fn native_guesses_are_dropped_and_signed_out_requests_never_fall_back() {
    let f = Fixture::hosted();
    for [sub, target] in [
        ["test", "--target=aarch64-apple-darwin"],
        ["check", "--target=x86_64-pc-windows-msvc"],
        ["clippy", "--target=x86_64-pc-windows-msvc"],
    ] {
        let out = f
            .command()
            .env("JUSTRUST_BUILDD_GUESS", "1")
            .env("JUSTRUST_REMOTE", "force")
            .args([sub, target])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(75), "{out:?}");
        let out = f
            .command()
            .args([sub, "--remote", target])
            .output()
            .unwrap();
        assert!(
            !out.status.success() && stderr(&out).contains("not signed in"),
            "{out:?}"
        );
        assert!(!stderr(&out).contains("stay local"));
    }
    for (name, value) in [
        ("JUSTRUST_HOSTED_NATIVE", "require"),
        ("JUSTRUST_HOSTED_NATIVE_ONLY", "1"),
    ] {
        let out = f
            .command()
            .env(name, value)
            .env("JCODE_API_KEY", "offline-fixture")
            .env("JCODE_API_BASE", "http://127.0.0.1:1/v1")
            .env("JUSTRUST_BUILD_BASE", "http://127.0.0.1:1/v1")
            .args(["check", "--remote", "--target=x86_64-pc-windows-msvc"])
            .output()
            .unwrap();
        assert!(
            !out.status.success()
                && stderr(&out).contains("Windows workers require certificate SSH"),
            "{out:?}"
        );
    }
    assert!(!f.0.path().join("target").exists());
}

#[test]
fn legacy_native_preference_warns_only_without_a_target() {
    let f = Fixture::hosted();
    let saved = f.0.path().join("state/remote/hosted-platform.json");
    fs::write(&saved, r#""macos""#).unwrap();
    // Untargeted test execution still uses Linux, including on a Mac.
    let out = f.command().args(["remote", "test"]).output().unwrap();
    assert!(
        stderr(&out).contains("Without --target, hosted builds default to Linux"),
        "{out:?}"
    );
    let with_target = f
        .command()
        .args(["remote", "check", "--target=aarch64-apple-darwin"])
        .output()
        .unwrap();
    assert!(!stderr(&with_target).contains("legacy hosted worker"));
    assert_eq!(fs::read_to_string(saved).unwrap(), r#""macos""#);
}

#[test]
fn only_macos_clients_default_hosted_compile_commands_to_darwin() {
    let f = Fixture::hosted();
    let run = |args: &[&str]| {
        // No Cargo project or real account: stop after routing, before sync.
        let out = f
            .command()
            .env("JUSTRUST_REAL_CARGO", "/usr/bin/false")
            .env("JCODE_API_KEY", "offline-fixture")
            .env("JCODE_API_BASE", "http://127.0.0.1:1/v1")
            .env("JUSTRUST_BUILD_BASE", "http://127.0.0.1:1/v1")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        stderr(&out)
    };
    let target = format!("inferred --target {}-apple-darwin", std::env::consts::ARCH);
    for args in [
        vec!["build", "--locked", "--bin", "jcode"],
        vec!["build", "--remote", "--locked", "--bin", "jcode"],
        vec!["remote", "build", "--locked", "--bin", "jcode"],
        vec!["remote", "check"],
        vec!["clippy", "--remote", "--", "-Dwarnings"],
        vec!["test", "--remote", "--no-run"],
        vec!["remote", "test", "--no-run", "--", "--target=ignored"],
    ] {
        let text = run(&args);
        if cfg!(target_os = "macos") {
            assert!(text.contains(&target), "{args:?}: {text}");
        } else {
            assert!(!text.contains("inferred --target"), "{args:?}: {text}");
        }
    }
    for args in [
        vec!["remote", "build", "--target", "x86_64-unknown-linux-gnu"],
        vec!["build", "--remote", "--target=x86_64-unknown-linux-gnu"],
        vec!["remote", "build", "--target=aarch64-apple-darwin"],
        vec!["check", "--remote", "--target", "x86_64-apple-darwin"],
        vec!["remote", "test", "--", "--no-run"],
        vec!["build", "--local=isolated fixture"],
    ] {
        let text = run(&args);
        assert!(!text.contains("inferred --target"), "{args:?}: {text}");
    }
    assert!(!f.0.path().join("target").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_defaults_keep_output_and_cargo_config_safeguards() {
    let f = Fixture::hosted();
    f.rejected(
        &["build", "--remote", "--target-dir=out"],
        "--target-dir requires build --release",
    );
    let config = f.0.path().join(".cargo");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "build.target = 'custom'").unwrap();
    for args in [["build", "--remote"], ["remote", "check"]] {
        f.rejected(&args, "pass an explicit --target");
    }
    f.rejected(
        &[
            "build",
            "--remote",
            "--target=x86_64-apple-darwin",
            "--target-dir=out",
        ],
        "--target-dir requires build --release",
    );
}

#[test]
fn remote_help_offers_target_not_host_selection() {
    let f = Fixture::new();
    for args in [
        vec!["--help"],
        vec!["remote", "up", "--help"],
        vec!["remote", "use", "--help"],
    ] {
        let out = f.command().args(&args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            !text.contains("--platform") && !text.contains("--host-platform"),
            "{text}"
        );
        if args == ["--help"] {
            assert!(
                text.contains("justrust build --remote --target aarch64-apple-darwin --release")
            );
        }
    }
}

#[test]
fn hosted_status_ignores_native_preferences_and_separate_native_cache() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::time::{SystemTime, UNIX_EPOCH};

    let f = Fixture::new();
    let remote = f.0.path().join("state/remote");
    let windows = remote.join("hosted/windows/x86_64-pc-windows-msvc");
    fs::create_dir_all(&windows).unwrap();
    fs::write(remote.join("backend.json"), r#"{"kind":"hosted"}"#).unwrap();
    fs::write(remote.join("hosted-platform.json"), "\"macos\"").unwrap();
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let probe = serde_json::json!({
        "at": at, "ok": true, "ready": true, "spot": false,
        "dest": "ubuntu@linux.example", "platform": "Linux x86_64"
    });
    fs::write(remote.join("probe-hosted-v3.json"), probe.to_string()).unwrap();
    let listener = UnixListener::bind(remote.join("daemon.sock")).unwrap();
    let daemon = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut len = [0; 4];
        stream.read_exact(&mut len).unwrap();
        let mut header = vec![0; u32::from_be_bytes(len) as usize];
        stream.read_exact(&mut header).unwrap();
        stream.read_exact(&mut len).unwrap();
        let reply = serde_json::json!({"t":"Pong", "roots":["/linux/root"],
            "machine":"hosted", "pushed":7, "connected":true, "build":"fixture"});
        let header = serde_json::to_vec(&reply).unwrap();
        stream
            .write_all(&(header.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(&header).unwrap();
        stream.write_all(&0u32.to_be_bytes()).unwrap();
    });
    let mut cached =
        serde_json::json!({"at": at, "host_state":"absent", "credits":{}, "connected":false});
    fs::write(remote.join("hosted/status.json"), cached.to_string()).unwrap();
    cached["error"] = "unrelated native Windows worker".into();
    fs::write(windows.join("status.json"), cached.to_string()).unwrap();
    let output = f
        .command()
        .env("JUSTRUST_HOST_PLATFORM", "windows")
        .args(["remote", "status", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(status["error"].is_null(), "{status}");
    assert_eq!(status["probe"]["platform"], "Linux x86_64");
    assert_eq!(status["probe"]["dest"], "ubuntu@linux.example");
    assert_eq!(status["daemon"]["connected"], true);
    assert_eq!(status["daemon"]["roots"][0], "/linux/root");
    daemon.join().unwrap();
}
