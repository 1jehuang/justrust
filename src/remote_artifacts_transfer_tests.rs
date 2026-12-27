//! Transfer regression tests, separate from platform/format validation fixtures.
use super::*;

const CLIENT_CHILD: &str = "JUSTRUST_TEST_ARTIFACT_CLIENT";

// Isolate the client state and transport. Never contact a real host.
fn run_artifact_client(root: &Path, test: &str, ssh: &str) {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let script = |name: &str, body: &str| {
        let file = root.join(name);
        fs::write(&file, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    };
    script("cargo", r#"echo '{"target_directory":"target"}'"#);
    script("ssh", ssh);
    fs::create_dir(root.join("remote")).unwrap();
    fs::write(
        root.join("remote/backend.json"),
        r#"{"kind":"ssh","host":"fixture.invalid"}"#,
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("remote_artifacts::transfer_tests::{test}"),
            "--nocapture",
        ])
        .current_dir(root)
        .env(CLIENT_CHILD, "1")
        .env("JUSTRUST_HOME", root)
        .env("JUSTRUST_REAL_CARGO", root.join("cargo"))
        .env("JUSTRUST_TOOLCHAIN", "system")
        .env("PATH", root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn artifact_requests_keep_the_run_mirror_across_daemons_and_retries() {
    use std::fs;

    // Simulate a second daemon connecting between the delta and full transfer.
    if std::env::var_os(CLIENT_CHILD).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        run_artifact_client(
            root,
            "artifact_requests_keep_the_run_mirror_across_daemons_and_retries",
            r#"
if [ ! -f first ]; then
    /bin/cat > first
    echo /other > remote/active-prefix
    echo '{"t":"File","name":"app","id":"a","mode":493,"size":1,"len":1,"patch":false,"base":"missing"}'
elif [ ! -f retry ]; then
    /bin/cat > retry
    echo '{"t":"End"}'
else
    /bin/cat > tests
    echo '{"t":"Hello","arch":"x86_64","dir":"/remote/target"}'
    echo '{"t":"Selected","artifacts":[]}'
    echo '{"t":"End"}'
fi"#,
        );
        let read =
            |name| serde_json::from_slice::<Request>(&fs::read(root.join(name)).unwrap()).unwrap();
        let (first, retry, tests) = (read("first"), read("retry"), read("tests"));
        let cwd = root.canonicalize().unwrap();
        assert_eq!(first.cwd, format!("/isolated{}", cwd.display()));
        assert_eq!(retry.cwd, first.cwd);
        assert_eq!(first.args[1], ARM64_FLAG);
        assert_eq!(retry.args, first.args);
        assert_eq!(build_target(&first.args), Some(crate::arm64_tools::TARGET));
        assert!(first.anchors && !retry.anchors && retry.have.is_empty());
        assert_eq!(tests.cwd, cwd.to_str().unwrap());
        assert!(!tests.args.iter().any(|arg| arg.starts_with("--target-dir")));
        assert_eq!(tests.test_run.as_deref(), Some("run-2"));
        assert!(tests.anchors && tests.stream_full_v1);
        return;
    }

    let cwd = std::env::current_dir().unwrap().display().to_string();
    fetch(
        &["build", "--release", "--target", crate::arm64_tools::TARGET].map(String::from),
        0.0,
        &format!("/isolated{cwd}"),
        BuildOutput::Arm64,
    )
    .unwrap();
    fetch_tests(
        &["test", "--target=x86_64-apple-darwin", "--no-run"].map(String::from),
        0.0,
        "run-2",
        &cwd,
    )
    .unwrap();
}

#[test]
fn managed_arm64_fetch_never_uses_a_stale_sibling() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let triple = crate::arm64_tools::TARGET;
    let args = BuildOutput::Arm64
        .worker_args(&["build", "--release", "--bin=app", "--target", triple].map(String::from));
    let profile = Path::new(triple).join("release");
    let old = cwd.join("target").join(&profile);
    let private = cwd
        .join(ARM64_FLAG.strip_prefix("--target-dir=").unwrap())
        .join(&profile);
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("app"), "stale").unwrap();
    assert!(check_arm64_output(cwd, &old, &args).is_err());
    assert!(check_arm64_output(cwd, &private, &args).is_err());
    fs::create_dir_all(private.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&old, &private).unwrap();
    assert!(check_arm64_output(cwd, &private, &args).is_err());
    fs::remove_file(&private).unwrap();
    fs::create_dir(&private).unwrap();
    assert!(check_arm64_output(cwd, &private, &args).is_err());
    fs::write(private.join("app"), "current").unwrap();
    check_arm64_output(cwd, &private, &args).unwrap();
}

#[test]
fn only_plain_single_arm64_release_uses_a_worker_directory() {
    let target = "--target=aarch64-unknown-linux-gnu";
    let args = [
        "build",
        "--locked",
        "--release",
        target,
        "-Zbuild-std=std,panic_abort",
    ];
    assert!(arm64_release(&args));
    assert!(arm64_release(&[
        "build",
        "-r",
        "--target",
        crate::arm64_tools::TARGET
    ]));
    for options in [
        vec!["test", "-r", target],
        vec!["zigbuild", "-r", target],
        vec!["build", "--locked", target],
        vec!["build", "-r", "--target=x86_64-unknown-linux-gnu"],
        vec!["build", "-r", "--target=aarch64-unknown-linux-musl"],
        vec!["build", "-r", target, target],
        vec!["build", "-r", "--", target],
        vec!["build", target, "--", "-r"],
        vec!["build", target, "-r", "--target-dir", "mine"],
        vec!["build", target, "-r", "--target-dir=mine"],
        vec!["build", target, "-r", "--build-dir=mine"],
        vec!["build", target, "-r", "--profile=test"],
        vec!["build", target, "-r", "--config", "build.target-dir='mine'"],
        vec!["build", target, "-r", "--manifest-path=other/Cargo.toml"],
        vec!["build", target, "-r", "--message-format=json"],
    ] {
        assert!(!arm64_release(&options), "{options:?}");
    }
    let local = args.map(String::from);
    assert_eq!(BuildOutput::Standard.worker_args(&local), local);
    let remote = BuildOutput::Arm64.worker_args(&local);
    assert_eq!(remote, artifact_args(BuildOutput::Arm64, &local));
    assert!(arm64_worker_args(&remote));
    assert!(!arm64_release(&remote));
    assert!(!arm64_worker_args(&local));
    assert_eq!(remote.len(), local.len() + 1);
    assert_eq!(remote[1], ARM64_FLAG);
    assert_eq!(remote[2..], local[1..]);
}

