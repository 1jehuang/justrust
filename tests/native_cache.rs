//! Exercise native and explicit-target cache behavior through the real shims.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn command(program: impl AsRef<std::ffi::OsStr>, cwd: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("JUSTRUST_") || name.starts_with("CARGO_") || name.starts_with("RUSTC")
        {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn success(cmd: &mut Command) -> Output {
    let output = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn explicit_target_script_relocates_host_loader_path_and_generated_files() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cargo = root.join("cargo-home");
    let src = cargo.join("registry/src/fixture/example-1.0.0");
    std::fs::create_dir_all(&src).unwrap();
    let triple = "aarch64-unknown-linux-gnu";
    for (dir, external, hit) in [
        ("first", "v1", false),
        ("second", "v1", true),
        ("third", "v2", false),
    ] {
        let build = root.join(dir);
        let host = build.join("release");
        let real = host.join("build/example/0123456789abcdef/out/.jr-real-build_script_build");
        let out = build
            .join(triple)
            .join("release/build/example/abcdef0123456789/out");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(
            &real,
            r#"#!/bin/sh
set -eu
echo cargo:rerun-if-env-changed=LD_LIBRARY_PATH
echo "cargo:rustc-link-search=native=$OUT_DIR"
printf '%s' "$LD_LIBRARY_PATH" > "$OUT_DIR/paths.txt"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let loader = format!("{}:/opt/{external}", host.display());
        let output = success(
            command(env!("CARGO_BIN_EXE_justrust"), &src)
                .arg("__build-script")
                .arg(&real)
                .env("CARGO_HOME", &cargo)
                .env("CARGO_MANIFEST_DIR", &src)
                .env("CARGO_PKG_NAME", "example")
                .env("TARGET", triple)
                .env("OUT_DIR", &out)
                .env("LD_LIBRARY_PATH", &loader)
                .env("JUSTRUST_HOME", root.join("home"))
                .env("JUSTRUST_RUN_DIR", root)
                .env("JUSTRUST_PREBUILT", "0"),
        );
        let log = std::fs::read_to_string(root.join("scripts.jsonl")).unwrap();
        let row: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(row["hit"], hit, "{dir}: {log}");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains(&format!("native={}", out.display()))
        );
        assert_eq!(
            std::fs::read_to_string(out.join("paths.txt")).unwrap(),
            loader
        );
    }
}

#[test]
fn bundled_native_rlib_change_invalidates_shim_depcache() {
    let base = std::env::var_os("JCODE_SCRATCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let fixture = Fixture(base.join(format!(
            "jr-native-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    let root = &fixture.0;
    let cargo_home = root.join("cargo-home");
    let source = cargo_home.join("registry/src/fixture/consumer-0.0.0");
    let deps = root.join("target/debug/deps");
    let native = root.join("native");
    let run = root.join("recorded");
    for dir in [&source, &deps, &native, &run] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(
        source.join("consumer.rs"),
        "fn main() { println!(\"{}\", wrapper::value()); }\n",
    )
    .unwrap();
    std::fs::write(root.join("wrapper.rs"), "#[link(name = \"helper\", kind = \"static\", modifiers = \"+bundle\")]\nunsafe extern \"C\" { fn helper() -> u32; }\npub fn value() -> u32 { unsafe { helper() } }\n").unwrap();
    let rustc = std::env::var_os("JUSTRUST_REAL_RUSTC")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("rustc"))
                .find(|path| path.is_file())
                .expect("rustc must be on PATH")
        });
    let shim = root.join("rustc");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_justrust"), &shim).unwrap();
    let rlib = deps.join("libwrapper.rlib");
    let binary = deps.join("consumer-native");
    let mut metadata = None;
    for (version, expected_cache) in [(1, "miss"), (2, "miss"), (2, "hit")] {
        if expected_cache == "miss" {
            std::fs::write(
                native.join("helper.c"),
                format!("unsigned helper(void) {{ return {version}; }}\n"),
            )
            .unwrap();
            success(command("cc", root).args(["-c", "native/helper.c", "-o", "native/helper.o"]));
            success(command("ar", root).args(["crs", "native/libhelper.a", "native/helper.o"]));
            success(
                command(&rustc, root)
                    .args([
                        "--crate-name",
                        "wrapper",
                        "--crate-type",
                        "rlib",
                        "--edition=2021",
                        "-C",
                        "metadata=native-cache-fixed",
                        "wrapper.rs",
                        "-L",
                        "native=native",
                        "-o",
                    ])
                    .arg(&rlib),
            );
            // Verify that only the native payload changed, not Rust metadata.
            let bytes = success(command("ar", root).arg("p").arg(&rlib).arg("lib.rmeta")).stdout;
            assert!(!bytes.is_empty(), "rlib has no metadata");
            if let Some(previous) = &metadata {
                assert_eq!(previous, &bytes, "Rust metadata changed");
            } else {
                metadata = Some(bytes);
            }
        }
        // Remove outputs so the third compile must restore them, not reuse them.
        if binary.exists() {
            std::fs::remove_file(&binary).unwrap();
        }
        let mut cmd = command(&shim, &source);
        cmd.args([
            "--crate-name",
            "consumer",
            "--crate-type",
            "bin",
            "--edition=2021",
            "--emit=dep-info,link",
            "-C",
            "extra-filename=-native",
            "consumer.rs",
            "--extern",
        ])
        .arg(format!("wrapper={}", rlib.display()))
        .arg("--out-dir")
        .arg(&deps)
        .env("CARGO_HOME", &cargo_home)
        .env("CARGO_MANIFEST_DIR", &source)
        .env("CARGO_CRATE_NAME", "consumer")
        .env("CARGO_PKG_NAME", "consumer")
        .env("CARGO_PKG_VERSION", "0.0.0")
        .env("JUSTRUST_REAL_RUSTC", &rustc)
        .env("JUSTRUST_RUN_DIR", &run)
        .env("JUSTRUST_HOME", root.join("home"))
        .env("JUSTRUST_DEPCACHE_DIR", root.join("cache"))
        .env("JUSTRUST_DEPCACHE", "1")
        .env("JUSTRUST_PREBUILT", "0")
        .env("JUSTRUST_REMOTE_CACHE", "0")
        .env("JUSTRUST_PEER_CACHE", "0")
        .env("JUSTRUST_PASSES", "0")
        .env("JUSTRUST_NO_UPDATE", "1")
        .env("JUSTRUST_NO_TELEMETRY", "1");
        success(&mut cmd);
        let actual = success(&mut command(&binary, &source));
        let log = std::fs::read_to_string(run.join("units.jsonl")).unwrap();
        let unit = log.lines().last().unwrap();
        let stdout = String::from_utf8_lossy(&actual.stdout);
        eprintln!(
            "native version {version}: output {}, unit {unit}",
            stdout.trim()
        );
        if stdout.trim() != version.to_string() {
            // On regression, prove that an uncached identical invocation sees
            // the new native payload rather than blaming the fixture/linker.
            success(cmd.env("JUSTRUST_DEPCACHE", "0"));
            let uncached = success(&mut command(&binary, &source));
            eprintln!(
                "uncached version {version}: output {}",
                String::from_utf8_lossy(&uncached.stdout).trim()
            );
        }
        assert_eq!(
            stdout.trim(),
            version.to_string(),
            "stale bundled native archive after version {version}"
        );
        assert!(unit.contains("\"local\":false"), "{unit}");
        assert!(
            unit.contains(&format!("\"depcache\":\"{expected_cache}\"")),
            "{unit}"
        );
        if expected_cache == "hit" {
            let timing: serde_json::Value = serde_json::from_str(unit).unwrap();
            let overhead = timing["cache_hit_overhead_secs"].as_f64().unwrap();
            assert!(overhead.is_finite() && overhead >= timing["wall"].as_f64().unwrap());
        }
        eprintln!("native version {version}: output {version}, depcache {expected_cache}");
    }
}

