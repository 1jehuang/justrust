use super::*;
use serde_json::json;

fn approval() -> Approval {
    Approval {
        id: "a".repeat(32),
        target: Target::Apple,
        retries: 2,
        expires_at: now() + 1800,
        scope: "b".repeat(64),
    }
}

#[test]
fn one_poll_cannot_choose_a_command_or_expand_an_approval() -> Result<()> {
    let a = approval();
    let reply = json!({"schema":1,"id":a.id,"target":a.target,"retries":2,"enabled":true,
        "claimed":1,"requested":1,"claim":1,"expires_at":a.expires_at});
    let parse = |s: &serde_json::Value| api::Status::parse(&serde_json::to_vec(s)?);
    let valid = parse(&reply)?;
    valid.check(&a, Some(0))?;
    assert!(valid.check(&a, None).is_err()); // status is never permission
    assert!(valid.check(&a, Some(1)).is_err()); // already consumed
    for (k, v) in [
        ("schema", json!(2)),
        ("id", json!("c".repeat(32))),
        ("claim", json!(2)),
        ("target", json!(Target::Linux)),
        ("expires_at", json!(a.expires_at + 1)),
        ("enabled", json!(false)),
        ("requested", json!(3)),
        ("retries", json!(3)),
        ("command", json!("build")),
        ("args", json!([])),
        ("url", json!("other")),
        ("claim", json!(null)),
    ] {
        let mut bad = reply.clone();
        bad[k] = v;
        assert!(
            parse(&bad).and_then(|s| s.check(&a, Some(0))).is_err(),
            "{k}"
        );
    }
    let mut lost = reply;
    lost["claim"] = json!(null);
    let s = parse(&lost)?;
    assert!(s.claim.is_none());
    s.check(&a, Some(1))?;
    Ok(())
}

#[test]
fn endpoint_and_account_cannot_be_changed_by_workspace() -> Result<()> {
    let creds = |base: &str, key: &str| {
        let mut c = remote_hosted::Creds::new(base.into(), key.into())?;
        c.set_build_base(remote_hosted::DEFAULT_BUILD_BASE.into())?;
        Client::new(c)
    };
    let c = creds(remote_hosted::DEFAULT_API_BASE, "synthetic-key-one")?;
    let d = creds(remote_hosted::DEFAULT_API_BASE, "synthetic-key-two")?;
    assert_ne!(c.scope, d.scope);
    assert!(creds("https://example.invalid/v1", "synthetic").is_err());
    assert!(creds(remote_hosted::DEFAULT_API_BASE, "").is_err());
    let mut redirected =
        remote_hosted::Creds::new(remote_hosted::DEFAULT_API_BASE.into(), "synthetic".into())?;
    redirected.set_build_base("http://127.0.0.1:1/v1".into())?;
    assert!(Client::new(redirected).is_err());
    Ok(())
}

#[test]
fn directory_bound_stop_offline_and_stale_watch_cleanup() -> Result<()> {
    let home = tempfile::tempdir()?;
    let one = tempfile::tempdir()?;
    let two = tempfile::tempdir()?;
    let p = Project::at(home.path(), one.path().into())?;
    let other = Project::at(home.path(), two.path().into())?;
    let a = approval();
    p.save(&a)?;
    assert!(p.read()?.as_ref() == Some(&a));
    assert!(other.read()?.is_none());
    assert!(p.save(&a).is_err());
    assert!(p.remove(None)?.as_ref() == Some(&a));
    assert!(p.read()?.is_none());
    let mut later = a.clone();
    later.id = "c".repeat(32);
    p.save(&later)?;
    assert!(p.remove(Some(&a))?.is_none());
    assert!(p.read()?.as_ref() == Some(&later));
    p.remove(None)?;
    later.expires_at = now();
    p.save(&later)?;
    assert!(p.read()?.is_none());
    p.save(&a)?;
    Ok(())
}

fn command(cmd: &[&str], t: Target, watch: bool) -> Result<Invocation> {
    Invocation::new(cmd.iter().map(|s| s.to_string()).collect(), t, watch)
}

#[test]
fn exact_customer_target_and_test_semantics() -> Result<()> {
    for target in [Target::Apple, Target::Intel, Target::Wasm, Target::Linux] {
        assert_eq!(serde_json::to_value(target)?, target.name());
        for sub in ["build", "check", "clippy"] {
            let auto = command(&[sub, "--release", "-p", "helper"], target, false)?;
            assert_eq!(
                auto.args,
                [
                    sub,
                    &format!("--target={}", target.name()),
                    "--release",
                    "-p",
                    "helper"
                ]
            );
            let watch = command(
                &[sub, "--target", target.name(), "--features", "fast"],
                target,
                true,
            )?;
            assert_eq!(
                watch.args,
                [
                    sub,
                    "--locked",
                    "--target",
                    target.name(),
                    "--features",
                    "fast"
                ]
            );
        }
        let test = command(&["test", "--", "--no-run"], target, true);
        assert_eq!(test.is_ok(), target == Target::Linux);
        let harness = command(&["test", "--no-run", "--locked"], target, true);
        if target == Target::Wasm {
            assert!(harness.is_err());
        } else {
            let harness = harness?;
            assert_eq!(harness.label(), "test-no-run");
            assert_eq!(harness.args.iter().filter(|s| *s == "--locked").count(), 1);
        }
    }
    Ok(())
}

#[test]
fn unsupported_requests_never_turn_into_replays() {
    for cmd in [
        "run",
        "cargo test",
        "test",
        "build --target another",
        "build --target=aarch64-apple-darwin --target aarch64-apple-darwin",
        "build --target",
        "check --host-platform macos",
        "check --platform=windows",
        "build --config=things",
        "build --local",
        "test -- --no-run",
        "check --target-dir dir",
        "build --manifest-path ../other/Cargo.toml",
        "build -Cfoo",
        "build @file",
    ] {
        let parts = cmd.split_whitespace().collect::<Vec<_>>();
        assert!(command(&parts, Target::Apple, true).is_err(), "{cmd}");
    }
}

#[test]
fn apple_linker_notes_and_header_diagnostics_are_bounded() {
    let note = "error: linking with rust-lld failed\n = note: rust-lld: error: framework not found for -framework CoreFoundation";
    let cursor = std::io::Cursor::new(note);
    assert!(build::sdk_note(cursor).unwrap());
    assert_eq!(
        build::classify("'CoreFoundation/CoreFoundation.h' file not found"),
        "sdk"
    );
    assert_eq!(build::classify("error[E0425] src/my_framework.rs"), "rust");
    let mut large = note.as_bytes().to_vec();
    large.extend(vec![b' '; 256 * 1024]);
    assert!(!build::sdk_note(std::io::Cursor::new(large)).unwrap());
}

#[test]
fn report_categories_do_not_include_diagnostic_content() {
    for (text, category) in [
        ("error[E0145] in private/file", "rust"),
        ("linking with ld64.lld failed: framework not found", "sdk"),
        ("undefined symbol: private", "link"),
        (
            "failed to fetch git+https://example.invalid/private",
            "dependency",
        ),
        ("other customer message", "build"),
    ] {
        assert_eq!(build::classify(text), category);
    }
}