#[cfg(unix)]
#[test]
#[ignore = "measures a real executable through a local stream, run alone with --nocapture"]
fn measure_streamed_executable() {
    let executable = std::env::current_exe().unwrap();
    let mut f = Fixture::new("timed-executable", b"placeholder");
    std::fs::copy(&executable, f.remote.join("app")).unwrap();
    f.req.have.clear();
    let (socket, sink) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut input = BufReader::new(socket);
    let before = |k| crate::e2e::noted(k);
    let keys = [
        "artifacts.receive",
        "artifacts.wire_read",
        "artifacts.unpack_exposed",
        "artifacts.verify",
    ];
    let initial = keys.map(before);
    let start = Instant::now();
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| serve_dir(&f.remote, &f.req, &f.sent, sink));
        let mut measured = None;
        loop {
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            match serde_json::from_str(&line).unwrap() {
                Frame::File {
                    size,
                    len,
                    pack_us: Some(pack),
                    mode,
                    ..
                } => {
                    let output = apply_frame(
                        &f.root,
                        "received",
                        mode,
                        size,
                        None,
                        (&mut input).take(len),
                        Validation::NativeBuild,
                    )
                    .unwrap();
                    measured = Some((output, size, len, pack));
                }
                Frame::End => break,
                Frame::Hello { .. } => (),
                frame => panic!("unexpected frame: {frame:?}"),
            }
        }
        sender.join().unwrap().unwrap();
        let wall = start.elapsed().as_secs_f64();
        let (output, size, len, pack) = measured.unwrap();
        let [receive, read, unpack, verify] = std::array::from_fn(|i| before(keys[i]) - initial[i]);
        assert!((receive - read - unpack).abs() < 1e-8);
        assert!(pack > 0 && read > 0.0 && unpack > 0.0);
        assert!(identical_artifact(&output, &executable).unwrap());
        println!(
            "artifact loopback: {size} bytes, {len} on wire, {wall:.3}s wall, {:.3}s host pack, {read:.3}s stream reads, {unpack:.3}s exposed unpack, {verify:.3}s verify",
            pack as f64 / 1e6
        );
    });
}

#[test]
fn streamed_frame_stops_at_next_header_and_rejects_short_payload_before_install() {
    if !available() {
        return;
    }
    let fixture = Fixture::new("stream", b"new output");
    let encoded = Command::new("zstd")
        .args(["-q", "-c"])
        .arg(&fixture.saved)
        .output()
        .unwrap();
    assert!(encoded.status.success());
    let len = encoded.stdout.len() as u64;
    let mut wire = encoded.stdout.clone();
    wire.extend_from_slice(b"next header\n");
    let mut cursor = wire.as_slice();
    let dest = apply_frame(
        &fixture.root,
        "received",
        0o644,
        10,
        None,
        (&mut cursor).take(len),
        Validation::NativeBuild,
    )
    .unwrap();
    assert_eq!(cursor, b"next header\n");
    assert_eq!(std::fs::read(&dest).unwrap(), b"new output");
    std::fs::write(&dest, b"retain this").unwrap();
    let short = encoded.stdout.as_slice().take(len + 1);
    assert!(
        apply_frame(
            &fixture.root,
            "received",
            0o644,
            10,
            None,
            short,
            Validation::NativeBuild
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"retain this");
    assert!(!fixture.root.join(".received.jrtmp").exists());
}

#[test]
fn prediction_reconstructs_exactly_and_rejects_a_changed_base_before_install() {
    if !available() {
        return;
    }
    let mut bytes: Vec<u8> = (0..40_001usize)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 255) as u8)
        .collect();
    let fixture = Fixture::new("prediction-round-trip", &bytes);
    let old = fixture.root.join("old");
    let new = fixture.root.join("new");
    let wire = fixture.root.join("wire.zst");
    std::fs::write(&old, &bytes).unwrap();
    bytes.splice(8192..8192, [7, 9, 11]);
    bytes[30_000] ^= 0x81;
    std::fs::write(&new, &bytes).unwrap();
    prediction::compress(&old, &new, bytes.len() as u64, &wire).unwrap();
    let mut data = std::fs::read(&wire).unwrap();
    let len = data.len() as u64;
    data.extend_from_slice(b"next frame");
    let apply_prediction = |input: &mut &[u8]| {
        apply_frame(
            &fixture.root,
            "out",
            0o644,
            bytes.len() as u64,
            Some(Basis::Predicted(&old)),
            input.take(len),
            Validation::NativeBuild,
        )
    };
    let mut input = data.as_slice();
    let dst = apply_prediction(&mut input).unwrap();
    assert_eq!(input, b"next frame");
    assert_eq!(std::fs::read(&dst).unwrap(), bytes);
    std::fs::write(&old, vec![0; 40_001]).unwrap();
    std::fs::write(&dst, b"previous valid output").unwrap();
    assert!(is_delta_failure(
        &apply_prediction(&mut data.as_slice()).unwrap_err()
    ));
    assert_eq!(std::fs::read(&dst).unwrap(), b"previous valid output");
}

#[test]
fn copy_run_recipe_reconstructs_exactly_and_rejects_a_changed_base_before_install() {
    if !available() {
        return;
    }
    let mut bytes: Vec<u8> = (0..100_001u64)
        .map(|i| {
            let z = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            ((z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb) >> 56) as u8
        })
        .collect();
    let fixture = Fixture::new("recipe2-round-trip", &bytes);
    let old = fixture.root.join("old");
    let new = fixture.root.join("new");
    let wire = fixture.root.join("wire.zst");
    std::fs::write(&old, &bytes).unwrap();
    bytes.splice(40_000..40_000, [7, 9, 11]);
    bytes[90_000] ^= 0x81;
    std::fs::write(&new, &bytes).unwrap();
    prediction::compress_v2(&old, &new, bytes.len() as u64, &wire, prediction::MAX).unwrap();
    let mut data = std::fs::read(&wire).unwrap();
    // Four of thirteen blocks are unchanged at their old place: not sent.
    assert!(data.len() < 80_000, "{}", data.len());
    let len = data.len() as u64;
    data.extend_from_slice(b"next frame");
    let apply_recipe = |input: &mut &[u8]| {
        apply_frame(
            &fixture.root,
            "out",
            0o644,
            bytes.len() as u64,
            Some(Basis::PredictedV2(&old)),
            input.take(len),
            Validation::NativeBuild,
        )
    };
    let mut input = data.as_slice();
    let dst = apply_recipe(&mut input).unwrap();
    assert_eq!(input, b"next frame");
    assert_eq!(std::fs::read(&dst).unwrap(), bytes);
    // The installed file as its own basis, as in a real fetch.
    std::fs::copy(&old, &dst).unwrap();
    let dst = apply_frame(
        &fixture.root,
        "out",
        0o644,
        bytes.len() as u64,
        Some(Basis::PredictedV2(&dst)),
        data.as_slice().take(len),
        Validation::NativeBuild,
    )
    .unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), bytes);
    // A basis that is no longer what the machine encoded against: the digest
    // of the written file differs, and nothing is installed.
    let mut changed = std::fs::read(&old).unwrap();
    changed[5] ^= 1;
    std::fs::write(&old, changed).unwrap();
    std::fs::write(&dst, b"previous valid output").unwrap();
    assert!(is_delta_failure(
        &apply_recipe(&mut data.as_slice()).unwrap_err()
    ));
    assert_eq!(std::fs::read(&dst).unwrap(), b"previous valid output");
    std::fs::write(&old, b"short").unwrap();
    assert!(is_delta_failure(
        &apply_recipe(&mut data.as_slice()).unwrap_err()
    ));
    assert_eq!(std::fs::read(&dst).unwrap(), b"previous valid output");
}