#[test]
fn host_native_and_response_file_flags_compile_without_cache_reuse() {
    let base = std::env::var_os("JCODE_SCRATCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let fixture = Fixture(base.join(format!(
        "jr-native-flags-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    let root = &fixture.0;
    let cargo_home = root.join("cargo-home");
    let rustc = std::env::var_os("JUSTRUST_REAL_RUSTC")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("rustc"))
                .find(|path| path.is_file())
                .expect("rustc must be on PATH")
        });
    std::fs::create_dir_all(root).unwrap();
    let shim = root.join("rustc");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_justrust"), &shim).unwrap();
    for local in [false, true] {
        let source = if local {
            root.join("workspace")
        } else {
            cargo_home.join("registry/src/fixture/consumer-0.0.0")
        };
        let deps = source.join("target/debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(
            source.join("consumer.rs"),
            "fn main() { println!(\"42\"); }\n",
        )
        .unwrap();
        std::fs::write(source.join("native.args"), "-C\ntarget-cpu=native\n").unwrap();
        let cases: &[&[&str]] = &[
            &["-C", "target-cpu=x86-64"],
            &["-C", "target-cpu=native"],
            &["-Ctarget-cpu=native"],
            &["--codegen", "target-cpu=native"],
            &["--codegen=target-cpu=native"],
            &["-C", "target_cpu=native"],
            &["-Ctarget_cpu=native"],
            &["--codegen", "target_cpu=native"],
            &["--codegen=target_cpu=native"],
            &["@native.args"],
        ];
        for (case, flags) in cases.iter().enumerate() {
            let run = source.join(format!("recorded-{case}"));
            std::fs::create_dir_all(&run).unwrap();
            let binary = deps.join("consumer-flags");
            for repeat in 0..2 {
                if binary.exists() {
                    std::fs::remove_file(&binary).unwrap();
                }
                let mut cmd = command(&shim, &source);
                cmd.args([
                    "--crate-name",
                    "consumer",
                    "--crate-type",
                    "bin",
                    "--edition=2021",
                    "--emit=dep-info,link",
                    "-Cextra-filename=-flags",
                    "consumer.rs",
                    "--out-dir",
                ])
                .arg(&deps)
                .args(*flags)
                .env("CARGO_HOME", &cargo_home)
                .env("CARGO_MANIFEST_DIR", &source)
                .env("CARGO_CRATE_NAME", "consumer")
                .env("CARGO_PKG_NAME", "consumer")
                .env("CARGO_PKG_VERSION", "0.0.0")
                .env("JUSTRUST_REAL_RUSTC", &rustc)
                .env("JUSTRUST_RUN_DIR", &run)
                .env("JUSTRUST_HOME", root.join("home"))
                .env("JUSTRUST_DEPCACHE_DIR", source.join("depcache"))
                .env("JUSTRUST_LOCALCACHE_DIR", source.join("localcache"))
                .env("JUSTRUST_DEPCACHE", "1")
                .env("JUSTRUST_LOCALCACHE", "1")
                .env("JUSTRUST_PREBUILT", "0")
                .env("JUSTRUST_REMOTE_CACHE", "0")
                .env("JUSTRUST_PEER_CACHE", "0")
                .env("JUSTRUST_HOTPATCH", "0")
                .env("JUSTRUST_PASSES", "0")
                .env("JUSTRUST_NO_UPDATE", "1")
                .env("JUSTRUST_NO_TELEMETRY", "1");
                success(&mut cmd);
                let output = success(&mut command(&binary, &source));
                assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
                let log = std::fs::read_to_string(run.join("units.jsonl")).unwrap();
                let unit: serde_json::Value =
                    serde_json::from_str(log.lines().last().unwrap()).unwrap();
                assert_eq!(unit["local"], local);
                let expected = if case != 0 {
                    ""
                } else if local {
                    if repeat == 0 { "local-miss" } else { "local" }
                } else if repeat == 0 {
                    "miss"
                } else {
                    "hit"
                };
                assert_eq!(
                    unit["depcache"].as_str().unwrap_or(""),
                    expected,
                    "local={local} flags={flags:?} repeat={repeat}: {unit}"
                );
                if local && case == 0 && repeat == 0 {
                    // Local cache publication has a separate finisher. Wait for
                    // its actual receipt instead of racing the second compile.
                    let receipt = source.join("localcache/finish.jsonl");
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                    loop {
                        if let Ok(text) = std::fs::read_to_string(&receipt) {
                            let finished: serde_json::Value =
                                serde_json::from_str(text.lines().last().unwrap()).unwrap();
                            assert_eq!(finished["ok"], true, "{finished}");
                            break;
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "local cache finisher timed out"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
        }
    }
}
