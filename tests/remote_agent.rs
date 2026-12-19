//! Protocol tests for `justrust __agent`, run locally as a subprocess (no
//! network): writes, deletes, barriers, write failures, runs and cancel.
//!
//! The agent gets a prefix, so every absolute path it is sent lands under a
//! scratch directory.

#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "../src/remote_proto.rs"]
mod remote_proto;

use remote_proto::{Msg, VERSION, read_frame, write_frame};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Agent {
    child: Child,
    w: Option<BufWriter<ChildStdin>>,
    rx: Receiver<(Msg, Vec<u8>)>,
    dir: PathBuf,
}

fn scratch(name: &str) -> PathBuf {
    let base = std::env::var_os("JCODE_SCRATCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = base.join(format!("jr-agent-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

// A concurrent test fork can briefly inherit the just-closed copy writer.
// Linux rejects exec with ETXTBSY until that writer is closed in the child.
// Retry only this setup condition, never a protocol/build failure.
fn spawn_after_copy(command: &mut Command) -> std::io::Result<Child> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match command.spawn() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

#[test]
fn probe_resolves_registered_bundle_without_executing_receipt_paths() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    let home = scratch("probe-layout");
    let root = home.join("toolchains");
    let id = "jr-deadbee";
    let probe = || {
        let out = Command::new(env!("CARGO_BIN_EXE_justrust"))
            .env("JUSTRUST_HOME", &home)
            .args(["__probe-toolchain", id])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    assert_eq!(probe(), "absent");
    let managed = root.join("managed/staged").join(id);
    fs::create_dir_all(managed.join("bin")).unwrap();
    let marker = serde_json::json!({"id":id,"manifest_date":"","manifest_sha256":"","rustc_version":"","components":[],"installed_at":0,"install_secs":0});
    fs::write(managed.join("justrust-toolchain.json"), marker.to_string()).unwrap();
    for bin in ["cargo", "rustc"] {
        let path = managed.join("bin").join(bin);
        fs::write(&path, b"not executable code").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let register = |path: &Path| {
        fs::write(
            root.join(".slots.json"),
            serde_json::json!({"version":1,"active":{"id":id,"path":path},"last_good":id})
                .to_string(),
        )
        .unwrap()
    };
    register(&managed);
    assert_eq!(probe(), "managed/staged");
    register(Path::new("/not/a/compiler"));
    assert_eq!(probe(), "absent");
    fs::create_dir_all(root.join("staged")).unwrap();
    let staged = root.join("staged").join(id);
    fs::rename(managed, &staged).unwrap();
    assert_eq!(probe(), "staged");
    fs::rename(staged, root.join(id)).unwrap();
    assert_eq!(probe(), "legacy");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn copied_executable_waits_for_writer_to_close() {
    let dir = scratch("copy-writer");
    let path = dir.join("justrust");
    std::fs::copy(env!("CARGO_BIN_EXE_justrust"), &path).unwrap();
    let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let mut command = Command::new(&path);
    command.arg("--version").stdout(Stdio::null());
    assert_eq!(
        command.spawn().unwrap_err().kind(),
        std::io::ErrorKind::ExecutableFileBusy
    );
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        drop(writer);
    });
    let result = spawn_after_copy(&mut command);
    closer.join().unwrap();
    assert!(result.unwrap().wait().unwrap().success());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn copied_executable_propagates_non_busy_spawn_error() {
    let dir = scratch("copy-missing");
    let mut command = Command::new(dir.join("missing"));
    assert_eq!(
        spawn_after_copy(&mut command).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    std::fs::remove_dir_all(dir).unwrap();
}

impl Agent {
    fn start(name: &str) -> Agent {
        Self::start_copy(name, false)
    }

    fn start_copy(name: &str, copy: bool) -> Agent {
        Self::start_in(scratch(name), copy)
    }

    /// A second connection to the mirror `other` serves.
    fn beside(other: &Agent) -> Agent {
        Self::start_in(other.dir.clone(), false)
    }

    fn start_in(dir: PathBuf, copy: bool) -> Agent {
        // ENOSPC recovery sweeps TMPDIR and looks for idle builds in
        // ~/.cache and ~/.jcode/scratch, not just JUSTRUST_HOME. Keep it
        // away from other builds on the runner, even under disk pressure.
        let tmp = dir.join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let executable = if copy {
            let path = dir.join("justrust");
            std::fs::copy(env!("CARGO_BIN_EXE_justrust"), &path).unwrap();
            path
        } else {
            PathBuf::from(env!("CARGO_BIN_EXE_justrust"))
        };
        let mut command = Command::new(executable);
        // The offline Cargo checks still need the installed toolchain.
        if std::env::var_os("RUSTUP_HOME").is_none()
            && let Some(home) = dirs::home_dir()
        {
            command.env("RUSTUP_HOME", home.join(".rustup"));
        }
        command
            .arg("__agent")
            .arg(dir.join("root"))
            .env("HOME", &dir)
            .env("JUSTRUST_HOME", dir.join("home"))
            .env("TMPDIR", tmp)
            .env("JUSTRUST_NO_TELEMETRY", "1")
            .env("JUSTRUST_NO_UPDATE", "1")
            .env("JUSTRUST_PREBUILT", "off")
            .env_remove("JUSTRUST_DEPCACHE_DIR")
            .env_remove("JUSTRUST_CARGO_RESIDENT_DIR")
            .env_remove("JUSTRUST_RUN_DIR")
            .env_remove("JUSTRUST_DISABLE")
            .env_remove("RUSTC")
            .env_remove("RUSTDOC")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JUSTRUST_REAL_RUSTC")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = if copy {
            spawn_after_copy(&mut command)
        } else {
            command.spawn()
        }
        .unwrap();
        let mut w = BufWriter::new(child.stdin.take().unwrap());
        let mut r = BufReader::new(child.stdout.take().unwrap());
        write_frame(
            &mut w,
            &Msg::Hello {
                version: VERSION,
                caps: vec![],
            },
            &[],
        )
        .unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || read_all(&mut r, tx));
        let a = Agent {
            child,
            w: Some(w),
            rx,
            dir,
        };
        assert_eq!(
            a.recv().0,
            Msg::Hello {
                version: VERSION,
                caps: vec!["checkpoint-hash".into()],
            }
        );
        a
    }

    fn send(&mut self, m: Msg, payload: &[u8]) {
        write_frame(self.w.as_mut().unwrap(), &m, payload).unwrap();
    }

    #[track_caller]
    fn recv(&self) -> (Msg, Vec<u8>) {
        self.rx
            .recv_timeout(Duration::from_secs(20))
            .expect("agent answered")
    }

    /// Paths the agent reports as failed.
    fn barrier(&mut self, id: u64) -> Vec<String> {
        self.send(Msg::Barrier { id }, &[]);
        match self.recv() {
            (
                Msg::BarrierAck {
                    id: got, failed, ..
                },
                _,
            ) => {
                assert_eq!(got, id);
                failed
            }
            other => panic!("expected BarrierAck, got {other:?}"),
        }
    }

    fn at(&self, p: &str) -> PathBuf {
        self.dir.join("root").join(p.trim_start_matches('/'))
    }

    // Read readiness from the same stream as admission failures. Polling
    // files or process names hid terminal errors until the startup timeout.
    fn wait_ready(&self, id: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut stdout = Vec::new();
        loop {
            let (msg, data) = self
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("waiting for fixture-ready");
            match msg {
                Msg::Out { id: got, stream: 1 } if got == id => {
                    stdout.extend(data);
                    if stdout
                        .windows(b"fixture-ready\n".len())
                        .any(|w| w == b"fixture-ready\n")
                    {
                        return;
                    }
                }
                Msg::Out { id: got, stream: 2 } if got == id => {
                    eprint!("{}", String::from_utf8_lossy(&data))
                }
                other => panic!("fixture failed before readiness: {other:?}"),
            }
        }
    }

    /// Collect a run's output until `Exit`: (stdout, code).
    fn wait_run(&self, id: u64) -> (String, i32) {
        let mut out = String::new();
        loop {
            match self.recv() {
                (Msg::Out { id: i, stream: 1 }, d) if i == id => {
                    out.push_str(&String::from_utf8_lossy(&d))
                }
                (Msg::Out { id, stream: 2 }, d) => {
                    eprintln!("run {id}: {}", String::from_utf8_lossy(&d));
                }
                (Msg::Out { .. }, _) => {}
                (Msg::Exit { id: i, code, .. }, _) if i == id => return (out, code),
                (Msg::Error { msg, .. }, _) => panic!("run error: {msg}"),
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn read_all(r: &mut BufReader<ChildStdout>, tx: std::sync::mpsc::Sender<(Msg, Vec<u8>)>) {
    while let Ok(Some(f)) = read_frame(r) {
        if tx.send(f).is_err() {
            return;
        }
    }
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

#[test]
fn completed_run_reports_exit_while_another_roots_registration_is_blocked() {
    let mut a = Agent::start("exit-during-enrollment");
    for (path, contents) in [("/p/source", ""), ("/other/source", "")] {
        a.send(
            Msg::Write {
                path: path.into(),
                mode: 0o644,
            },
            contents.as_bytes(),
        );
    }
    for path in ["/p", "/other"] {
        a.send(Msg::Synced { path: path.into() }, &[]);
    }
    assert!(a.barrier(40).is_empty());
    let root_hash = |root: &Path| {
        root.as_os_str()
            .as_encoded_bytes()
            .iter()
            .fold(0xcbf29ce484222325u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
            })
    };
    let lock_path = |root: &Path| {
        a.dir.join(format!(
            "home/remote/evict-locks/{:016x}.lock",
            root_hash(root)
        ))
    };
    let other = std::fs::File::open(lock_path(&a.at("/other"))).unwrap();
    let own = std::fs::File::open(lock_path(&a.at("/p"))).unwrap();
    other.lock().unwrap();
    a.send(
        Msg::Run {
            id: 41,
            cwd: "/p".into(),
            args: vec![
                "cargo".into(),
                "-c".into(),
                "echo fixture-ready; while [ ! -e go ]; do sleep 0.01; done".into(),
            ],
            env: fake_cargo_env("sh"),
            roots: vec![],
            start: false,
            run_id: "exit-during-enrollment".into(),
        },
        &[],
    );
    a.wait_ready(41, Duration::from_secs(30));
    a.send(
        Msg::Synced {
            path: "/other".into(),
        },
        &[],
    );
    // The following barrier stays queued behind the unrelated exclusive flock.
    a.send(Msg::Barrier { id: 42 }, &[]);
    // A Linux write lease on the real receipt blocks end() opening it, not
    // the run or result stream. Suppress lease-break signals to the test
    // process. Explicit unlock also handles concurrent fork inheritance.
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    let scope = std::fs::read_dir(a.dir.join("home/remote/evict-registry"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let receipt = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(scope.join(format!("{:016x}.json", root_hash(&a.at("/p")))))
        .unwrap();
    let fcntl = |cmd, arg: libc::c_int| {
        // SAFETY: receipt owns this fd and these fcntl commands take integers.
        let rc = unsafe { libc::fcntl(receipt.as_raw_fd(), cmd, arg) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    };
    fcntl(libc::F_SETLEASE, libc::F_WRLCK);
    fcntl(libc::F_SETOWN, 0);
    assert_ne!(receipt.metadata().unwrap().permissions().mode() & 0o100, 0);
    std::fs::write(a.at("/p/go"), b"").unwrap();
    loop {
        match a.recv().0 {
            Msg::Out { id: 41, .. } | Msg::RunFiles { id: 41 } => (),
            Msg::Exit {
                id: 41, code: 0, ..
            } => break,
            other => panic!("unexpected frame {other:?}"),
        }
    }
    assert!(
        own.try_lock().is_err(),
        "Exit precedes activity finalization"
    );
    fcntl(libc::F_SETLEASE, libc::F_UNLCK);
    // The independent root clears its durable activity marker even though
    // the Synced handler is still waiting on the other root's exclusive lock.
    let deadline = Instant::now() + Duration::from_secs(10);
    while receipt.metadata().unwrap().permissions().mode() & 0o100 != 0 {
        assert!(
            Instant::now() < deadline,
            "unrelated enrollment blocked finalization"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(other);
    assert!(matches!(a.recv().0, Msg::BarrierAck { id: 42, .. }));
    drop(a.w.take());
    assert!(a.child.wait().unwrap().success());
    own.try_lock()
        .expect("graceful EOF released completed build's lock");
}

#[test]
fn authenticated_enrollment_survives_agent_exit_and_native_gc_defaults_dry() {
    let mut agent = Agent::start("durable-gc-restart");
    agent.send(
        Msg::Write {
            path: "/project/src/lib.rs".into(),
            mode: 0o644,
        },
        b"// source survives GC\n",
    );
    assert!(agent.barrier(1).is_empty());
    let target = agent.at("/project/target/debug");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"recomputable").unwrap();
    // Reproduce the shipping upgrade boundary, not only fresh 0600 locks.
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let root = agent.at("/project");
    let hash = root
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
    let locks = agent.dir.join("home/remote/evict-locks");
    std::fs::create_dir_all(&locks).unwrap();
    std::fs::set_permissions(&locks, std::fs::Permissions::from_mode(0o755)).unwrap();
    let lock = locks.join(format!("{hash:016x}.lock"));
    std::fs::write(&lock, b"legacy inode").unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o664)).unwrap();
    let inode = std::fs::metadata(&lock).unwrap().ino();
    agent.send(
        Msg::Synced {
            path: "/project".into(),
        },
        &[],
    );
    assert!(agent.barrier(2).is_empty());
    agent.send(
        Msg::Run {
            id: 3,
            cwd: "/project".into(),
            args: vec!["--version".into()],
            env: vec![],
            roots: vec![],
            start: false,
            run_id: String::new(),
        },
        &[],
    );
    let (version, code) = agent.wait_run(3);
    assert_eq!(code, 0);
    assert!(version.starts_with("justrust "), "{version}");
    assert_eq!(std::fs::metadata(&lock).unwrap().ino(), inode);
    assert_eq!(std::fs::metadata(&lock).unwrap().mode() & 0o7777, 0o600);
    assert_eq!(std::fs::read(&lock).unwrap(), b"legacy inode");
    drop(agent.w.take());
    assert!(agent.child.wait().unwrap().success());
    let output = Command::new(env!("CARGO_BIN_EXE_justrust"))
        .args(["remote", "gc", "--prefix"])
        .arg(agent.dir.join("root"))
        .env("HOME", &agent.dir)
        .env("TMPDIR", agent.dir.join("tmp"))
        .env("JUSTRUST_HOME", agent.dir.join("home"))
        .env("JUSTRUST_REMOTE_EVICT", "on")
        .env("JUSTRUST_NO_TELEMETRY", "1")
        .env("JUSTRUST_NO_UPDATE", "1")
        .output()
        .unwrap();
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{diagnostics}");
    assert!(
        diagnostics.contains("native dry plan registered=1"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("Recent"), "{diagnostics}");
    assert_eq!(
        read(&agent.at("/project/src/lib.rs")),
        "// source survives GC\n"
    );
    assert!(target.join("artifact").exists());
}

#[test]
fn writes_deletes_and_barriers() {
    let mut a = Agent::start("writes");
    a.send(
        Msg::Write {
            path: "/proj/src/lib.rs".into(),
            mode: 0o644,
        },
        b"pub fn a() {}",
    );
    a.send(
        Msg::Write {
            path: "/proj/src/new/mod.rs".into(),
            mode: 0o755,
        },
        b"// new",
    );
    a.send(
        Msg::Write {
            path: "/proj/src/old.rs".into(),
            mode: 0o644,
        },
        b"old",
    );
    assert!(a.barrier(1).is_empty());
    assert_eq!(read(&a.at("/proj/src/lib.rs")), "pub fn a() {}");
    assert_eq!(read(&a.at("/proj/src/new/mod.rs")), "// new");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(a.at("/proj/src/new/mod.rs"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);

    // Overwrite, delete a file, delete a whole directory, delete a path that
    // is already gone (not an error).
    a.send(
        Msg::Write {
            path: "/proj/src/lib.rs".into(),
            mode: 0o644,
        },
        b"pub fn b() {}",
    );
    a.send(
        Msg::Delete {
            path: "/proj/src/old.rs".into(),
        },
        &[],
    );
    a.send(
        Msg::Delete {
            path: "/proj/src/new".into(),
        },
        &[],
    );
    a.send(
        Msg::Delete {
            path: "/proj/never-existed.rs".into(),
        },
        &[],
    );
    assert!(a.barrier(2).is_empty());
    assert_eq!(read(&a.at("/proj/src/lib.rs")), "pub fn b() {}");
    assert!(!a.at("/proj/src/old.rs").exists());
    assert!(!a.at("/proj/src/new").exists());
    // No temp files left behind.
    let names: Vec<_> = std::fs::read_dir(a.at("/proj/src"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, vec!["lib.rs".to_string()]);
}

#[test]
fn simultaneous_mirror_writes_use_private_staging_files() {
    use std::os::unix::fs::PermissionsExt;
    let mut a = Agent::start("concurrent-writes");
    let mut b = Agent::beside(&a);
    let path = "/proj/src/lib.rs";
    let dir = a.at("/proj/src");
    std::fs::create_dir_all(&dir).unwrap();
    // This is a legitimate source-tree entry, not ours to overwrite.
    let sibling = dir.join(".lib.rs.jr-tmp");
    std::fs::write(&sibling, "keep").unwrap();
    let publish = |agent: &mut Agent, byte, mode| {
        let data = vec![byte; 128 * 1024];
        let mut failures = 0;
        for id in 0..32 {
            agent.send(
                Msg::Write {
                    path: path.into(),
                    mode,
                },
                &data,
            );
            failures += agent.barrier(id).len();
        }
        failures
    };
    let failures = std::thread::scope(|scope| {
        let first = scope.spawn(|| publish(&mut a, b'a', 0o600));
        let second = publish(&mut b, b'b', 0o755);
        first.join().unwrap() + second
    });
    assert_eq!(failures, 0, "failed writes across 64 sync barriers");
    let bytes = std::fs::read(a.at(path)).unwrap();
    let mode = std::fs::metadata(a.at(path)).unwrap().permissions().mode() & 0o777;
    assert_eq!(bytes.len(), 128 * 1024);
    assert!(matches!((bytes[0], mode), (b'a', 0o600) | (b'b', 0o755)));
    assert!(bytes.iter().all(|&b| b == bytes[0]));
    assert_eq!(read(&sibling), "keep");
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);
}

#[test]
fn failed_writes_fail_barriers_until_fixed() {
    let mut a = Agent::start("fail");
    a.send(
        Msg::Write {
            path: "/proj/a".into(),
            mode: 0o644,
        },
        b"file",
    );
    // `a` is a file, so nothing can be written under it.
    a.send(
        Msg::Write {
            path: "/proj/a/b.rs".into(),
            mode: 0o644,
        },
        b"x",
    );
    a.send(
        Msg::Write {
            path: "/proj/ok.rs".into(),
            mode: 0o644,
        },
        b"ok",
    );
    assert_eq!(a.barrier(1), vec!["/proj/a/b.rs".to_string()]);
    // Still reported: the tree is still wrong.
    assert_eq!(a.barrier(2), vec!["/proj/a/b.rs".to_string()]);
    // Fixed by a later successful write of the same path.
    a.send(
        Msg::Delete {
            path: "/proj/a".into(),
        },
        &[],
    );
    a.send(
        Msg::Write {
            path: "/proj/a/b.rs".into(),
            mode: 0o644,
        },
        b"x",
    );
    assert!(a.barrier(3).is_empty());
    assert_eq!(read(&a.at("/proj/a/b.rs")), "x");

    // A failure cleared by an out-of-band mirror (rsync) of its root.
    a.send(
        Msg::Write {
            path: "/proj/ok.rs/c.rs".into(),
            mode: 0o644,
        },
        b"x",
    );
    assert_eq!(a.barrier(4), vec!["/proj/ok.rs/c.rs".to_string()]);
    a.send(
        Msg::Synced {
            path: "/other".into(),
        },
        &[],
    );
    assert_eq!(a.barrier(5).len(), 1);
    a.send(
        Msg::Synced {
            path: "/proj".into(),
        },
        &[],
    );
    assert!(a.barrier(6).is_empty());
}

#[test]
fn live_cpu_samples_are_opt_in_and_arrive_before_exit() {
    let mut a = Agent::start("live-cpu");
    for (path, data) in [
        (
            "/proj/Cargo.toml",
            "[package]\nname=\"live-cpu\"\nversion=\"0.0.0\"\nedition=\"2024\"\n",
        ),
        (
            "/proj/src/main.rs",
            r#"
fn main() {
    assert!(std::env::var_os("JUSTRUST_LIVE_CPU").is_none());
    let start = std::time::Instant::now();
    while start.elapsed().as_millis() < 1200 {
        std::hint::black_box((0u64..10000).fold(0u64, u64::wrapping_add));
    }
    println!("workload complete");
}
"#,
        ),
    ] {
        a.send(
            Msg::Write {
                path: path.into(),
                mode: 0o644,
            },
            data.as_bytes(),
        );
    }
    assert!(a.barrier(90).is_empty());
    for (id, enabled) in [(91, true), (92, false)] {
        let mut env = vec![
            ("JUSTRUST_TOOLCHAIN".into(), "system".into()),
            ("JUSTRUST_DISABLE".into(), "0".into()),
            (
                "CARGO_TARGET_DIR".into(),
                a.at("/proj/target").to_string_lossy().into_owned(),
            ),
        ];
        if enabled {
            env.push((remote_proto::CLIENT_LIVE_CPU.into(), "1".into()));
        }
        a.send(
            Msg::Run {
                id,
                cwd: "/proj".into(),
                args: vec!["run".into(), "--offline".into()],
                env,
                roots: vec![],
                start: false,
                run_id: format!("live-cpu-{}-{id}", std::process::id()),
            },
            &[],
        );
        let mut measured = false;
        let mut output = String::new();
        loop {
            match a.recv() {
                (
                    Msg::Out {
                        id: got,
                        stream: remote_proto::LIVE_CPU_STREAM,
                    },
                    data,
                ) if got == id => {
                    assert!(enabled, "legacy clients must never see CPU frames");
                    let cpu: serde_json::Value = serde_json::from_slice(&data).unwrap();
                    let cores = cpu["build_cores"].as_f64().unwrap();
                    let ncpu = cpu["ncpu"].as_u64().unwrap();
                    assert!(ncpu > 0 && cores.is_finite() && cores >= 0.0 && cores <= ncpu as f64);
                    assert!(cpu["t"].as_f64().unwrap() > 1_700_000_000.0);
                    measured |= cores > 0.0;
                }
                (Msg::Out { id: got, .. }, data) if got == id => {
                    output.push_str(&String::from_utf8_lossy(&data));
                }
                (Msg::RunFiles { id: got }, _) if got == id => {}
                (Msg::Exit { id: got, code, .. }, _) if got == id => {
                    assert_eq!(code, 0, "{output}");
                    assert!(output.contains("workload complete"), "{output}");
                    assert_eq!(
                        measured, enabled,
                        "actual CPU sample must arrive before Exit"
                    );
                    break;
                }
                other => panic!("unexpected CPU telemetry frame {other:?}: {output}"),
            }
        }
    }
}

#[test]
fn runs_stream_output_and_exit_codes() {
    let mut a = Agent::start("run");
    a.send(
        Msg::Mkdir {
            path: "/proj".into(),
        },
        &[],
    );
    let cwd = "/proj".to_string();
    a.send(
        Msg::Run {
            id: 7,
            cwd: cwd.clone(),
            args: vec!["--version".into()],
            env: vec![],
            roots: vec![],
            start: false,
            run_id: String::new(),
        },
        &[],
    );
    let (out, code) = a.wait_run(7);
    assert_eq!(code, 0);
    assert!(out.starts_with("justrust "), "{out}");

    // A failing command reports its exit code, not an infrastructure error.
    a.send(
        Msg::Run {
            id: 8,
            cwd,
            args: vec!["no-such-subcommand".into()],
            env: vec![],
            roots: vec![],
            start: false,
            run_id: String::new(),
        },
        &[],
    );
    let (_, code) = a.wait_run(8);
    assert_ne!(code, 0);

    // A missing cwd is an infrastructure error.
    a.send(
        Msg::Run {
            id: 9,
            cwd: "/nope".into(),
            args: vec!["--version".into()],
            env: vec![],
            roots: vec![],
            start: false,
            run_id: String::new(),
        },
        &[],
    );
    match a.recv() {
        (Msg::Error { id: 9, .. }, _) => {}
        other => panic!("expected Error, got {other:?}"),
    }
}

#[test]
fn run_children_preserve_distinct_umasks_without_changing_agent_default() {
    use std::os::unix::fs::MetadataExt;
    let output = Command::new("sh").args(["-c", "umask"]).output().unwrap();
    let original =
        u32::from_str_radix(std::str::from_utf8(&output.stdout).unwrap().trim(), 8).unwrap();
    let mut a = Agent::start("run-masks");
    a.send(
        Msg::Mkdir {
            path: "/proj".into(),
        },
        &[],
    );
    for (id, mask) in [(80, Some("0077")), (81, Some("0022")), (82, None)] {
        let mut env = fake_cargo_env("sh");
        if let Some(mask) = mask {
            env.push((remote_proto::CLIENT_UMASK.into(), mask.into()));
        }
        a.send(Msg::Run {
            id, cwd: "/proj".into(),
            args: vec!["cargo".into(), "-c".into(), format!("umask; printf 'metadata=%s\n' \"${{JUSTRUST_CLIENT_UMASK-unset}}\"; : > file-{id}; mkdir dir-{id}")],
            env, roots: vec![], start: false, run_id: String::new(),
        }, &[]);
    }
    let mut pending = std::collections::BTreeSet::from([80, 81, 82]);
    let mut outputs = std::collections::BTreeMap::<u64, String>::new();
    while !pending.is_empty() {
        match a.recv() {
            (Msg::Out { id, .. }, data) => outputs
                .entry(id)
                .or_default()
                .push_str(&String::from_utf8_lossy(&data)),
            (Msg::Exit { id, code, .. }, _) => {
                assert_eq!(code, 0, "run {id}: {outputs:?}");
                assert!(pending.remove(&id));
            }
            other => panic!("unexpected mask frame {other:?}"),
        }
    }
    for (id, mask) in [(80, 0o077), (81, 0o022), (82, original)] {
        let output = &outputs[&id];
        assert_eq!(
            u32::from_str_radix(output.lines().next().unwrap().trim(), 8).unwrap(),
            mask
        );
        assert!(
            output.contains("metadata=unset"),
            "transport metadata must not become Cargo env: {output}"
        );
        assert_eq!(
            std::fs::metadata(a.at(&format!("/proj/file-{id}")))
                .unwrap()
                .mode()
                & 0o777,
            0o666 & !mask
        );
        assert_eq!(
            std::fs::metadata(a.at(&format!("/proj/dir-{id}")))
                .unwrap()
                .mode()
                & 0o777,
            0o777 & !mask
        );
    }
}

#[test]
fn invalid_caller_umask_rejects_run_before_execution() {
    let mut a = Agent::start("invalid-mask");
    a.send(
        Msg::Mkdir {
            path: "/proj".into(),
        },
        &[],
    );
    assert!(a.barrier(91).is_empty());
    a.send(
        Msg::Run {
            id: 92,
            cwd: "/proj".into(),
            args: vec!["--version".into()],
            env: vec![(remote_proto::CLIENT_UMASK.into(), "1777".into())],
            roots: vec![],
            start: false,
            run_id: String::new(),
        },
        &[],
    );
    match a.recv() {
        (Msg::Error { id: 92, msg }, _) => {
            assert!(msg.contains("invalid caller file creation mask"), "{msg}")
        }
        other => panic!("invalid mask must not execute: {other:?}"),
    }
}

#[test]
fn failed_publish_in_other_root_requires_exact_repair_before_unchanged_run() {
    let mut a = Agent::start("disk-recovery-other-root");
    for (path, data) in [
        ("/idle/lib.rs", &b"old idle source"[..]),
        (
            "/build/Cargo.toml",
            &b"[package]\nname=\"disk-recovery-check\"\nversion=\"0.0.0\"\nedition=\"2024\"\n"[..],
        ),
        ("/build/src/lib.rs", &b"pub fn answer() -> u32 { 42 }\n"[..]),
    ] {
        a.send(
            Msg::Write {
                path: path.into(),
                mode: 0o644,
            },
            data,
        );
    }
    assert!(a.barrier(1).is_empty());
    // Force publication to fail *after* writing the private staging file.
    // The agent must clean it up and keep rejecting runs after we remove
    // the obstruction, until the exact path has been repaired.
    let dest = a.at("/idle/lib.rs");
    let old = a.at("/idle/old");
    std::fs::rename(&dest, &old).unwrap();
    std::fs::create_dir(&dest).unwrap();
    a.send(
        Msg::Write {
            path: "/idle/lib.rs".into(),
            mode: 0o644,
        },
        b"latest idle source",
    );
    a.send(Msg::Barrier { id: 2 }, &[]);
    assert_eq!(
        a.recv().0,
        Msg::BarrierAck {
            id: 2,
            failed: vec!["/idle/lib.rs".into()],
            disk_full: false,
            lost: vec![],
        }
    );
    std::fs::remove_dir(&dest).unwrap();
    std::fs::rename(&old, &dest).unwrap();
    assert_eq!(std::fs::read_dir(a.at("/idle")).unwrap().count(), 1);
    assert_eq!(read(&dest), "old idle source");
    let request = |a: &Agent, id| Msg::RunSync {
        id,
        cwd: "/build".into(),
        args: vec!["check".into(), "--offline".into()],
        env: vec![
            ("JUSTRUST_TOOLCHAIN".into(), "system".into()),
            ("JUSTRUST_DISABLE".into(), "0".into()),
            (
                "CARGO_TARGET_DIR".into(),
                a.at("/build/target").to_string_lossy().into_owned(),
            ),
        ],
        roots: vec![],
        start: false,
        run_id: format!("disk-recovery-{}-{id}", std::process::id()),
    };
    for id in [3, 4] {
        let msg = request(&a, id);
        a.send(msg, &[]);
        assert_eq!(
            a.recv().0,
            Msg::BarrierAck {
                id,
                failed: vec!["/idle/lib.rs".into()],
                disk_full: false,
                lost: vec![],
            }
        );
        assert!(matches!(a.recv().0, Msg::Error { id: got, .. } if got == id));
        assert!(!a.at("/build/target").exists());
    }
    // This is the exact frame the daemon's cross-root retry now sends.
    // No changes to /build, no Synced frame, no restart or failure reset.
    a.send(
        Msg::Write {
            path: "/idle/lib.rs".into(),
            mode: 0o644,
        },
        b"latest idle source",
    );
    let msg = request(&a, 5);
    a.send(msg, &[]);
    assert_eq!(
        a.recv().0,
        Msg::BarrierAck {
            id: 5,
            failed: vec![],
            disk_full: false,
            lost: vec![],
        }
    );
    loop {
        match a.recv() {
            (Msg::Out { id: 5, .. } | Msg::RunFiles { id: 5 }, _) => {}
            (Msg::Exit { id: 5, code, .. }, _) => {
                assert_eq!(code, 0);
                break;
            }
            other => panic!("unexpected recovery run frame: {other:?}"),
        }
    }
    assert_eq!(read(&a.at("/idle/lib.rs")), "latest idle source");
    assert!(a.at("/build/target").is_dir());
}

#[test]
fn sync_run_rejects_failed_writes_then_checks_latest_source_and_reuses_artifacts() {
    let mut a = Agent::start("pipeline-check");
    for (path, data) in [
        (
            "/proj/Cargo.toml",
            &br#"[package]
name="pipeline-check"
version="0.0.0"
edition="2024"
"#[..],
        ),
        ("/proj/src/lib.rs", &b"pub fn answer() -> u32 { 42 }\n"[..]),
        ("/block", &b"not a directory"[..]),
        ("/block/nested.rs", &b"this write must fail"[..]),
    ] {
        a.send(
            Msg::Write {
                path: path.into(),
                mode: 0o644,
            },
            data,
        );
    }
    let request = |a: &Agent, id| Msg::RunSync {
        id,
        cwd: "/proj".into(),
        args: vec!["check".into(), "--offline".into()],
        env: vec![
            ("JUSTRUST_TOOLCHAIN".into(), "system".into()),
            ("JUSTRUST_DISABLE".into(), "0".into()),
            (
                "CARGO_TARGET_DIR".into(),
                a.at("/proj/target").to_string_lossy().into_owned(),
            ),
        ],
        roots: vec![],
        start: false,
        run_id: format!("pipeline-check-{}-{id}", std::process::id()),
    };
    for id in [50, 51] {
        let msg = request(&a, id);
        a.send(msg, &[]);
        assert_eq!(
            a.recv().0,
            Msg::BarrierAck {
                id,
                failed: vec!["/block/nested.rs".into()],
                disk_full: false,
                lost: vec![],
            }
        );
        assert!(matches!(a.recv().0, Msg::Error { id: got, .. } if got == id));
        assert!(
            !a.at("/proj/target").exists(),
            "rejected request must never invoke cargo"
        );
    }
    a.send(
        Msg::Delete {
            path: "/block".into(),
        },
        &[],
    );
    a.send(
        Msg::Write {
            path: "/block/nested.rs".into(),
            mode: 0o644,
        },
        b"repaired",
    );
    for (id, source, success, compiled) in [
        (52, "pub fn answer() -> u32 { 42 }\n", true, 1),
        (53, "pub fn answer() -> u32 { false }\n", false, 1),
        (54, "pub fn answer() -> u32 { 43 }\n", true, 1),
        (55, "pub fn answer() -> u32 { 43 }\n", true, 0),
    ] {
        // No standalone barrier, source write and run are ordered on one stream.
        if id != 55 {
            a.send(
                Msg::Write {
                    path: "/proj/src/lib.rs".into(),
                    mode: 0o644,
                },
                source.as_bytes(),
            );
        }
        let msg = request(&a, id);
        a.send(msg, &[]);
        assert_eq!(
            a.recv().0,
            Msg::BarrierAck {
                id,
                failed: vec![],
                disk_full: false,
                lost: vec![],
            }
        );
        let mut output = String::new();
        loop {
            match a.recv() {
                (Msg::Out { id: got, .. }, data) if got == id => {
                    output.push_str(&String::from_utf8_lossy(&data))
                }
                (Msg::RunFiles { id: got }, _) if got == id => {}
                (Msg::Exit { id: got, code, .. }, data) if got == id => {
                    assert_eq!(
                        code == 0,
                        success,
                        "latest source must determine verdict: {output}"
                    );
                    let summary: serde_json::Value = serde_json::from_slice(&data).unwrap();
                    assert_eq!(summary["units"]["compiled"], compiled, "{output}");
                    if !success {
                        assert!(output.contains("mismatched types"), "{output}");
                    }
                    break;
                }
                other => panic!("unexpected pipeline frame {other:?}: {output}"),
            }
        }
    }
}

#[test]
fn replaced_agent_executable_still_checks_with_stable_recording_shims() {
    use std::os::unix::fs::PermissionsExt;
    let mut a = Agent::start_copy("replace-check", true);
    let replacement = a.dir.join("replacement");
    std::fs::write(&replacement, b"#!/bin/sh\nexit 97\n").unwrap();
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&replacement, a.dir.join("justrust")).unwrap();
    // The old agent has now lost its installed pathname. Running the new
    // pathname exits 97, while spawning current_exe on Linux gives ENOENT.
    assert!(
        !std::fs::read_link(format!("/proc/{}/exe", a.child.id()))
            .unwrap()
            .exists()
    );
    for (path, data) in [
        (
            "/proj/Cargo.toml",
            b"[package]\nname='snapshot-check'\nversion='0.0.0'\nedition='2021'\n[workspace]\n"
                .as_slice(),
        ),
        (
            "/proj/src/lib.rs",
            b"pub fn answer() -> u32 { 42 }\n".as_slice(),
        ),
    ] {
        a.send(
            Msg::Write {
                path: path.into(),
                mode: 0o644,
            },
            data,
        );
    }
    assert!(a.barrier(100).is_empty());
    let mut snapshots = std::fs::read_dir(a.dir.join("home/bin/agent")).unwrap();
    let pinned = snapshots.next().unwrap().unwrap().path().join("justrust");
    assert!(
        snapshots.next().is_none(),
        "one reusable snapshot per running binary"
    );
    for id in [101, 102, 103] {
        let recorded = id != 102;
        a.send(
            Msg::Run {
                id,
                cwd: "/proj".into(),
                args: if recorded {
                    vec!["check".into(), "--offline".into()]
                } else {
                    vec!["cargo".into(), "check".into(), "--offline".into()]
                },
                env: vec![
                    ("JUSTRUST_TOOLCHAIN".into(), "system".into()),
                    (
                        "JUSTRUST_DISABLE".into(),
                        if recorded { "0" } else { "1" }.into(),
                    ),
                    (
                        "CARGO_TARGET_DIR".into(),
                        a.at("/proj/target").to_string_lossy().into_owned(),
                    ),
                ],
                roots: vec![],
                start: false,
                run_id: if recorded {
                    format!("snapshot-check-{}-{id}", std::process::id())
                } else {
                    String::new()
                },
            },
            &[],
        );
        let mut output = String::new();
        loop {
            match a.recv() {
                (Msg::Out { .. }, data) => output.push_str(&String::from_utf8_lossy(&data)),
                (Msg::RunFiles { .. }, _) => {}
                (Msg::Exit { id: got, code, .. }, data) => {
                    assert_eq!(got, id);
                    assert_eq!(code, 0, "real check after replacement: {output}");
                    if recorded {
                        let summary: serde_json::Value = serde_json::from_slice(&data).unwrap();
                        assert_eq!(
                            summary["units"]["compiled"].as_u64().unwrap(),
                            if id == 101 { 1 } else { 0 },
                            "recorded and unrecorded checks must share fresh artifacts: {output}"
                        );
                    }
                    break;
                }
                (Msg::Error { msg, .. }, _) => {
                    panic!("run after atomic replacement failed: {msg}\n{output}")
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }
    let shim = a.dir.join("home/bin/shim/rustc");
    assert_eq!(
        std::fs::canonicalize(shim).unwrap(),
        std::fs::canonicalize(pinned).unwrap()
    );
}

#[test]
fn remote_shadow_preserves_leaf_verdicts_and_normal_build_fallback() {
    let mut a = Agent::start("shadow-routing");
    for (path, data) in [
        (
            "/proj/Cargo.toml",
            "[workspace]\nmembers=['big']\nresolver='2'\n[profile.dev]\ndebug=0\n",
        ),
        (
            "/proj/big/Cargo.toml",
            "[package]\nname='big'\nversion='0.0.0'\nedition='2021'\n",
        ),
        (
            "/proj/big/src/lib.rs",
            "mod leaf;\nmod other;\npub fn api() -> u32 { leaf::double(other::three()) }\n",
        ),
        (
            "/proj/big/src/other.rs",
            "pub(crate) fn three() -> u32 { 3 }\n",
        ),
        (
            "/proj/big/src/leaf.rs",
            "pub(crate) fn double(x: u32) -> u32 { x * 2 }\n#[cfg(test)]\nmod tests {\nuse super::*;\n#[test]\nfn doubles() { assert_eq!(double(2), 4); }\n}\n",
        ),
    ] {
        a.send(
            Msg::Write {
                path: path.into(),
                mode: 0o644,
            },
            data.as_bytes(),
        );
    }
    assert!(a.barrier(200).is_empty());
    let leaf = read(&a.at("/proj/big/src/leaf.rs"));
    // First use records the normal build. Leaf-only edits use the existing
    // opt-in route, including failed tests. Other edits and explicit opt-out
    // must still run the original package. The final repeat reuses artifacts.
    for (id, changed, source, enabled, shadow, code) in [
        (201, "", "".into(), true, false, 0),
        (
            202,
            "/proj/big/src/leaf.rs",
            leaf.replace("x * 2", "x + x"),
            true,
            true,
            0,
        ),
        (
            203,
            "/proj/big/src/leaf.rs",
            leaf.replace("x * 2", "x * 3"),
            true,
            true,
            101,
        ),
        (
            204,
            "/proj/big/src/other.rs",
            "pub(crate) fn three() -> u32 { 1 + 2 }\n".into(),
            true,
            false,
            101,
        ),
        (205, "/proj/big/src/leaf.rs", leaf.clone(), true, false, 0),
        (206, "", "".into(), false, false, 0),
        (207, "", "".into(), true, true, 0),
        (208, "", "".into(), true, true, 0),
    ] {
        if !changed.is_empty() {
            a.send(
                Msg::Write {
                    path: changed.into(),
                    mode: 0o644,
                },
                source.as_bytes(),
            );
            assert!(a.barrier(id + 100).is_empty());
        }
        a.send(
            Msg::Run {
                id,
                cwd: "/proj".into(),
                args: vec![
                    "test".into(),
                    "-p".into(),
                    "big".into(),
                    "--lib".into(),
                    "--offline".into(),
                    "--".into(),
                    "leaf".into(),
                ],
                env: vec![
                    ("JUSTRUST_TOOLCHAIN".into(), "system".into()),
                    (
                        "JUSTRUST_SHADOW".into(),
                        if enabled { "1" } else { "0" }.into(),
                    ),
                    ("JUSTRUST_BUILDD".into(), "0".into()),
                    (
                        "CARGO_TARGET_DIR".into(),
                        a.at("/proj/target").to_string_lossy().into_owned(),
                    ),
                ],
                roots: vec![],
                start: false,
                run_id: format!("shadow-routing-{}-{id}", std::process::id()),
            },
            &[],
        );
        let mut output = String::new();
        loop {
            match a.recv() {
                (Msg::Out { id: got, .. }, data) if got == id => {
                    output.push_str(&String::from_utf8_lossy(&data))
                }
                (Msg::RunFiles { id: got }, _) if got == id => {}
                (
                    Msg::Exit {
                        id: got,
                        code: actual,
                        ..
                    },
                    data,
                ) if got == id => {
                    assert_eq!(
                        actual, code,
                        "latest source must determine verdict: {output}"
                    );
                    assert_eq!(
                        output.contains("leaf crate jr-shadow-leaf"),
                        shadow,
                        "{output}"
                    );
                    let summary: serde_json::Value = serde_json::from_slice(&data).unwrap();
                    assert_eq!(
                        summary["tests"][if code == 0 { "passed" } else { "failed" }],
                        1,
                        "{output}"
                    );
                    assert_eq!(
                        summary["args"][2],
                        if shadow { "jr-shadow-leaf" } else { "big" },
                        "{output}"
                    );
                    if id == 208 {
                        assert_eq!(summary["units"]["compiled"], 0, "{output}");
                    }
                    break;
                }
                other => panic!("unexpected shadow frame {other:?}: {output}"),
            }
        }
    }
    assert!(
        !a.at("/proj/jr-shadow-leaf").exists(),
        "user workspace must not be rewritten"
    );
}

// A managed toolchain's Cargo intentionally takes precedence over REAL_CARGO.
// These protocol fixtures execute sh/sleep, not Rust builds, so explicitly opt
// out of compiler selection instead of depending on the host's installed state.
fn fake_cargo_env(program: &str) -> Vec<(String, String)> {
    vec![
        ("JUSTRUST_REAL_CARGO".into(), program.into()),
        ("JUSTRUST_TOOLCHAIN".into(), "system".into()),
    ]
}

/// `justrust cargo <secs>` with the real cargo pointed at `sleep` is a
/// long-running run that needs no toolchain.
fn sleep_run(id: u64, secs: &str) -> Msg {
    Msg::Run {
        id,
        cwd: "/proj".into(),
        args: vec!["cargo".into(), secs.into()],
        env: fake_cargo_env("sleep"),
        roots: vec![],
        start: false,
        run_id: String::new(),
    }
}

/// Whether a process with this command line exists anywhere on the machine.
/// The machine runs other copies of this test binary (other agents, other
/// checkouts), so `pattern` must be one only this process can have produced:
/// see `own_sleep_secs`.
fn running(pattern: &str) -> bool {
    Command::new("pgrep")
        .args(["-f", pattern])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A sleep duration of about 30s that no other test process on this machine
/// uses, so a search for `sleep <it>` finds this fixture's children only.
fn own_sleep_secs() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("30.{}{nanos:09}", std::process::id())
}

/// Cancel stops the cancelled run's process and leaves the other run and the
/// connection alone.
///
/// The cancelled run reports that it is running before anything else is
/// sent, and holds a file lock for as long as its process lives. The test
/// used to send both runs and cancel the long one as soon as the 0.3s one
/// had finished, which assumes the long one was spawned within those 0.3s.
/// With the whole suite running it sometimes was not, and the agent then
/// answered, correctly, "run cancelled before starting" (that path has its
/// own test below). "It is gone" was also `pgrep -f "sleep 30.101"` over the
/// whole machine, which finds the same sleeper of any other copy of this
/// test running there (build hosts run several agents' suites at once).
#[test]
fn cancel_interrupts_a_run_and_others_continue() {
    let mut a = Agent::start("cancel");
    let lock = start_locked_sleeper(&mut a);
    a.send(sleep_run(2, "0.3"), &[]);
    // Writes and barriers are not blocked by runs in flight.
    a.send(
        Msg::Write {
            path: "/proj/x.rs".into(),
            mode: 0o644,
        },
        b"x",
    );
    assert!(a.barrier(3).is_empty());
    assert_eq!(a.wait_run(2).1, 0);
    a.send(Msg::Cancel { id: 1 }, &[]);
    let (_, code) = a.wait_run(1);
    assert_eq!(code, 128 + libc_sigint());
    assert_sleeper_stopped(&lock);
}

#[test]
fn immediate_pipeline_cancel_is_not_lost_before_pid_registration() {
    let mut a = Agent::start("immediate-cancel");
    a.send(
        Msg::Mkdir {
            path: "/proj".into(),
        },
        &[],
    );
    let secs = own_sleep_secs();
    for id in 100..112 {
        let start = std::time::Instant::now();
        a.send(
            Msg::RunSync {
                id,
                cwd: "/proj".into(),
                args: vec!["cargo".into(), secs.clone()],
                env: fake_cargo_env("sleep"),
                roots: vec![],
                start: false,
                run_id: String::new(),
            },
            &[],
        );
        // Do not wait for Pong, output, or PID publication before cancelling.
        a.send(Msg::Cancel { id }, &[]);
        assert_eq!(
            a.recv().0,
            Msg::BarrierAck {
                id,
                failed: vec![],
                disk_full: false,
                lost: vec![],
            }
        );
        loop {
            match a.recv().0 {
                Msg::Out { id: got, .. } if got == id => {}
                Msg::Exit { id: got, code, .. } if got == id => {
                    assert_ne!(code, 0);
                    break;
                }
                Msg::Error { id: got, msg } if got == id => {
                    assert!(msg.contains("cancelled before starting"), "{msg}");
                    break;
                }
                other => panic!("unexpected cancel frame {other:?}"),
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "Cancel must not wait for sleep to finish"
        );
    }
    assert!(!running(&format!("sleep {secs}")));
    a.send(Msg::Ping, &[]);
    assert!(matches!(a.recv().0, Msg::Pong { active: 0, .. }));
}

// The shell holds an exclusive lock through exec. Unlike a host-wide name
// search, this tracks this fixture's descendant even during concurrent runs.
fn start_locked_sleeper(a: &mut Agent) -> std::fs::File {
    a.send(
        Msg::Mkdir {
            path: "/proj".into(),
        },
        &[],
    );
    a.send(
        Msg::Run {
            id: 1,
            cwd: "/proj".into(),
            args: vec![
                "cargo".into(),
                "-c".into(),
                "exec 9>child.lock; flock -x 9 || exit 1; echo fixture-ready; exec sleep 30".into(),
            ],
            env: fake_cargo_env("sh"),
            roots: vec![],
            start: false,
            run_id: String::new(),
        },
        &[],
    );
    a.wait_ready(1, Duration::from_secs(10));
    let lock = std::fs::File::open(a.at("/proj/child.lock")).unwrap();
    assert!(matches!(
        lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    lock
}

fn assert_sleeper_stopped(lock: &std::fs::File) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match lock.try_lock() {
            Ok(()) => return,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            other => panic!("waiting for child to release lock: {other:?}"),
        }
    }
}

#[test]
fn closing_the_connection_stops_runs() {
    let mut a = Agent::start("close");
    let lock = start_locked_sleeper(&mut a);
    a.w.take(); // EOF on the agent's stdin
    let st = a.child.wait().unwrap();
    assert!(st.success(), "{st:?}");
    assert_sleeper_stopped(&lock);
}

#[test]
fn killing_the_agent_stops_runs() {
    let mut a = Agent::start("kill");
    let lock = start_locked_sleeper(&mut a);
    // SAFETY: signalling our own child.
    unsafe {
        libc::kill(a.child.id() as i32, libc::SIGTERM);
    }
    let _ = a.child.wait();
    assert_sleeper_stopped(&lock);
}

#[test]
fn refuses_unknown_protocol_versions() {
    let dir = scratch("version");
    let mut child = Command::new(env!("CARGO_BIN_EXE_justrust"))
        .arg("__agent")
        .arg(&dir)
        .env("JUSTRUST_HOME", dir.join("home"))
        .env("JUSTRUST_NO_TELEMETRY", "1")
        .env("JUSTRUST_NO_UPDATE", "1")
        .env("JUSTRUST_PREBUILT", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut w = child.stdin.take().unwrap();
    write_frame(
        &mut w,
        &Msg::Hello {
            version: 99,
            caps: vec![],
        },
        &[],
    )
    .unwrap();
    let mut r = BufReader::new(child.stdout.take().unwrap());
    match read_frame(&mut r).unwrap() {
        Some((Msg::Error { msg, .. }, _)) => assert!(msg.contains("protocol"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }
    assert!(!child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn serves_v1_daemons() {
    let dir = scratch("v1");
    let mut child = Command::new(env!("CARGO_BIN_EXE_justrust"))
        .arg("__agent")
        .arg(&dir)
        .env("JUSTRUST_HOME", dir.join("home"))
        .env("JUSTRUST_NO_TELEMETRY", "1")
        .env("JUSTRUST_NO_UPDATE", "1")
        .env("JUSTRUST_PREBUILT", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut w = child.stdin.take().unwrap();
    write_frame(
        &mut w,
        &Msg::Hello {
            version: 1,
            caps: vec![],
        },
        &[],
    )
    .unwrap();
    write_frame(&mut w, &Msg::Barrier { id: 1 }, &[]).unwrap();
    drop(w);
    let mut r = BufReader::new(child.stdout.take().unwrap());
    assert_eq!(
        read_frame(&mut r).unwrap().unwrap().0,
        Msg::Hello {
            version: 1,
            caps: vec!["checkpoint-hash".into()],
        }
    );
    assert!(matches!(
        read_frame(&mut r).unwrap().unwrap().0,
        Msg::BarrierAck { id: 1, .. }
    ));
    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

fn libc_sigint() -> i32 {
    2
}

// ------------------------------------------------------------- peer cache

/// Put a depcache entry (one text output, so no binary hashes to compute)
/// into the cache under `home`. Returns (base, out, line).
fn seed_entry(home: &Path, tag: char) -> (String, String, String) {
    let base = tag.to_string().repeat(32);
    let out = "0123456789abcdef".repeat(2);
    let out = format!("{}{}", &out[..31], tag);
    let root = home.join("cache/depcache");
    let dir = root.join("o").join(&out);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("x-abc.d"),
        "@@JUSTRUST_PROFILE_DIR@@/deps/x: a.rs\n",
    )
    .unwrap();
    let meta = r#"{"files":[{"name":"x-abc.d","hash":"h","text":true}],"stderr":[],"wall":4.5}"#;
    std::fs::write(dir.join("meta.json"), meta).unwrap();
    let line = format!(r#"{{"inputs":[],"env":[],"out":"{out}"}}"#);
    std::fs::create_dir_all(root.join("m")).unwrap();
    std::fs::write(
        root.join("m").join(format!("{base}.jsonl")),
        format!("{line}\n"),
    )
    .unwrap();
    (base, out, line)
}

/// Next frame that is not the agent's key-set prefetch (answered with
/// `keys`, as the daemon would).
fn recv_answering_keys(a: &mut Agent, keys: &str) -> (Msg, Vec<u8>) {
    loop {
        match a.recv() {
            (Msg::CacheKeys { id }, _) => a.send(Msg::CacheKeySet { id }, keys.as_bytes()),
            f => return f,
        }
    }
}

fn fetch_bundle(a: &mut Agent, id: u64, out: &str) -> Vec<u8> {
    a.send(
        Msg::CacheFetch {
            id,
            out: out.into(),
        },
        &[],
    );
    let mut data = Vec::new();
    loop {
        match recv_answering_keys(a, "") {
            (Msg::CacheData { id: i, last, ok }, p) if i == id => {
                assert!(ok, "fetch failed");
                data.extend_from_slice(&p);
                if last {
                    return data;
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The agent answers cache requests from its own cache, and an entry moved
/// from one machine to another with `CachePut` arrives intact.
#[test]
fn peer_cache_serves_and_installs_entries() {
    let mut a = Agent::start("peer-a");
    let mut b = Agent::start("peer-b");
    let (base, out, line) = seed_entry(&a.dir.join("home"), 'a');

    a.send(
        Msg::CacheQuery {
            id: 1,
            base: base.clone(),
        },
        &[],
    );
    match recv_answering_keys(&mut a, "") {
        (
            Msg::CacheLines {
                id: 1, lines, outs, ..
            },
            _,
        ) => {
            assert_eq!(lines, vec![line.clone()]);
            assert_eq!(outs.len(), 1);
            assert_eq!(outs[0].out, out);
            assert_eq!(outs[0].wall, 4.5);
            assert!(outs[0].bytes > 0);
        }
        other => panic!("unexpected {other:?}"),
    }
    // Unknown and hostile keys: nothing.
    a.send(
        Msg::CacheQuery {
            id: 2,
            base: "../../etc".into(),
        },
        &[],
    );
    assert!(matches!(
        recv_answering_keys(&mut a, ""),
        (Msg::CacheLines { id: 2, ref lines, .. }, _) if lines.is_empty()
    ));
    a.send(
        Msg::CacheFetch {
            id: 3,
            out: "f".repeat(32),
        },
        &[],
    );
    assert!(matches!(
        recv_answering_keys(&mut a, ""),
        (
            Msg::CacheData {
                id: 3,
                ok: false,
                last: true
            },
            _
        )
    ));
    // Key set.
    a.send(Msg::CacheKeys { id: 4 }, &[]);
    match recv_answering_keys(&mut a, "") {
        (Msg::CacheKeySet { id: 4 }, p) => assert_eq!(String::from_utf8(p).unwrap(), base),
        other => panic!("unexpected {other:?}"),
    }

    let bundle = fetch_bundle(&mut a, 5, &out);
    assert!(!bundle.is_empty());

    // b takes it only for a compiler it uses.
    let item = |tc: &str| remote_proto::OfferItem {
        base: base.clone(),
        line: line.clone(),
        out: out.clone(),
        bytes: 10,
        wall: 4.5,
        tc: tc.into(),
    };
    let broot = b.dir.join("home/cache/depcache");
    std::fs::create_dir_all(&broot).unwrap();
    std::fs::write(broot.join("peer-toolchains"), "1.99 abc\n").unwrap();
    b.send(
        Msg::CacheOffer {
            id: 6,
            items: vec![item("1.99 abc"), item("1.0 other")],
        },
        &[],
    );
    match recv_answering_keys(&mut b, "") {
        (Msg::CacheWant { id: 6, outs }, _) => {
            assert_eq!(outs, vec![out.clone(), out.clone()][..1])
        }
        other => panic!("unexpected {other:?}"),
    }
    // Sent in two chunks.
    let mid = bundle.len() / 2;
    for (chunk, last) in [(&bundle[..mid], false), (&bundle[mid..], true)] {
        b.send(
            Msg::CachePut {
                id: 7,
                base: base.clone(),
                line: line.clone(),
                out: out.clone(),
                last,
            },
            chunk,
        );
    }
    // Installed (asynchronously): b now serves it, byte for byte.
    let mut ok = false;
    for i in 0..100 {
        b.send(
            Msg::CacheQuery {
                id: 100 + i,
                base: base.clone(),
            },
            &[],
        );
        if let (Msg::CacheLines { lines, .. }, _) = recv_answering_keys(&mut b, "")
            && lines == vec![line.clone()]
        {
            ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ok, "entry not installed");
    assert_eq!(
        read(&broot.join("o").join(&out).join("x-abc.d")),
        read(
            &a.dir
                .join("home/cache/depcache/o")
                .join(&out)
                .join("x-abc.d")
        )
    );
    // A corrupt bundle installs nothing.
    let (base2, out2, line2) = (
        "c".repeat(32),
        "d".repeat(32),
        format!(r#"{{"inputs":[],"env":[],"out":"{}"}}"#, "d".repeat(32)),
    );
    b.send(
        Msg::CachePut {
            id: 8,
            base: base2.clone(),
            line: line2,
            out: out2.clone(),
            last: true,
        },
        b"not a bundle",
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(!broot.join("o").join(&out2).exists());
    assert!(!broot.join("m").join(format!("{base2}.jsonl")).exists());
}

/// A rustc shim on the agent's machine reaches the daemon's cache through
/// the agent's `peer.sock`: queries and fetches are relayed over the link.
#[test]
fn peer_cache_relays_shim_requests_to_the_daemon() {
    use std::os::unix::net::UnixStream;
    let mut a = Agent::start("peer-relay");
    let sock = a.dir.join("home/peer.sock");
    let base = "e".repeat(32);
    let out = "f".repeat(32);
    // Before the key set arrives, queries go to the daemon. Answer the
    // prefetch with our one key.
    //
    // Wait for the socket to accept, not for its file to exist: the file
    // appears at bind(), and a connect between that and listen() is refused
    // (seen as "peer.sock: ConnectionRefused" with the whole suite running).
    let deadline = Instant::now() + Duration::from_secs(10);
    let s = loop {
        match UnixStream::connect(&sock) {
            Ok(s) => break s,
            Err(e) if Instant::now() >= deadline => panic!("peer.sock: {e:?}"),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let mut sw = BufWriter::new(s.try_clone().unwrap());
    let mut sr = BufReader::new(s);
    write_frame(
        &mut sw,
        &Msg::CacheQuery {
            id: 9,
            base: base.clone(),
        },
        &[],
    )
    .unwrap();
    let fwd_id = match recv_answering_keys(&mut a, &base) {
        (Msg::CacheQuery { id, base: b }, _) => {
            assert_eq!(b, base);
            id
        }
        other => panic!("unexpected {other:?}"),
    };
    let info = remote_proto::OutInfo {
        out: out.clone(),
        bytes: 123,
        wall: 2.0,
    };
    a.send(
        Msg::CacheLines {
            id: fwd_id,
            lines: vec!["L".into()],
            outs: vec![info.clone()],
            busy: 0,
            bw: 0.0,
        },
        &[],
    );
    match read_frame(&mut sr).unwrap().unwrap() {
        (
            Msg::CacheLines {
                id: 9, lines, outs, ..
            },
            _,
        ) => {
            assert_eq!(lines, vec!["L".to_string()]);
            assert_eq!(outs, vec![info]);
        }
        other => panic!("unexpected {other:?}"),
    }
    // Fetch: relayed chunk by chunk.
    write_frame(
        &mut sw,
        &Msg::CacheFetch {
            id: 10,
            out: out.clone(),
        },
        &[],
    )
    .unwrap();
    let fwd = match recv_answering_keys(&mut a, &base) {
        (Msg::CacheFetch { id, out: o }, _) => {
            assert_eq!(o, out);
            id
        }
        other => panic!("unexpected {other:?}"),
    };
    a.send(
        Msg::CacheData {
            id: fwd,
            last: false,
            ok: true,
        },
        b"hello ",
    );
    a.send(
        Msg::CacheData {
            id: fwd,
            last: true,
            ok: true,
        },
        b"world",
    );
    let mut got = Vec::new();
    loop {
        match read_frame(&mut sr).unwrap().unwrap() {
            (
                Msg::CacheData {
                    id: 10,
                    last,
                    ok: true,
                },
                p,
            ) => {
                got.extend_from_slice(&p);
                if last {
                    break;
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(got, b"hello world");
    // Once the key set is known, a base the daemon lacks is answered
    // without a round trip.
    write_frame(
        &mut sw,
        &Msg::CacheQuery {
            id: 11,
            base: "a".repeat(32),
        },
        &[],
    )
    .unwrap();
    match read_frame(&mut sr).unwrap().unwrap() {
        (Msg::CacheLines { id: 11, lines, .. }, _) => assert!(lines.is_empty()),
        other => panic!("unexpected {other:?}"),
    }
}

/// Hash-bearing checkpoint list: `size NUL sha256 NUL path NUL`, gzipped.
fn sizes(files: &[(&str, u64)]) -> Vec<u8> {
    use std::io::Write;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    for (path, size) in files {
        let data: &[u8] = match (*path, *size) {
            ("src/lib.rs", 5) => b"three",
            ("src/lib.rs", 3) => b"one",
            ("Cargo.toml", 9) => b"[package]",
            _ => panic!("test needs explicit snapshot bytes"),
        };
        let hash = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256
            .tls13()
            .unwrap()
            .common
            .hash_provider
            .hash(data);
        let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        write!(gz, "{size}\0{hex}\0{path}\0").unwrap();
    }
    gz.finish().unwrap()
}

fn verify(a: &mut Agent, id: u64, token: &str, next: &str, files: &[(&str, u64)]) -> bool {
    a.send(
        Msg::Verify {
            id,
            path: "/w".into(),
            token: token.into(),
            next: next.into(),
        },
        &sizes(files),
    );
    match a.recv().0 {
        Msg::Verified { id: got, ok, .. } if got == id => ok,
        other => panic!("expected Verified, got {other:?}"),
    }
}

fn write(a: &mut Agent, path: &str, data: &[u8]) {
    a.send(
        Msg::Write {
            path: path.into(),
            mode: 0o644,
        },
        data,
    );
}

fn lost(a: &mut Agent, id: u64) -> Vec<String> {
    a.send(Msg::Barrier { id }, &[]);
    match a.recv().0 {
        Msg::BarrierAck { id: got, lost, .. } if got == id => lost,
        other => panic!("expected BarrierAck, got {other:?}"),
    }
}

/// A reconnecting daemon keeps its mirror only on the agent's confirmation,
/// and the previous connection can no longer change it unnoticed.
#[test]
fn checkpoint_survives_a_reconnect_only_while_nothing_else_wrote() {
    let mut old = Agent::start("checkpoint");
    write(&mut old, "/w/src/lib.rs", b"one");
    write(&mut old, "/w/Cargo.toml", b"[package]");
    old.send(
        Msg::Checkpoint {
            path: "/w".into(),
            token: "t1".into(),
        },
        &[],
    );
    // The holder's own later writes keep the checkpoint.
    write(&mut old, "/w/src/lib.rs", b"three");
    assert!(lost(&mut old, 1).is_empty());
    let files = [("src/lib.rs", 5), ("Cargo.toml", 9)];

    // The connection is lost. The next one proves the tree with the token
    // and sizes, and takes the checkpoint over under a new token.
    let mut new = Agent::beside(&old);
    assert!(!verify(&mut new, 2, "wrong", "t2", &files));
    // A failed verify is not left behind as evidence for a later one.
    assert!(!verify(&mut new, 3, "t1", "t2", &files));

    old.send(
        Msg::Checkpoint {
            path: "/w".into(),
            token: "t1".into(),
        },
        &[],
    );
    assert!(lost(&mut old, 4).is_empty());
    assert!(!verify(&mut new, 5, "t1", "t2", &[("src/lib.rs", 3)]));
    old.send(
        Msg::Checkpoint {
            path: "/w".into(),
            token: "t1".into(),
        },
        &[],
    );
    assert!(lost(&mut old, 6).is_empty());
    assert!(verify(&mut new, 7, "t1", "t2", &files));
    // The old token is spent: only the replacement verifies.
    assert!(verify(&mut new, 9, "t2", "t3", &files));
    write(&mut new, "/w/src/lib.rs", b"four");
    assert!(lost(&mut new, 10).is_empty());

    // A frame the old connection applies late changes the tree behind the
    // new connection: it must learn that before anything builds.
    write(&mut old, "/w/src/lib.rs", b"stale");
    assert_eq!(lost(&mut old, 11), ["/w"]);
    assert_eq!(read(&new.at("/w/src/lib.rs")), "stale");
    assert_eq!(lost(&mut new, 12), ["/w"]);
    assert!(lost(&mut new, 13).is_empty(), "reported once");
    let mut third = Agent::beside(&new);
    assert!(!verify(&mut third, 14, "t3", "t4", &[]));

    // A guarded run refuses to start on a displaced mirror.
    new.send(
        Msg::Checkpoint {
            path: "/w".into(),
            token: "t5".into(),
        },
        &[],
    );
    assert!(lost(&mut new, 15).is_empty());
    write(&mut old, "/w/src/lib.rs", b"again");
    assert!(lost(&mut old, 16).is_empty());
    new.send(
        Msg::RunSync {
            id: 17,
            cwd: "/w".into(),
            args: vec!["check".into()],
            env: vec![],
            roots: vec!["/w".into()],
            start: false,
            run_id: format!("checkpoint-{}", std::process::id()),
        },
        &[],
    );
    assert!(matches!(
        new.recv().0,
        Msg::BarrierAck { id: 17, failed, disk_full: false, lost }
            if failed.is_empty() && lost == ["/w"]
    ));
    assert!(matches!(
        new.recv(),
        (Msg::Error { id: 17, msg }, payload)
            if msg == "another connection changed the source mirror, build not started" && payload.is_empty()
    ));

    // A checkpoint is refused while a write under the root is failed.
    std::fs::create_dir_all(new.at("/w/src/blocked.rs")).unwrap();
    write(&mut new, "/w/src/blocked.rs", b"x");
    new.send(
        Msg::Checkpoint {
            path: "/w".into(),
            token: "t6".into(),
        },
        &[],
    );
    assert_eq!(new.barrier(18), ["/w/src/blocked.rs"]);
    assert!(!verify(&mut third, 19, "t6", "t7", &[]));
    // `old` removes the shared scratch directory last.
    drop(third);
    drop(new);
}

#[test]
fn checkpoint_reconnect_rejects_same_size_external_corruption() {
    let mut old = Agent::start("checkpoint-corruption");
    write(&mut old, "/w/src/lib.rs", b"three");
    old.send(
        Msg::Checkpoint {
            path: "/w".into(),
            token: "snapshot".into(),
        },
        &[],
    );
    assert!(lost(&mut old, 1).is_empty());
    // Bypass the agent, preserving both length and the checkpoint token.
    let path = old.at("/w/src/lib.rs");
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::fs::write(&path, b"WRONG").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let mut new = Agent::beside(&old);
    assert!(!verify(
        &mut new,
        2,
        "snapshot",
        "next",
        &[("src/lib.rs", 5)]
    ));
    assert!(!old.at("/w/.justrust/mirror-token").exists());
    drop(new);
}