/// Diagnostic: time both recipe versions on a real pair of builds.
/// `JUSTRUST_RETURN_PAIR=old:new justrust test --lib -- --ignored return_cost`
#[test]
#[ignore = "needs two builds of one large executable"]
fn return_cost_of_a_real_pair() {
    let pair = std::env::var("JUSTRUST_RETURN_PAIR")
        .unwrap_or_else(|_| "/tmp/lane-return/one.base:/tmp/lane-return/one.new".into());
    let Some((old, new)) = pair.split_once(':') else {
        return;
    };
    let (old, new) = (Path::new(old), Path::new(new));
    if !old.is_file() || !new.is_file() || !available() {
        return;
    }
    let fixture = Fixture::new("return-cost", b"x");
    let size = new.metadata().unwrap().len();
    let expected = std::fs::read(new).unwrap();
    for round in 0..3 {
        for version in [1, 2] {
            let wire = fixture.root.join(format!("wire{version}.zst"));
            let t = Instant::now();
            if version == 1 {
                prediction::compress(old, new, size, &wire).unwrap();
            } else {
                prediction::compress_v2(old, new, size, &wire, prediction::MAX).unwrap();
            }
            let encode = t.elapsed().as_secs_f64();
            let data = std::fs::read(&wire).unwrap();
            let t = Instant::now();
            let dst = apply_frame(
                &fixture.root,
                "out",
                0o755,
                size,
                Some(if version == 1 {
                    Basis::Predicted(old)
                } else {
                    Basis::PredictedV2(old)
                }),
                data.as_slice().take(data.len() as u64),
                Validation::NativeBuild,
            )
            .unwrap();
            let apply = t.elapsed().as_secs_f64();
            assert!(std::fs::read(&dst).unwrap() == expected);
            eprintln!(
                "return-cost round {round} v{version}: encode {encode:.3}s, apply {apply:.3}s, wire {} bytes",
                data.len()
            );
        }
    }
}

#[test]
fn legacy_request_and_frame_do_not_negotiate_prediction() {
    let req: Request =
        serde_json::from_str(r#"{"cwd":"/p","args":[],"start":0,"have":[],"anchors":true}"#)
            .unwrap();
    assert!(!req.prediction_v1);
    assert!(!req.stream_full_v1);
    assert!(!req.large_prediction_v2);
    assert!(req.checkout_v1.is_none());
    assert_eq!(req.v2_limit(), prediction::MAX);
    let frame: Frame = serde_json::from_str(
        r#"{"t":"File","name":"x","id":"i","mode":420,"size":1,"patch":true,"len":1}"#,
    )
    .unwrap();
    assert!(matches!(
        frame,
        Frame::File {
            prediction_v1: false,
            pack_us: None,
            ..
        }
    ));
}

#[test]
fn large_artifact_recipes_require_both_capabilities() {
    let mut req: Request =
        serde_json::from_str(r#"{"cwd":"/p","args":[],"start":0,"have":[],"prediction_v2":true}"#)
            .unwrap();
    assert_eq!(req.v2_limit(), 512 << 20);
    req.large_prediction_v2 = true;
    assert_eq!(req.v2_limit(), 1 << 30);
    req.prediction_v2 = false;
    assert_eq!(req.v2_limit(), 512 << 20);
}

#[cfg(unix)]
#[test]
fn unrelated_large_elf_uses_full_stream_even_with_a_same_path_id() -> Result<()> {
    // Inspect the header before reading the payload. Simulate a disconnect
    // there to check that the rejected dictionary is not advanced early.
    use std::os::unix::fs::FileExt;
    let mut f = Fixture::new("new-layout", b"\x7fELF");
    let size = prediction::MAX + 1;
    f.req.prediction_v1 = true;
    f.req.prediction_v2 = true;
    f.req.large_prediction_v2 = true;
    f.req.stream_full_v1 = true;
    let src = f.remote.join("app");
    let output = std::fs::File::options().write(true).open(&src)?;
    output.set_len(size)?;
    std::fs::File::options()
        .write(true)
        .open(&f.saved)?
        .set_len(size)?;
    for i in (1..64).step_by(2) {
        output.write_all_at(&[1; 4096], i * size / 64)?;
    }
    let old_id = std::fs::read(&f.id_path)?;
    let err = produce_files(
        &f.remote,
        &f.req,
        &f.sent,
        None,
        candidates(&f.remote),
        &mut |frame, data| {
            assert!(matches!(
                frame,
                Frame::File {
                    len: stream::TAG,
                    patch: false,
                    base: None,
                    checkout_v1: false,
                    ..
                }
            ));
            assert_eq!(data.metadata()?.len(), size);
            bail!("disconnect after header")
        },
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "disconnect after header");
    assert_eq!(std::fs::read(&f.id_path)?, old_id);
    assert_eq!(std::fs::read_dir(&f.sent)?.count(), 2);
    Ok(())
}

#[cfg(unix)]
#[test]
#[ignore = "uses a 256 MiB source and basis to exercise the real encoder-selection threshold"]
fn large_negotiated_prediction_reaches_verified_install() {
    const SIZE: u64 = 256 << 20;
    let mut f = Fixture::new("negotiated-large", b"before");
    f.req.prediction_v1 = true;
    let src = f.remote.join("app");
    let basis = f.root.join("basis");
    for p in [&src, &f.saved] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_len(SIZE)
            .unwrap();
    }
    std::fs::copy(&f.saved, &basis).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&src)
        .unwrap()
        .write_all(b"after!")
        .unwrap();
    let frames = f.frames();
    let (
        Frame::File {
            prediction_v1: true,
            patch: true,
            base: None,
            size,
            ..
        },
        bytes,
    ) = &frames[1]
    else {
        panic!("expected negotiated prediction (requires a host with at least 1.5 GiB available)");
    };
    let dst = apply_frame(
        &f.root,
        "installed",
        0o755,
        *size,
        Some(Basis::Predicted(&basis)),
        bytes.as_slice().take(bytes.len() as u64),
        Validation::NativeBuild,
    )
    .unwrap();
    assert!(identical_artifact(&src, &dst).unwrap());
}

#[test]
fn medium_prediction_checks_size_and_elf_magic() {
    let f = Fixture::new("medium-format", b"\x7fELF");
    for size in [16 << 20, (256 << 20) - 1] {
        assert!(prediction::medium_elf(&f.saved, size));
    }
    for size in [(16 << 20) - 1, 256 << 20] {
        assert!(!prediction::medium_elf(&f.saved, size));
    }
    for contents in [b"\x7fEL".as_slice(), b"!<ar", b"MZ\0\0"] {
        std::fs::write(&f.saved, contents).unwrap();
        assert!(!prediction::medium_elf(&f.saved, 16 << 20));
    }
}

#[test]
fn exclusive_binary_selection_is_conservative() {
    let args = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        exclusive_build_targets(&args(&["build", "--bin", "app", "--bin=tool"])),
        Some(BuildSelection::Bins(vec!["app".into(), "tool".into()]))
    );
    assert_eq!(
        exclusive_build_targets(&args(&[
            "zigbuild",
            "--bin=app",
            "--target=x86_64-pc-windows-gnu"
        ])),
        Some(BuildSelection::Bins(vec!["app.exe".into()]))
    );
    assert_eq!(
        exclusive_build_targets(&args(&["build", "--bin=app", "--", "--lib"])),
        Some(BuildSelection::Bins(vec!["app".into()]))
    );
    for selector in [
        "--lib",
        "--bins",
        "--example=demo",
        "--examples",
        "--test",
        "--tests",
        "--bench=x",
        "--benches",
        "--all-targets",
    ] {
        assert!(
            exclusive_build_targets(&args(&["build", "--bin=app", selector])).is_none(),
            "{selector}"
        );
    }
    for values in [
        vec!["build"],
        vec!["test", "--bin=app"],
        vec!["rustc", "--bin=app"],
        vec!["build", "--bin"],
        vec!["build", "--bin="],
        vec!["build", "--bin=../app"],
        vec!["build", "--bin=apps/*"],
        vec!["build", "--bin=app*"],
        vec!["build", "--bin", "--lib"],
    ] {
        assert!(
            exclusive_build_targets(&args(&values)).is_none(),
            "{values:?}"
        );
    }
}

#[test]
fn exclusive_example_selection_is_conservative() {
    let select = |args: &[&str]| {
        exclusive_build_targets(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    };
    assert_eq!(
        select(&[
            "zigbuild",
            "--example",
            "demo",
            "--example=tool",
            "--target=x86_64-pc-windows-gnu",
            "--",
            "--bin=app"
        ]),
        Some(BuildSelection::Examples(vec![
            "examples/demo.exe".into(),
            "examples/tool.exe".into()
        ]))
    );
    for args in [
        &["test", "--example=demo"][..],
        &["run", "--examples"],
        &["build", "--", "--example=demo"],
        &["build", "--example"],
        &["build", "--example="],
        &["build", "--examples=demo"],
        &["build", "--example", "--lib"],
        &["build", "--example=../demo"],
        &["build", "--example=demo/"],
        &["build", "--example=demo*"],
        &["build", "--example=demo", "--example=t?ol"],
        &["build", "--example=[ab]"],
        &["build", "--example=demo", "--examples"],
        &["build", "--example=demo", "--bin=app"],
        &["build", "--tests", "--example=demo"],
        &["build", "--examples", "--all-targets"],
        &["build", "--examples", "--target=a", "--target=b"],
    ] {
        assert!(select(args).is_none(), "{args:?}");
    }
}

#[test]
fn example_scan_preserves_unexpected_outputs_and_wasm_cdylibs() {
    let fixture = Fixture::new("example-library", b"stale app");
    std::fs::create_dir(fixture.remote.join("examples")).unwrap();
    for name in ["demo.wasm", "my_plugin.wasm", "my-plugin.wasm"] {
        std::fs::write(fixture.remote.join("examples").join(name), b"module").unwrap();
    }
    let names = |example| {
        let args = ["build", "--target", WASM, "--example", example].map(String::from);
        build_candidates(&fixture.remote, &args)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names("demo"), ["examples/demo.wasm"]);
    // A stale executable might match the name even when Cargo actually
    // built the underscore-normalized cdylib.
    assert!(names("my-plugin").contains(&"examples/my_plugin.wasm".into()));
    assert_eq!(names("unexpected").len(), 3);
}

#[test]
fn example_requests_only_stream_selected_examples_and_runtime_libraries() {
    let mut fixture = Fixture::new("example-wire", b"stale top-level app");
    fixture.req.have.clear();
    std::fs::create_dir(fixture.remote.join("examples")).unwrap();
    for name in [
        "examples/app",
        "examples/app-0123456789abcdef",
        "examples/tool",
        "examples/libplugin.so",
        "libsupport.so.1",
    ] {
        let path = fixture.remote.join(name);
        std::fs::write(&path, name).unwrap();
        crate::sys::set_mode(&path, 0o755).unwrap();
    }
    let mut run = |args: &[&str]| {
        fixture.req.args = args.iter().map(|s| s.to_string()).collect();
        let frames = fixture.frames();
        let bytes = frames.iter().map(|(_, data)| data.len()).sum::<usize>();
        let names = frames
            .into_iter()
            .filter_map(|(frame, _)| match frame {
                Frame::File { name, .. } => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>();
        (names, bytes)
    };
    let (mixed, before) = run(&["build", "--bin=app", "--example=app"]);
    let (all, all_bytes) = run(&["build", "--examples"]);
    let (named, named_bytes) = run(&["build", "-p", "pkg", "--example", "app"]);
    assert_eq!(mixed.len(), 5);
    assert_eq!(
        all,
        [
            "examples/app",
            "examples/libplugin.so",
            "examples/tool",
            "libsupport.so.1"
        ]
    );
    assert_eq!(
        named,
        ["examples/app", "examples/libplugin.so", "libsupport.so.1"]
    );
    assert!(named_bytes < all_bytes && all_bytes < before);
    eprintln!(
        "example payload: mixed={before} bytes, --examples={all_bytes} bytes, --example app={named_bytes} bytes"
    );
}

#[test]
fn explicit_binary_scan_retains_runtime_libraries_and_mixed_selectors_fall_back() {
    let fixture = Fixture::new("bins", b"selected app");
    for name in [
        "stale-tool",
        "examples/demo",
        "libsupport.so",
        "libsupport.so.1",
        "support.dll",
        "libsupport.dylib",
    ] {
        let path = fixture.remote.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"other artifact").unwrap();
        crate::sys::set_mode(&path, 0o755).unwrap();
    }
    let names = |args: &[&str]| {
        let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        build_candidates(&fixture.remote, &args)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&["build", "--bin=app"]),
        [
            "app",
            "libsupport.dylib",
            "libsupport.so",
            "libsupport.so.1",
            "support.dll"
        ]
    );
    let all = names(&["build"]);
    assert_eq!(all.len(), 7);
    assert_eq!(names(&["build", "--bin=app", "--examples"]), all);
    assert_eq!(names(&["build", "--bin=app", "--lib"]), all);
    assert_eq!(names(&["build", "--bin=app*"]), all);
}

#[test]
fn explicit_binary_filter_reduces_unrequested_payload_without_dropping_shared_libraries() {
    if !available() {
        return;
    }
    let mut fixture = Fixture::new("bin-wire", b"selected app");
    for name in ["stale-tool", "libsupport.so"] {
        let path = fixture.remote.join(name);
        std::fs::write(&path, vec![21; 1 << 20]).unwrap();
        crate::sys::set_mode(&path, 0o755).unwrap();
    }
    fixture.req.have.clear();
    let legacy = fixture.frames();
    fixture.req.args = vec!["build".into(), "--bin=app".into()];
    let filtered = fixture.frames();
    let files = |frames: &[(Frame, Vec<u8>)]| {
        frames
            .iter()
            .filter_map(|(f, _)| match f {
                Frame::File { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(files(&legacy), ["app", "libsupport.so", "stale-tool"]);
    assert_eq!(files(&filtered), ["app", "libsupport.so"]);
    let before: usize = legacy.iter().map(|(_, data)| data.len()).sum();
    let after: usize = filtered.iter().map(|(_, data)| data.len()).sum();
    assert!(before > after);
    eprintln!("exclusive --bin artifact payload: legacy={before} bytes, filtered={after} bytes");
}

#[test]
fn large_standalone_frame_round_trips_without_a_reference() {
    if !available() {
        return;
    }
    let mut fixture = Fixture::new("large-full", b"artifact bytes");
    fixture.req.have.clear();
    let src = fixture.remote.join("app");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&src)
        .unwrap()
        .set_len(32 << 20)
        .unwrap();
    let frames = fixture.frames();
    let (
        Frame::File {
            patch: false,
            base: None,
            size,
            ..
        },
        data,
    ) = &frames[1]
    else {
        panic!("expected standalone frame");
    };
    let dst = apply(
        &fixture.root,
        "out",
        0o755,
        *size,
        None,
        data,
        Validation::NativeBuild,
    )
    .unwrap();
    assert!(identical_artifact(&src, &dst).unwrap());
}

struct Fixture {
    root: PathBuf,
    remote: PathBuf,
    sent: PathBuf,
    saved: PathBuf,
    id_path: PathBuf,
    req: Request,
}

impl Fixture {
    fn new(label: &str, body: &[u8]) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "jr-transfer-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let remote = root.join("remote");
        let sent = root.join("sent");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&sent).unwrap();
        let path = remote.join("app");
        std::fs::write(&path, body).unwrap();
        crate::sys::set_mode(&path, 0o755).unwrap();
        let id = id_of(&path.metadata().unwrap());
        let key = path.display().to_string().replace('/', "%");
        let saved = sent.join(&key);
        let id_path = sent.join(format!("{key}.id"));
        std::fs::copy(&path, &saved).unwrap();
        std::fs::write(&id_path, &id).unwrap();
        // A deterministic metadata-only rebuild, without sleeping for mtime resolution.
        std::fs::File::open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_234_567_890),
            ))
            .unwrap();
        assert_ne!(id_of(&path.metadata().unwrap()), id);
        let req = Request {
            cwd: String::new(),
            args: vec![],
            start: 0.0,
            have: vec![Have {
                name: "app".into(),
                id: Some(id),
                mtime: 0.0,
            }],
            test_run: None,
            prediction_v1: false,
            prediction_v2: false,
            large_prediction_v2: false,
            checkout_v1: None,
            anchors: false,
            stream_full_v1: false,
        };
        Self {
            root,
            remote,
            sent,
            saved,
            id_path,
            req,
        }
    }

    fn frames(&self) -> Vec<(Frame, Vec<u8>)> {
        let mut wire = Vec::new();
        serve_dir(&self.remote, &self.req, &self.sent, &mut wire).unwrap();
        Self::decode(&wire)
    }

    fn large_test() -> Self {
        use object::macho::{CPU_TYPE_ARM64, MH_EXECUTE, PLATFORM_MACOS};

        // A fixed test image, independent of the test runner's architecture or size.
        let body = darwin_tests::image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_EXECUTE);
        let mut f = Self::new("selected-full", &body);
        f.req.test_run = Some("successful-run".into());
        f.req.args = ["test", "--target=aarch64-apple-darwin", "--no-run"]
            .map(String::from)
            .to_vec();
        f.req.stream_full_v1 = true;
        std::fs::OpenOptions::new()
            .write(true)
            .open(f.remote.join("app"))
            .unwrap()
            .set_len(stream::MIN_SIZE)
            .unwrap();
        f
    }

    fn selected(&self, name: &str) -> serde_json::Value {
        serde_json::json!({
            "reason": "compiler-artifact", "profile": {"test": true},
            "executable": self.remote.join(name)
        })
    }

    fn header(reader: &mut impl BufRead) -> Frame {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn decode(wire: &[u8]) -> Vec<(Frame, Vec<u8>)> {
        let mut reader = BufReader::new(wire);
        let mut frames = Vec::new();
        loop {
            let frame = Self::header(&mut reader);
            let len = match &frame {
                Frame::File { len, .. } => *len,
                _ => 0,
            };
            assert_ne!(len, stream::TAG, "expected a spooled frame");
            let mut data = vec![0; len as usize];
            reader.read_exact(&mut data).unwrap();
            let end = frame == Frame::End;
            frames.push((frame, data));
            if end {
                return frames;
            }
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn redirected_darwin_release_round_trip_from_deep_workspace() {
    use object::macho::{CPU_TYPE_ARM64, MH_EXECUTE, PLATFORM_MACOS};
    let body = darwin_tests::image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_EXECUTE);
    let mut f = Fixture::new("redirected-mac", &body);
    let target = "aarch64-apple-darwin";
    let local = f.root.join("client output");
    let mut args = vec![
        "build".to_string(),
        "--release".into(),
        format!("--target={target}"),
        "--bin=app".into(),
        format!("--target-dir={}", local.display()),
    ];
    let output = DarwinOutput::take(&mut args).unwrap();
    args.push(output.worker_flag());
    f.req.args = artifact_args(BuildOutput::Darwin(&output), &args);
    f.req.have.clear();
    assert!(!f.req.args.join(" ").contains("client output"));
    let flag = f
        .req
        .args
        .last()
        .unwrap()
        .strip_prefix("--target-dir=")
        .unwrap();
    let remote = f
        .remote
        .join("subdir/".repeat(30))
        .join(flag)
        .join(target)
        .join("release");
    std::fs::create_dir_all(&remote).unwrap();
    std::fs::copy(f.remote.join("app"), remote.join("app")).unwrap();
    f.remote = remote;
    let frames = f.frames();
    let (
        Frame::File {
            name,
            mode,
            size,
            patch: false,
            id,
            ..
        },
        data,
    ) = &frames[1]
    else {
        panic!("expected a complete release executable");
    };
    let dir = output.profile_dir().unwrap();
    DarwinOutput::check_file(&dir, name).unwrap();
    let path = apply(
        &dir,
        name,
        *mode,
        *size,
        None,
        data,
        Validation::DarwinBuild(target),
    )
    .unwrap();
    assert_eq!(
        path,
        local
            .canonicalize()
            .unwrap()
            .join(target)
            .join("release/app")
    );
    assert_eq!(std::fs::read(path).unwrap(), body);
    f.req.have.push(Have {
        name: name.clone(),
        id: Some(id.clone()),
        mtime: 0.0,
    });
    assert_eq!(
        f.frames().len(),
        2,
        "fresh artifact should need no new body"
    );
}

#[test]
fn negotiated_large_regular_file_commits_only_after_verified_trailer() {
    if !available() {
        return;
    }
    let mut fixture = Fixture::new("full-stream", b"app");
    fixture.req.have.clear();
    let src = fixture.remote.join("app");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&src)
        .unwrap()
        .set_len(stream::MIN_SIZE)
        .unwrap();
    assert!(
        fixture
            .frames()
            .iter()
            .any(|(f, _)| matches!(f,Frame::File{len,..} if *len!=stream::TAG))
    );
    fixture.req.stream_full_v1 = true;
    let mut wire = Vec::new();
    serve_dir(&fixture.remote, &fixture.req, &fixture.sent, &mut wire).unwrap();
    let mut reader = wire.as_slice();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert!(matches!(
        serde_json::from_str::<Frame>(&line).unwrap(),
        Frame::File {
            len: stream::TAG,
            base: None,
            patch: false,
            ..
        }
    ));
    let mut remaining = reader;
    let mut chunks = stream::Chunks::new(&mut remaining, stream::MIN_SIZE).unwrap();
    std::io::copy(&mut chunks, &mut std::io::sink()).unwrap();
    assert_eq!(
        serde_json::from_slice::<Frame>(remaining).unwrap(),
        Frame::End
    );
    let payload = &reader[..reader.len() - remaining.len()];
    let dest = fixture.root.join("received");
    std::fs::write(&dest, b"original").unwrap();
    let install = |bytes: &[u8], size, v| {
        apply_frame(
            &fixture.root,
            "received",
            0o644,
            size,
            None,
            stream::Chunks::new(bytes, size).unwrap().take(stream::TAG),
            v,
        )
    };
    for cut in [1, 6, payload.len() - 12, payload.len() - 1] {
        assert!(install(&payload[..cut], stream::MIN_SIZE, Validation::NativeBuild).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");
    }
    let mut corrupt = payload.to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(install(&corrupt, stream::MIN_SIZE, Validation::NativeBuild).is_err());
    assert!(install(payload, stream::MIN_SIZE + 1, Validation::NativeBuild).is_err());
    assert!(install(payload, stream::MIN_SIZE, Validation::Glibc217).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"original");
    install(payload, stream::MIN_SIZE, Validation::NativeBuild).unwrap();
    assert_eq!(dest.metadata().unwrap().len(), stream::MIN_SIZE);
    let mut prefix = [0; 3];
    std::fs::File::open(dest)
        .unwrap()
        .read_exact(&mut prefix)
        .unwrap();
    assert_eq!(&prefix, b"app");
}

#[test]
fn identical_rebuild_skips_payload_repeatedly_and_retains_client_base() {
    let body = vec![42; 131_073];
    let fixture = Fixture::new("same", &body);
    let original_id = std::fs::read(&fixture.id_path).unwrap();
    for _ in 0..3 {
        let frames = fixture.frames();
        assert_eq!(frames.len(), 2, "only Hello and End, no file payload");
        assert!(matches!(frames[0].0, Frame::Hello { .. }));
        assert_eq!(frames[1].0, Frame::End);
        assert_eq!(std::fs::read(&fixture.id_path).unwrap(), original_id);
        assert_eq!(std::fs::read(&fixture.saved).unwrap(), body);
    }
    assert_eq!(std::fs::read_dir(&fixture.sent).unwrap().count(), 2);
}

#[test]
fn metadata_only_rebuild_eliminates_legacy_delta_payload() {
    if !available() {
        return;
    }
    let body = vec![42; 1 << 20];
    let fixture = Fixture::new("wire-evidence", &body);
    let compressed = fixture.root.join("legacy.zst");
    // This is precisely the previous server's delta compression command.
    let status = Command::new("zstd")
        .args(["-q", "-f", "-3", "-T0", "--long=31"])
        .arg(format!("--patch-from={}", fixture.saved.display()))
        .arg(fixture.remote.join("app"))
        .arg("-o")
        .arg(&compressed)
        .status()
        .unwrap();
    assert!(status.success());
    let before = compressed.metadata().unwrap().len();
    assert!(before > 0);
    let after: usize = fixture.frames().iter().map(|(_, data)| data.len()).sum();
    assert_eq!(after, 0);
    eprintln!("metadata-only artifact payload: legacy={before} bytes, exact-reuse={after} bytes");
}

#[test]
fn selected_singleton_stream_preserves_identity_and_delta_bases() {
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    if !available() {
        return;
    }
    let mut f = Fixture::large_test();
    let body = fs::read(&f.saved).unwrap();
    let build_id = fs::read(&f.id_path).unwrap();
    let src = f.remote.join("app");
    let send = |req: &Request, out: &mut dyn Write, artifacts| {
        serve_selected_dir(&f.remote, req, &f.sent, out, Some(artifacts))
    };
    let manifest = vec![f.selected("app")];
    // A broken output during the stream cannot publish even a valid snapshot.
    let mut short = [0; 1024];
    assert!(send(&f.req, &mut &mut short[..], manifest.clone()).is_err());
    assert_eq!(fs::read_dir(&f.sent).unwrap().count(), 2);

    let mut wire = Vec::new();
    send(&f.req, &mut wire, manifest.clone()).unwrap();
    let mut input = wire.as_slice();
    assert!(matches!(Fixture::header(&mut input), Frame::Hello { .. }));
    assert_eq!(
        Fixture::header(&mut input),
        Frame::Selected {
            artifacts: manifest.clone()
        }
    );
    let Frame::File {
        id,
        len: stream::TAG,
        patch: false,
        base: None,
        ..
    } = Fixture::header(&mut input)
    else {
        panic!("expected a streamed singleton")
    };
    let scope = Sha256::digest(serde_json::to_vec(&(&f.req.cwd, &f.remote, "app")).unwrap());
    let mut digest = Sha256::new();
    digest.update(scope);
    digest.update(0o755u32.to_le_bytes());
    std::io::copy(&mut fs::File::open(&src).unwrap(), &mut digest).unwrap();
    assert_eq!(id, format!("t1-{:x}", digest.finalize()));
    let published = f.sent.join(format!("test-{scope:x}-{id}"));
    let inode = published.metadata().unwrap().ino();
    assert!(identical_artifact(&src, &published).unwrap());

    let spooled = |req: &Request, artifacts| {
        let mut wire = Vec::new();
        send(req, &mut wire, artifacts).unwrap();
        Fixture::decode(&wire)
    };
    f.req.stream_full_v1 = false;
    assert!(matches!(&spooled(&f.req, manifest.clone())[2].0,
        Frame::File { id: legacy, patch: false, len, .. } if *legacy == id && *len != stream::TAG));
    f.req.stream_full_v1 = true;
    fs::copy(&f.saved, f.remote.join("other")).unwrap();
    let multiple = spooled(&f.req, vec![f.selected("app"), f.selected("other")]);
    assert_eq!(multiple.len(), 5);
    assert!(matches!(multiple[2].0, Frame::File { len, .. } if len != stream::TAG));
    assert_eq!(published.metadata().unwrap().ino(), inode);
    f.req.have[0].id = Some(id);
    assert_eq!(spooled(&f.req, manifest.clone()).len(), 3, "exact reuse");
    crate::sys::set_mode(&src, 0o700).unwrap();
    assert!(matches!(spooled(&f.req, manifest)[2].0,
        Frame::File { patch: true, len, mode: 0o700, .. } if len != stream::TAG));
    assert_eq!(fs::read(&f.id_path).unwrap(), build_id);
    assert_eq!(fs::read(&f.saved).unwrap(), body);
}

#[test]
fn selected_stream_client_validation_and_encoder_fallback() {
    use std::fs;
    if std::env::var_os(CLIENT_CHILD).is_none() {
        if !available() {
            return;
        }
        let f = Fixture::large_test();
        let mut wire = Vec::new();
        serve_selected_dir(
            &f.remote,
            &f.req,
            &f.sent,
            &mut wire,
            Some(vec![f.selected("app")]),
        )
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("wire"), wire).unwrap();
        run_artifact_client(
            root,
            "selected_stream_client_validation_and_encoder_fallback",
            "/bin/cat > request\n/bin/cat response",
        );
        assert!(identical_artifact(&f.remote.join("app"), &root.join("target/app")).unwrap());
        return;
    }

    let wire = fs::read("wire").unwrap();
    let mut input = wire.as_slice();
    let hello = Fixture::header(&mut input);
    let Frame::Selected { artifacts } = Fixture::header(&mut input) else {
        panic!("missing manifest")
    };
    let mut original = input;
    let mut bad_id = Fixture::header(&mut input);
    let file = Fixture::header(&mut original);
    let fetch = |artifacts, file: &Frame, payload: &[u8], target: &str| {
        let mut response = Vec::new();
        write_frame(&mut response, &hello, &[]).unwrap();
        write_frame(&mut response, &Frame::Selected { artifacts }, &[]).unwrap();
        write_frame(&mut response, file, payload).unwrap();
        fs::write("response", response).unwrap();
        fetch_tests(
            &["test", "--target", target, "--no-run"].map(String::from),
            0.,
            "successful-run",
            "",
        )
    };
    fs::create_dir("target").unwrap();
    fs::write("target/app", b"old").unwrap();
    let arm = "aarch64-apple-darwin";
    if let Frame::File { id, .. } = &mut bad_id {
        *id = "t1-not-a-digest".into();
    }
    let mut trailer = input;
    std::io::copy(
        &mut stream::Chunks::new(&mut trailer, stream::MIN_SIZE).unwrap(),
        &mut std::io::sink(),
    )
    .unwrap();
    let short = &input[..input.len() - trailer.len() - 1];
    for result in [
        fetch(artifacts.clone(), &bad_id, input, arm),
        fetch(
            [artifacts.clone(), artifacts.clone()].concat(),
            &file,
            input,
            arm,
        ),
        fetch(artifacts.clone(), &file, short, arm),
        fetch(artifacts.clone(), &file, input, "x86_64-apple-darwin"),
    ] {
        assert!(result.unwrap_err().is::<stream::TransferFailure>());
    }
    assert_eq!(fs::read("target/app").unwrap(), b"old");
    fetch(artifacts.clone(), &file, input, arm).unwrap();

    // This child's PATH has only our SSH/Cargo scripts. BeforeHeader must
    // fall back to bundled encoding with the very same selected identity.
    let req: Request = serde_json::from_slice(&fs::read("request").unwrap()).unwrap();
    assert!(req.stream_full_v1);
    let Frame::Hello { dir, .. } = hello else {
        panic!("missing hello")
    };
    let Frame::File { id, .. } = file else {
        panic!("missing file")
    };
    let mut fallback = Vec::new();
    fs::create_dir("sent").unwrap();
    serve_selected_dir(
        Path::new(&dir),
        &req,
        Path::new("sent"),
        &mut fallback,
        Some(artifacts),
    )
    .unwrap();
    assert!(matches!(&Fixture::decode(&fallback)[2].0,
        Frame::File { id: legacy, patch: false, .. } if *legacy == id));
}

#[test]
fn selected_pipeline_preserves_order_modes_and_stops_on_broken_output() {
    if !available() {
        return;
    }
    let mut fixture = Fixture::new("selected-pipeline", &[]);
    fixture.req.anchors = true;
    fixture.req.have.clear();
    fixture.req.test_run = Some("selected-pipeline".into());
    let names = ["second", "first", "third"];
    let mut state = 123456789u32;
    let mut body: Vec<_> = (0..(1 << 18))
        .flat_map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()
        })
        .collect();
    let manifest: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let path = fixture.remote.join(name);
            body[i] ^= 1;
            std::fs::write(&path, &body).unwrap();
            crate::sys::set_mode(&path, 0o701 + i as u32).unwrap();
            serde_json::json!({"executable":path})
        })
        .collect();
    let transfer = |out: &mut dyn Write| {
        serve_selected_dir(
            &fixture.remote,
            &fixture.req,
            &fixture.sent,
            out,
            Some(manifest.clone()),
        )
    };
    // A slice writer fails during the first incompressible file, potentially
    // while the producer is waiting to hand over the next file.
    let mut short = [0u8; 8192];
    assert!(transfer(&mut &mut short[..]).is_err());
    assert!(
        !std::fs::read_dir(&fixture.sent).unwrap().any(|e| e
            .unwrap()
            .file_type()
            .unwrap()
            .is_dir())
    );

    let mut wire = Vec::new();
    transfer(&mut wire).unwrap();
    let frames = Fixture::decode(&wire);
    assert_eq!(frames.len(), 6);
    assert_eq!(
        frames[1].0,
        Frame::Selected {
            artifacts: manifest
        }
    );
    for (i, (frame, data)) in frames[2..5].iter().enumerate() {
        let Frame::File {
            name,
            mode,
            base,
            pack_us,
            ..
        } = frame
        else {
            panic!("expected file")
        };
        assert!(pack_us.is_some_and(|us| us > 0));
        assert_eq!(name.as_str(), names[i]);
        assert_eq!(*mode, 0o701 + i as u32);
        assert_eq!(base.as_deref(), (i != 0).then_some(names[0]));
        let payload = fixture.root.join("payload.zst");
        std::fs::write(&payload, data).unwrap();
        let mut decoder = Command::new("zstd");
        decoder.args(["-qdc", "--long=31"]);
        if let Some(base) = base {
            decoder.arg(format!(
                "--patch-from={}",
                fixture.root.join(base).display()
            ));
        }
        let output = decoder.arg(&payload).output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            std::fs::read(fixture.remote.join(name)).unwrap()
        );
        std::fs::write(fixture.root.join(name), output.stdout).unwrap();
    }
    assert_eq!(frames[5].0, Frame::End);
}

#[test]
fn selected_tests_reuse_exact_scoped_bases_across_slots() {
    if !available() {
        return;
    }
    let mut state = 0x1357_2468u32;
    let body: Vec<u8> = (0..262144)
        .flat_map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()
        })
        .collect();
    let mut fixture = Fixture::new("selected", &body);
    let slots = fixture.root.join("target/justrust-slots");
    std::fs::create_dir_all(&slots).unwrap();
    let first = slots.join("0");
    std::fs::rename(&fixture.remote, &first).unwrap();
    fixture.remote = first;
    fixture.req.test_run = Some("successful-run".into());
    let run = |dir: &Path, req: &Request| {
        let mut wire = Vec::new();
        let manifest = vec![
            serde_json::json!({"reason":"compiler-artifact", "profile":{"test":true}, "executable":dir.join("app")}),
        ];
        serve_selected_dir(dir, req, &fixture.sent, &mut wire, Some(manifest.clone())).unwrap();
        let frames = Fixture::decode(&wire);
        assert_eq!(
            frames[1].0,
            Frame::Selected {
                artifacts: manifest
            }
        );
        frames
            .into_iter()
            .find(|(f, _)| matches!(f, Frame::File { .. }))
    };
    // Legacy metadata ids cannot authorize a cross-slot basis.
    let (
        Frame::File {
            id, patch: false, ..
        },
        full,
    ) = run(&fixture.remote, &fixture.req).unwrap()
    else {
        panic!("expected full")
    };
    fixture.req.have[0].id = Some(id);
    let other = slots.join("1");
    std::fs::create_dir(&other).unwrap();
    let path = other.join("app");
    std::fs::copy(fixture.remote.join("app"), &path).unwrap();
    assert!(run(&other, &fixture.req).is_none());
    crate::sys::set_mode(&path, 0o700).unwrap();
    assert!(matches!(
        run(&other, &fixture.req).unwrap().0,
        Frame::File {
            mode: 0o700,
            patch: true,
            ..
        }
    ));
    crate::sys::set_mode(&path, 0o755).unwrap();
    let mut changed = std::fs::read(&path).unwrap();
    changed[123] ^= 1;
    std::fs::write(&path, &changed).unwrap();
    let original_time = fixture
        .remote
        .join("app")
        .metadata()
        .unwrap()
        .modified()
        .unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(original_time)
        .unwrap();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..3)
            .map(|_| scope.spawn(|| run(&other, &fixture.req)))
            .collect();
        for handle in handles {
            assert!(matches!(
                handle.join().unwrap().unwrap().0,
                Frame::File { patch: true, .. }
            ));
        }
    });
    let (
        Frame::File {
            patch: true,
            size,
            mode,
            ..
        },
        delta,
    ) = run(&other, &fixture.req).unwrap()
    else {
        panic!("expected cross-slot patch")
    };
    let dst = apply(
        &fixture.remote,
        "app",
        mode,
        size,
        Some(&fixture.remote.join("app")),
        &delta,
        Validation::NativeBuild,
    )
    .unwrap();
    assert_eq!(std::fs::read(dst).unwrap(), changed);
    assert!(delta.len() < full.len() / 10);
    eprintln!(
        "selected cross-slot payload: full={} unchanged=0 delta={}",
        full.len(),
        delta.len()
    );
    fixture.req.cwd = "other-tenant/workspace".into();
    assert!(matches!(
        run(&other, &fixture.req).unwrap().0,
        Frame::File { patch: false, .. }
    ));
}

#[test]
fn exact_comparison_rejects_byte_size_mode_changes_and_missing_files() {
    let body = vec![17; 131_073];
    let fixture = Fixture::new("compare", &body);
    let path = fixture.remote.join("app");
    assert!(identical_artifact(&path, &fixture.saved).unwrap());
    let mut changed = std::fs::read(&path).unwrap();
    changed[65_537] ^= 1;
    std::fs::write(&path, &changed).unwrap();
    assert!(!identical_artifact(&path, &fixture.saved).unwrap());
    std::fs::copy(&fixture.saved, &path).unwrap();
    crate::sys::set_mode(&path, 0o700).unwrap();
    assert!(!identical_artifact(&path, &fixture.saved).unwrap());
    std::fs::write(&path, b"short").unwrap();
    assert!(!identical_artifact(&path, &fixture.saved).unwrap());
    std::fs::remove_file(&path).unwrap();
    assert!(identical_artifact(&path, &fixture.saved).is_err());
}

#[test]
fn changed_outputs_and_unproven_clients_still_receive_files() {
    if !available() {
        return;
    }
    let body = vec![19; 131_073];
    for case in ["bytes", "mode", "unknown", "missing", "full"] {
        let mut fixture = Fixture::new(case, &body);
        match case {
            "bytes" => {
                let mut body = std::fs::read(&fixture.saved).unwrap();
                body[65_537] ^= 1;
                let path = fixture.remote.join("app");
                std::fs::write(&path, body).unwrap();
                // A same-size rewrite can land in the original filesystem clock
                // tick. Keep this changed-output case distinct from the saved
                // client's metadata identity without timing-dependent sleeps.
                std::fs::File::open(&path)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_234_567_891),
                    ))
                    .unwrap();
            }
            "mode" => crate::sys::set_mode(&fixture.remote.join("app"), 0o700).unwrap(),
            "unknown" => fixture.req.have[0].id = Some("another-client-base".into()),
            "missing" => std::fs::remove_file(&fixture.saved).unwrap(),
            "full" => fixture.req.have.clear(),
            _ => unreachable!(),
        }
        let frames = fixture.frames();
        let files: Vec<_> = frames
            .iter()
            .filter(|(f, _)| matches!(f, Frame::File { .. }))
            .collect();
        assert_eq!(files.len(), 1, "{case}");
        let (
            Frame::File {
                mode, size, patch, ..
            },
            data,
        ) = files[0]
        else {
            unreachable!()
        };
        assert_eq!(*patch, matches!(case, "bytes" | "mode"));
        let local = fixture.root.join("local");
        std::fs::create_dir_all(&local).unwrap();
        // The original client copy is the unchanged fixture body.
        std::fs::write(local.join("app"), vec![19; 131_073]).unwrap();
        let base = patch.then(|| local.join("app"));
        let dst = apply(
            &local,
            "app",
            *mode,
            *size,
            base.as_deref(),
            data,
            Validation::NativeBuild,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(dst).unwrap(),
            std::fs::read(fixture.remote.join("app")).unwrap()
        );
    }
}
