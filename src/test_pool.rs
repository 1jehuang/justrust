//! Test binaries in parallel, likely failures first.
//!
//! `cargo test` runs its test binaries one after another and waits for each.
//! A workspace with eleven binaries (Jcode Desktop) spends ~5 s per run on
//! small binaries queued behind each other, `jcode -p jcode-sdk` 10-12 s
//! (FINDINGS section 28).
//!
//! In agent mode the recorder starts a pool on a unix socket in the run
//! directory, and the test runner (`justrust __test-runner --pool=<sock>`)
//! hands a libtest binary to it instead of running it: it sends the program,
//! arguments, working directory and environment, gets an ack, and exits 0 so
//! cargo moves on to the next binary at once. The pool runs up to
//! `JUSTRUST_TEST_JOBS` binaries at a time (binaries that failed last time
//! first, then the longest by recorded wall), captures each one's output,
//! and prints it as one contiguous block when that binary finishes, so
//! failures show up as soon as they are known rather than after every
//! earlier binary. The recorder waits for the pool before it exits and turns
//! any failed binary into a failing exit code.
//!
//! Within a binary, with recorded history, the selected tests run as up to
//! six processes side by side: tests that failed last time plus tests in
//! modules whose files changed since the binary last ran (what the agent
//! is waiting on, reported as soon as they finish), each test whose
//! recorded time alone would set the binary's wall time, and the rest. If
//! none of those splits applies, the pool can instead start one or two
//! historically long tests that would queue behind earlier waves. All
//! use exact names from the binary's own `--list` with the user's filters
//! applied, so together they run exactly the requested tests; libtest's
//! "filtered out" counts are adjusted to match one plain run.
//!
//! Faithfulness: failures observed while other test processes ran are
//! checked again under the shared gate, selectively for cheap failure sets
//! or as the original group for expensive ones. Repeated failures retain
//! their original diagnostics. If failures disappear (or the process crashed),
//! the process is checked again alone
//! and that result is reported, with a note. Anything unexpected (unknown
//! libtest flags, `--nocapture`, one test thread, doc tests, benchmarks, no
//! socket) runs the binary the way cargo would. `JUSTRUST_TEST_PARALLEL=0`
//! turns the pool off, `JUSTRUST_TEST_SPLIT=0` only the per-binary split.

use crate::paths;
use crate::sys::net::{UnixListener, UnixStream};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

mod queue;
mod selection;
use selection::Selection;

const SOCK: &str = "tests.sock";
/// Prefix of the runner argument that names the pool socket.
pub const POOL_ARG: &str = "--pool=";
/// `--pool=env`: the socket path is in this variable.
pub const POOL_FROM_ENV: &str = "env";
pub const POOL_ENV: &str = "JUSTRUST_TEST_POOL";

/// Where the pool prints and records a line (implemented by the recorder).
pub trait Sink: Send + Sync {
    /// Print and record lines as one uninterrupted block. `stream` is "o"
    /// (stdout) or "e" (stderr).
    fn emit_block(&self, lines: &[(f64, &'static str, Vec<u8>)]);
}

/// Whether to run test binaries through the pool for this run.
pub fn enabled(agent: bool) -> bool {
    match std::env::var("JUSTRUST_TEST_PARALLEL").as_deref() {
        Ok("0") | Ok("off") | Ok("false") => false,
        Ok("1") | Ok("on") | Ok("true") => true,
        _ => agent,
    }
}

/// Binaries side by side: a quarter of the cores. Cargo hands binaries over
/// in its own order within a few milliseconds, so one that arrives with the
/// cap reached waits for a whole earlier binary, whatever its priority: on
/// 96 cores a cap of 8 held the binary that set the suite's wall time back
/// by up to 4.5 s (0.7 s per 23-binary run on average).
fn default_jobs(ncpu: usize) -> usize {
    (ncpu / 4).clamp(2, 24)
}

fn max_jobs() -> usize {
    std::env::var("JUSTRUST_TEST_JOBS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n >= 1)
        .unwrap_or_else(|| default_jobs(crate::procfs::ncpu()))
}

/// One binary handed over by the runner.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Request {
    pub bin: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
}

// ------------------------------------------------------------------ runner

/// Whether the user's libtest arguments allow running the binary in the
/// pool: plain runs only, never when output is wanted live or tests must not
/// overlap.
pub fn poolable_args(user: &[String]) -> bool {
    let env_set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if env_set("RUST_TEST_NOCAPTURE") || std::env::var("RUST_TEST_THREADS").as_deref() == Ok("1") {
        return false;
    }
    let mut prev_threads = false;
    for a in user {
        if prev_threads && a == "1" {
            return false;
        }
        prev_threads = a == "--test-threads";
        if matches!(
            a.as_str(),
            "--nocapture"
                | "--no-capture"
                | "--test-threads=1"
                | "--list"
                | "--bench"
                | "-h"
                | "--help"
        ) || a.starts_with("--format")
            || a.starts_with("--logfile")
        {
            return false;
        }
    }
    true
}

/// Hand `bin args` to the pool at `sock`. True when the pool took it (the
/// caller then exits 0), false to run it here.
pub fn submit(sock: &Path, bin: &str, args: &[String]) -> bool {
    let Ok(cwd) = std::env::current_dir() else {
        return false;
    };
    let mut env = Vec::new();
    for (k, v) in std::env::vars_os() {
        match (k.into_string(), v.into_string()) {
            (Ok(k), Ok(v)) => env.push((k, v)),
            _ => return false,
        }
    }
    let req = Request {
        bin: bin.to_owned(),
        args: args.to_vec(),
        cwd: cwd.to_string_lossy().into_owned(),
        env,
    };
    let Ok(mut s) = UnixStream::connect(sock) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(mut line) = serde_json::to_string(&req) else {
        return false;
    };
    line.push('\n');
    if s.write_all(line.as_bytes()).is_err() {
        return false;
    }
    let mut ack = String::new();
    BufReader::new(s).read_line(&mut ack).is_ok() && ack.trim() == "ok"
}

// ------------------------------------------------------------------ pool

struct Job {
    id: usize,
    req: Request,
    stem: String,
    priority: (bool, f64),
    arrived: usize,
}

#[derive(Default)]
struct State {
    queue: Vec<Job>,
    running: HashSet<usize>,
    overlapped: HashSet<usize>,
    next_id: usize,
    results: Vec<Finished>,
    process_spans: Vec<(f64, f64)>,
    cpu_secs: f64,
    /// Fail-fast tripped: a binary failed, so queued and later binaries are
    /// not run (cargo's default stops at the first failing binary).
    stopped: bool,
    skipped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct TestOutcome {
    name: String,
    passed: bool,
    secs: Option<f64>,
}

struct Finished {
    bin: String,
    stem: String,
    exit: i32,
    start: f64,
    end: f64,
    lines: Vec<(f64, &'static str, Vec<u8>)>,
    /// Every `test x ... ok|FAILED [<1.2s>]` line.
    outcomes: Vec<TestOutcome>,
    /// Tests this process left out only because justrust split the binary:
    /// subtracted from libtest's "filtered out" so totals match one run.
    hide_filtered: Option<u64>,
}

/// One process of a binary: its libtest args.
struct Group {
    args: Vec<String>,
    hide_filtered: Option<u64>,
}

struct Inner {
    state: Mutex<State>,
    cv: Condvar,
    sink: Arc<dyn Sink>,
    me: String,
    jobs: usize,
    history: Mutex<History>,
    gate: Gate,
    fail_fast: bool,
}

pub struct Pool {
    sock: PathBuf,
    inner: Arc<Inner>,
    accept: Option<std::thread::JoinHandle<()>>,
}

/// Result of the whole pool, for the recorder.
pub struct Outcome {
    pub any_failed: bool,
    pub cpu_secs: f64,
    pub process_spans: Vec<(f64, f64)>,
}

static LIVE_PIDS: Mutex<Vec<i32>> = Mutex::new(Vec::new());
static CANCEL_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub(crate) fn cancellation_signal() -> i32 {
    CANCEL_SIGNAL.load(std::sync::atomic::Ordering::SeqCst)
}

/// The same pids, readable from a signal handler (no lock). macOS has no
/// `PR_SET_PDEATHSIG`: the recorder forwards a SIGTERM it gets to these.
/// A full table only means an extra process is not signalled.
static SIGNAL_PIDS: [std::sync::atomic::AtomicI32; 64] =
    [const { std::sync::atomic::AtomicI32::new(0) }; 64];

fn track_signal_pid(pid: i32, add: bool) {
    use std::sync::atomic::Ordering;
    let (from, to) = if add { (0, pid) } else { (pid, 0) };
    for slot in &SIGNAL_PIDS {
        if slot
            .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

/// Send `sig` to every test process the pool is running. Async-signal-safe.
#[cfg(unix)]
pub fn signal_live(sig: libc::c_int) {
    CANCEL_SIGNAL.store(sig, std::sync::atomic::Ordering::SeqCst);
    for slot in &SIGNAL_PIDS {
        let pid = slot.load(std::sync::atomic::Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: kill is async-signal-safe.
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }
}

/// Test processes the pool is running, for the recorder's sampler (they are
/// children of the recorder, not of cargo).
pub fn live_pids() -> Vec<i32> {
    LIVE_PIDS.lock().map(|v| v.clone()).unwrap_or_default()
}

impl Pool {
    /// Listen in `run_dir`. `None` when the socket cannot be made (fail open:
    /// binaries then run under cargo as usual).
    pub fn start(
        run_dir: &Path,
        cwd: &Path,
        me: &Path,
        sink: Arc<dyn Sink>,
        fail_fast: bool,
    ) -> Option<Pool> {
        let sock = run_dir.join(SOCK);
        // sockaddr_un holds 108 bytes.
        if sock.as_os_str().len() >= 100 {
            return None;
        }
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).ok()?;
        let inner = Arc::new(Inner {
            state: Mutex::default(),
            cv: Condvar::new(),
            sink,
            me: me.to_string_lossy().into_owned(),
            jobs: max_jobs(),
            history: Mutex::new(History::load(cwd)),
            gate: Gate::default(),
            fail_fast,
        });
        let acc = inner.clone();
        let accept = std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                // An empty connection from `finish` stops the loop.
                if !accept_one(&acc, conn) {
                    break;
                }
            }
        });
        Some(Pool {
            sock,
            inner,
            accept: Some(accept),
        })
    }

    /// The runner argument that points at this pool: a constant, with the
    /// socket in [`POOL_ENV`], so cargo's argv is the same every run (a
    /// jr-cargo daemon keys its parked state on argv).
    pub fn runner_arg(&self) -> String {
        format!("{POOL_ARG}{POOL_FROM_ENV}")
    }

    /// The socket, for [`POOL_ENV`].
    pub fn sock(&self) -> &Path {
        &self.sock
    }

    /// After cargo exited: stop accepting, wait for every binary, confirm
    /// failures that may come from running in parallel, save history.
    pub fn finish(mut self) -> Outcome {
        // Wake the accept loop with an empty connection.
        let _ = UnixStream::connect(&self.sock);
        if let Some(a) = self.accept.take() {
            let _ = a.join();
        }
        let _ = std::fs::remove_file(&self.sock);
        let inner = &self.inner;
        let mut st = inner.state.lock().unwrap();
        while !st.queue.is_empty() || !st.running.is_empty() {
            st = inner.cv.wait(st).unwrap();
        }
        let any_failed = st.results.iter().any(|r| r.exit != 0);
        if !st.skipped.is_empty() {
            let msg = format!(
                "justrust: not run after the first failing test binary (cargo's fail-fast; --no-fail-fast runs them all): {}",
                st.skipped.join(", ")
            );
            inner
                .sink
                .emit_block(&[(paths::now(), "e", msg.into_bytes())]);
        }
        let mut h = inner.history.lock().unwrap();
        h.update(&st.results);
        h.save();
        Outcome {
            any_failed,
            cpu_secs: st.cpu_secs,
            process_spans: std::mem::take(&mut st.process_spans),
        }
    }
}

fn accept_one(inner: &Arc<Inner>, mut conn: UnixStream) -> bool {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let mut line = String::new();
    let Ok(n) = BufReader::new(&conn).read_line(&mut line) else {
        return true;
    };
    if n == 0 {
        return false;
    }
    let Ok(req) = serde_json::from_str::<Request>(&line) else {
        let _ = conn.write_all(b"no\n");
        return true;
    };
    let stem = stem_of(&req.bin);
    let priority = inner.history.lock().unwrap().priority(&stem);
    {
        let mut st = inner.state.lock().unwrap();
        if st.stopped {
            st.skipped.push(stem);
            drop(st);
            let _ = conn.write_all(b"ok\n");
            return true;
        }
        let id = st.next_id;
        st.next_id += 1;
        st.queue.push(Job {
            id,
            req,
            stem,
            priority,
            arrived: id,
        });
    }
    // Ack only once queued, so `finish` cannot miss the job.
    let _ = conn.write_all(b"ok\n");
    dispatch(inner);
    true
}

/// Start queued jobs while there is room: failed last time first, then the
/// longest recorded wall, then arrival order.
fn dispatch(inner: &Arc<Inner>) {
    let mut st = inner.state.lock().unwrap();
    while st.running.len() < inner.jobs && !st.queue.is_empty() {
        let best = (0..st.queue.len())
            .max_by(|&a, &b| {
                let (ja, jb) = (&st.queue[a], &st.queue[b]);
                ja.priority
                    .0
                    .cmp(&jb.priority.0)
                    .then(ja.priority.1.total_cmp(&jb.priority.1))
                    .then(jb.arrived.cmp(&ja.arrived))
            })
            .unwrap();
        let job = st.queue.remove(best);
        if !st.running.is_empty() {
            let running: Vec<usize> = st.running.iter().copied().collect();
            st.overlapped.extend(running);
            st.overlapped.insert(job.id);
        }
        st.running.insert(job.id);
        let inner = inner.clone();
        std::thread::spawn(move || run_job(&inner, job));
    }
}

fn run_job(inner: &Arc<Inner>, job: Job) {
    let groups = (cancellation_signal() == 0)
        .then(|| plan(inner, &job))
        .flatten()
        .unwrap_or_else(|| {
            vec![Group {
                args: job.req.args.clone(),
                hide_filtered: None,
            }]
        });
    if groups.len() > 1 {
        // Processes of one binary overlap each other.
        inner.state.lock().unwrap().overlapped.insert(job.id);
    }
    std::thread::scope(|s| {
        for g in &groups {
            let (inner, job) = (&**inner, &job);
            s.spawn(move || {
                let mut fin = {
                    let _shared = inner.gate.shared();
                    execute(inner, &job.req, &g.args, &job.stem)
                };
                fin.hide_filtered = g.hide_filtered;
                let overlapped = inner.state.lock().unwrap().overlapped.contains(&job.id);
                if should_confirm(fin.exit, overlapped, cancellation_signal()) {
                    // It ran next to other test processes: confirm alone.
                    fin = confirm_alone(inner, &job.req, &job.stem, &g.args, fin);
                }
                report(inner, &mut fin);
                let mut st = inner.state.lock().unwrap();
                if fin.exit != 0 && inner.fail_fast {
                    st.stopped = true;
                    let queued: Vec<String> = st.queue.drain(..).map(|j| j.stem).collect();
                    st.skipped.extend(queued);
                }
                st.results.push(fin);
            });
        }
    });
    inner.state.lock().unwrap().running.remove(&job.id);
    dispatch(inner);
    inner.cv.notify_all();
}

/// Run one process of a test binary, capturing its output with timestamps.
fn execute(inner: &Inner, req: &Request, args: &[String], stem: &str) -> Finished {
    let start = paths::now();
    if let sig @ 1.. = cancellation_signal() {
        return Finished {
            bin: req.bin.clone(),
            stem: stem.to_owned(),
            exit: 128 + sig,
            start,
            end: start,
            lines: vec![(
                start,
                "e",
                format!("justrust: {stem}: not started after cancellation (signal {sig})")
                    .into_bytes(),
            )],
            outcomes: Vec::new(),
            hide_filtered: None,
        };
    }
    let mut cmd = Command::new(&req.bin);
    cmd.args(args)
        .current_dir(&req.cwd)
        .env_clear()
        .envs(req.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: prctl is async-signal-safe. The test process dies with the
    // recorder (Ctrl-C, a killed agent) instead of running on unseen.
    // Elsewhere the recorder forwards its signals (`signal_live`).
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("justrust: failed to run {}: {e}", req.bin);
            return Finished {
                bin: req.bin.clone(),
                stem: stem.to_owned(),
                exit: 127,
                start,
                end: paths::now(),
                lines: vec![(start, "e", msg.into_bytes())],
                outcomes: Vec::new(),
                hide_filtered: None,
            };
        }
    };
    let spawned = paths::now();
    let job = crate::sys::Job::for_child(&child);
    let pid = child.id() as i32;
    LIVE_PIDS.lock().unwrap().push(pid);
    track_signal_pid(pid, true);
    // Close the race between the cancellation check and publishing this PID.
    #[cfg(unix)]
    if let sig @ 1.. = cancellation_signal() {
        // SAFETY: this is our still-owned child, not yet reaped.
        unsafe {
            libc::kill(pid, sig);
        }
    }
    inner.sink.emit_block(&[(
        start,
        "e",
        format!("justrust: test process started: {stem} (pid {pid})").into_bytes(),
    )]);
    let exited = Arc::new(AtomicBool::new(false));
    let label = format!("{stem} (pid {pid})");
    let to = read_output(
        child.stdout.take().unwrap(),
        "o",
        &exited,
        &inner.sink,
        &label,
    );
    let te = read_output(
        child.stderr.take().unwrap(),
        "e",
        &exited,
        &inner.sink,
        &label,
    );
    let u = crate::sys::wait_usage(&mut child, job.as_ref());
    let reaped = paths::now();
    exited.store(true, Ordering::Release);
    let (exit, cpu) = (u.code, u.user + u.sys);
    let (mut lines, out_held) = to.join().unwrap_or_default();
    let (err_lines, err_held) = te.join().unwrap_or_default();
    lines.extend(err_lines);
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    if out_held || err_held {
        lines.push((
            paths::now(),
            "e",
            format!(
                "justrust: {stem}: exited with a process it started still holding its output open; not waiting for that process"
            )
            .into_bytes(),
        ));
    }
    LIVE_PIDS.lock().unwrap().retain(|&p| p != pid);
    track_signal_pid(pid, false);
    {
        let mut state = inner.state.lock().unwrap();
        state.cpu_secs += cpu;
        state.process_spans.push((spawned, reaped));
    }
    let outcomes = lines
        .iter()
        .filter(|(_, stream, _)| *stream == "o")
        .filter_map(|(_, _, l)| test_outcome(&String::from_utf8_lossy(l)))
        .collect();
    Finished {
        bin: req.bin.clone(),
        stem: stem.to_owned(),
        exit,
        start,
        end: paths::now(),
        lines,
        outcomes,
        hide_filtered: None,
    }
}

type OutputLines = Vec<(f64, &'static str, Vec<u8>)>;

/// Scan only the newly arrived bytes. Splitting the entire remaining buffer
/// off after each newline copied whole suffixes and kept their capacities in
/// the saved lines. A long line with no newline was rescanned on every read.
fn complete_lines(chunk: &[u8], partial: &mut Vec<u8>, mut emit: impl FnMut(Vec<u8>)) {
    let mut start = 0;
    for end in memchr::memchr_iter(b'\n', chunk) {
        let bytes = &chunk[start..end];
        if partial.is_empty() {
            emit(bytes.to_vec());
        } else {
            partial.extend_from_slice(bytes);
            emit(std::mem::take(partial));
        }
        start = end + 1;
    }
    partial.extend_from_slice(&chunk[start..]);
}

/// Read one output stream (`s`: "o" or "e") of a test process on a thread:
/// its lines, and whether the stream was still open when reading stopped.
///
/// Reading stops at end-of-file, or once the process has exited (`exited`)
/// and everything it wrote has been read. The second case is a process the
/// tests started (a daemon, a `sleep`) that outlives the test binary with
/// the pipe inherited: a test binary that aborted left a `sleep 30` behind
/// and was reported 30 seconds late, twice with its confirmation run. Cargo
/// does not wait for such a process either; the test binary writes straight
/// to cargo's own output there.
fn read_output<R: crate::sys::OutputPipe>(
    mut r: R,
    s: &'static str,
    exited: &Arc<AtomicBool>,
    sink: &Arc<dyn Sink>,
    label: &str,
) -> std::thread::JoinHandle<(OutputLines, bool)> {
    let (exited, sink, label) = (exited.clone(), sink.clone(), label.to_owned());
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut partial = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut held = false;
        loop {
            if !r.more(&exited) {
                held = true;
                break;
            }
            let n = match r.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let now = paths::now();
            complete_lines(&chunk[..n], &mut partial, |line| {
                if long_running_warning(&line) {
                    // These are diagnostics, not outcomes. Send them while the
                    // child is alive, including during confirmation retries.
                    // Do not replay them in the final authoritative block.
                    let mut diagnostic = format!("justrust: {label}: ").into_bytes();
                    diagnostic.extend_from_slice(&line);
                    sink.emit_block(&[(now, "e", diagnostic)]);
                } else {
                    out.push((now, s, line));
                }
            });
        }
        // Output that ends without a newline, such as libtest's `test x ... `
        // before the test that killed the process.
        if !partial.is_empty() {
            out.push((paths::now(), s, partial));
        }
        (out, held)
    })
}

/// Only libtest's standalone timeout warning is safe to publish before
/// confirmation. In particular, never expose a provisional FAILED outcome.
fn long_running_warning(line: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(line) else {
        return false;
    };
    let Some(rest) = text.trim_end_matches('\r').strip_prefix("test ") else {
        return false;
    };
    let Some((name, seconds)) = rest.rsplit_once(" has been running for over ") else {
        return false;
    };
    !name.is_empty()
        && seconds
            .strip_suffix(" seconds")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Print one finished process as a block: a `Running` header (the summary
/// attributes the lines below it to the binary), its output, and for a
/// failure the error line cargo would have printed.
fn report(inner: &Inner, f: &mut Finished) {
    let header = format!(
        "     Running `{} {} {}`",
        inner.me,
        crate::test_runner::SUBCOMMAND,
        f.bin
    );
    // History needs only outcomes and times. The recorder owns the output
    // after this block, even when the pool has many more binaries to run.
    let mut block = std::mem::take(&mut f.lines);
    if let Some(n) = f.hide_filtered {
        for (_, _, line) in &mut block {
            adjust_filtered(line, n);
        }
    }
    block.insert(0, (f.start, "e", header.into_bytes()));
    if f.exit != 0 {
        let msg = format!(
            "error: test failed: {} exited with code {} (justrust ran test binaries in parallel; JUSTRUST_TEST_PARALLEL=0 runs them one at a time)",
            f.stem, f.exit
        );
        block.push((f.end, "e", msg.into_bytes()));
    }
    inner.sink.emit_block(&block);
}

/// Subtract `n` from the "N filtered out" count of a `test result:` line.
fn adjust_filtered(line: &mut Vec<u8>, n: u64) {
    let text = String::from_utf8_lossy(line);
    if !text.trim_start().starts_with("test result: ") {
        return;
    }
    let Some(end) = text.find(" filtered out") else {
        return;
    };
    let start = text[..end].rfind(' ').map_or(0, |i| i + 1);
    let Ok(v) = text[start..end].parse::<u64>() else {
        return;
    };
    *line = format!("{}{}{}", &text[..start], v.saturating_sub(n), &text[end..]).into_bytes();
}

/// Prefer selective serial retries only for a small, inexpensive failure set.
/// With many failures, serializing their execution can cost much more than
/// replaying the original group with its normal libtest thread count.
fn selective_retry_is_cheap(first: &Finished) -> bool {
    let failed: Vec<_> = first.outcomes.iter().filter(|o| !o.passed).collect();
    failed.len() <= 8
        && failed.iter().filter_map(|o| o.secs).sum::<f64>()
            <= (first.end - first.start).max(0.0) * 2.0
}

fn should_confirm(exit: i32, overlapped: bool, cancelled: i32) -> bool {
    exit != 0 && overlapped && cancelled == 0
}

/// A process failed while other test processes ran. Rerun its failed
/// tests by exact name, one at a time (some tests fail only next to another
/// test of the same process): if every one fails again, the first result
/// stands and is reported at once. If some pass, they are rerun once more
/// with no other test process running; the ones that still pass are
/// reported as failing only in parallel, the rest as failures. A
/// process that died without naming a failed test (a crash) is run again
/// whole and alone. Groups with many or expensive failures first replay
/// together under the shared gate, then alone only if a failure disappears: serial
/// confirmation of 120 failures added 84s to a 15s rewrite test group.
/// Small failure sets remain selective: rerunning a 2,500-test binary to
/// settle three flaky names doubled `test -p jcode-tui --lib` (FINDINGS 41).
fn confirm_alone(
    inner: &Inner,
    req: &Request,
    stem: &str,
    args: &[String],
    first: Finished,
) -> Finished {
    if !should_confirm(first.exit, true, cancellation_signal()) {
        return first;
    }
    let failed_owned: Vec<String> = failed_names(&first)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let failed: Vec<&str> = failed_owned.iter().map(String::as_str).collect();
    let rerun = |names: &[&str], exclusive: bool| -> Option<HashSet<String>> {
        let mut again = Selection::parse(args)?.base;
        again.push("--exact".into());
        if !again.iter().any(|a| a.starts_with("--test-threads")) {
            again.push("--test-threads=1".into());
        }
        again.extend(names.iter().map(|s| s.to_string()));
        let _g = if exclusive {
            inner.gate.exclusive()
        } else {
            inner.gate.shared()
        };
        let r = execute(inner, req, &again, stem);
        if cancellation_signal() != 0 {
            return None;
        }
        confirmed_failures(&r, names)
    };
    // A process that died mid-run (abort, signal) left tests without an
    // outcome. Its named failures do not account for them, so settling the
    // names alone would report tests that never finished as passed.
    let selective = selective_retry_is_cheap(&first) && ran_to_end(&first);
    if !failed.is_empty() && selective {
        if !complete_group(&first, args, None) {
            return first;
        }
        // Quick check, next to whatever else runs: a real failure does not
        // wait for the pool to drain.
        if let Some(still) = rerun(&failed, false) {
            let passed: Vec<&str> = failed
                .iter()
                .copied()
                .filter(|f| !still.contains(*f))
                .collect();
            if passed.is_empty() {
                return first;
            }
            // Settle only the ones that passed, alone.
            if let Some(again) = rerun(&passed, true) {
                let flaky: Vec<&str> = passed
                    .iter()
                    .copied()
                    .filter(|f| !again.contains(*f))
                    .collect();
                let mut out = first;
                if !flaky.is_empty() {
                    out = drop_failures(out, &flaky);
                    out.lines.push((
                        paths::now(),
                        "e",
                        format!(
                            "justrust: {stem}: {} failed while other test processes ran in parallel and passed when rerun alone by name; not counted as failures",
                            flaky.join(", ")
                        )
                        .into_bytes(),
                    ));
                }
                return out;
            }
        }
        // A missing result, including a confirmation that crashed or ran zero
        // tests, is not a pass. Keep the original failure without retrying.
        return first;
    }
    if !failed.is_empty() && !selective {
        // A large failure set is not evidence of interference. First replay
        // the original group under the shared gate, retaining its libtest
        // parallelism and filters. Only failures that disappear need an
        // exclusive confirmation. Going straight to the exclusive gate made
        // hundreds of deterministic compiler failures serialize the pool.
        let repeated = {
            let _shared = inner.gate.shared();
            execute(inner, req, args, stem)
        };
        if cancellation_signal() != 0 {
            return first;
        }
        let still_failed: HashSet<&str> = failed_names(&repeated).into_iter().collect();
        if failed.iter().all(|name| still_failed.contains(name)) {
            return first;
        }
        let note = format!(
            "justrust: {stem}: confirming {} failures by replaying the original test group alone instead of retrying each test serially",
            failed.len()
        );
        inner
            .sink
            .emit_block(&[(paths::now(), "e", note.into_bytes())]);
    }
    if cancellation_signal() != 0 {
        return first;
    }
    let _alone = inner.gate.exclusive();
    let mut alone = execute(inner, req, args, stem);
    alone.hide_filtered = first.hide_filtered;
    if alone.exit == 0 && !complete_group(&alone, args, Some(&first)) {
        return first;
    }
    let alone_passed: HashSet<&str> = alone
        .outcomes
        .iter()
        .filter(|o| o.passed)
        .map(|o| o.name.as_str())
        .collect();
    let flaky: Vec<&str> = failed
        .iter()
        .copied()
        .filter(|f| alone_passed.contains(f))
        .collect();
    if alone.exit == 0 || !flaky.is_empty() {
        let what = if failed.is_empty() {
            format!("exited with code {}", first.exit)
        } else {
            format!("failed ({})", flaky.join(", "))
        };
        let note = format!(
            "justrust: {stem} {what} while other test processes ran in parallel, and passed when run alone; reporting the run alone"
        );
        alone.lines.push((paths::now(), "e", note.into_bytes()));
    }
    alone
}

fn failed_names(f: &Finished) -> Vec<&str> {
    f.outcomes
        .iter()
        .filter(|o| !o.passed)
        .map(|o| o.name.as_str())
        .collect()
}

/// Only an unambiguous, complete libtest result can overturn a failure. A
/// crash, spawn error or nested harness can otherwise look like an empty set
/// of failing names. The process status and authoritative counts must agree.
fn result_counts(f: &Finished) -> Option<(usize, usize, usize)> {
    let mut results = f.lines.iter().filter_map(|(_, stream, line)| {
        if *stream != "o" {
            return None;
        }
        std::str::from_utf8(line)
            .ok()?
            .trim()
            .strip_prefix("test result: ")
    });
    let status = match f.exit {
        0 => "ok. ",
        101 => "FAILED. ",
        _ => return None,
    };
    let mut parts = results.next()?.strip_prefix(status)?.split("; ");
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let count = |part: &str, label: &str| {
        let n = part.strip_suffix(label)?;
        digits(n).then_some(())?;
        n.parse::<usize>().ok()
    };
    let passed = count(parts.next()?, " passed")?;
    let failed = count(parts.next()?, " failed")?;
    let ignored = count(parts.next()?, " ignored")?;
    if parts.next()? != "0 measured" || (failed == 0) != (f.exit == 0) {
        return None;
    }
    count(parts.next()?, " filtered out")?;
    let elapsed = parts
        .next()?
        .strip_prefix("finished in ")?
        .strip_suffix('s')?;
    let valid_time = match elapsed.split_once('.') {
        Some((seconds, fraction)) => digits(seconds) && digits(fraction),
        None => digits(elapsed),
    };
    (valid_time && parts.next().is_none() && results.next().is_none())
        .then_some((passed, failed, ignored))
}

struct GroupNames<'a> {
    ran: HashSet<&'a str>,
    ignored: HashSet<&'a str>,
}

/// Even a process that crashed before its first outcome can have announced
/// the group size or printed the name of the test it was about to run.
fn observed_names(f: &Finished, total: usize) -> Option<GroupNames<'_>> {
    let mut ran: HashSet<_> = f.outcomes.iter().map(|o| o.name.as_str()).collect();
    if ran.len() != f.outcomes.len() || ran.contains("") {
        return None;
    }
    let mut ignored = HashSet::new();
    for (_, stream, line) in &f.lines {
        if *stream != "o" {
            continue;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("running ")
            && let Some(n) = rest
                .strip_suffix(" tests")
                .or_else(|| rest.strip_suffix(" test"))
            && n.parse::<usize>() != Ok(total)
        {
            return None;
        }
        let Some((name, status)) = line
            .strip_prefix("test ")
            .and_then(|s| s.split_once(" ... "))
        else {
            continue;
        };
        if status == "ignored" || status.starts_with("ignored, ") {
            if name.is_empty() || ran.contains(name) || !ignored.insert(name) {
                return None;
            }
        } else if status.is_empty() && (!ran.insert(name) || ignored.contains(name)) {
            return None;
        }
    }
    Some(GroupNames { ran, ignored })
}

/// Ignored tests count toward the group size but cannot stand in for an
/// executed test or establish a successful run by themselves.
fn complete_names(f: &Finished) -> Option<GroupNames<'_>> {
    let (passed, failed, ignored) = result_counts(f)?;
    if f.outcomes.is_empty()
        || passed.checked_add(failed) != Some(f.outcomes.len())
        || f.outcomes.iter().filter(|o| !o.passed).count() != failed
    {
        return None;
    }
    let total = f.outcomes.len().checked_add(ignored)?;
    let names = observed_names(f, total)?;
    (names.ran.len() == f.outcomes.len() && names.ignored.len() == ignored).then_some(names)
}

fn complete_group(f: &Finished, args: &[String], replay_of: Option<&Finished>) -> bool {
    let Some(names) = complete_names(f) else {
        return false;
    };
    let total = names.ran.len() + names.ignored.len();
    if let Some(first) = replay_of {
        let Some(original) = observed_names(first, total) else {
            return false;
        };
        if !original.ran.is_subset(&names.ran) || !original.ignored.is_subset(&names.ignored) {
            return false;
        }
        if ran_to_end(first)
            && result_counts(first).is_none_or(|(p, n, i)| {
                p.checked_add(n) != Some(names.ran.len()) || i != names.ignored.len()
            })
        {
            return false;
        }
    }
    // Pool-created groups always end in --exact followed by every selected
    // name. Check those directly to avoid quadratic scans of large groups.
    if f.hide_filtered.is_some() {
        let Some(index) = args.iter().position(|a| a == "--exact") else {
            return false;
        };
        let expected: HashSet<_> = args[index + 1..].iter().map(String::as_str).collect();
        return expected.len() == total
            && args.len() - index - 1 == total
            && names.ran.is_subset(&expected)
            && names.ignored.is_subset(&expected);
    }
    let Some(selection) = Selection::parse(args) else {
        return false;
    };
    selection.exact_count().is_none_or(|n| n == 0 || n == total)
        && names
            .ran
            .iter()
            .chain(&names.ignored)
            .all(|name| selection.matches(name))
}

fn confirmed_failures(f: &Finished, names: &[&str]) -> Option<HashSet<String>> {
    let mut confirmed = complete_names(f)?;
    if !confirmed.ignored.is_empty()
        || confirmed.ran.len() != names.len()
        || !names.iter().all(|name| confirmed.ran.remove(*name))
    {
        return None;
    }
    Some(failed_names(f).into_iter().map(str::to_owned).collect())
}

/// libtest printed its `test result:` line, so every test it ran has an
/// outcome. Without it the process died first (a panic that could not
/// unwind, a signal, `process::exit` in a test).
fn ran_to_end(f: &Finished) -> bool {
    f.lines.iter().any(|(_, _, l)| {
        String::from_utf8_lossy(l)
            .trim_start()
            .starts_with("test result: ")
    })
}

/// `f` with the tests in `flaky` counted as passed: their outcome, their
/// `test x ... FAILED` line, and the `test result:` counts. The process
/// exits 0 when nothing else failed and it ran to the end. Their failure
/// output stays (it is the evidence), with the note the caller adds.
fn drop_failures(mut f: Finished, flaky: &[&str]) -> Finished {
    let flaky: HashSet<String> = flaky.iter().map(|s| s.to_string()).collect();
    for o in &mut f.outcomes {
        if flaky.contains(&o.name) {
            o.passed = true;
        }
    }
    let n = flaky.len() as u64;
    for (_, _, l) in &mut f.lines {
        let text = String::from_utf8_lossy(l).into_owned();
        if let Some((name, rest)) = text
            .strip_prefix("test ")
            .and_then(|r| r.rsplit_once(" ... "))
            && flaky.contains(name)
            && rest.starts_with("FAILED")
        {
            *l = format!("test {name} ... ok{}", &rest["FAILED".len()..]).into_bytes();
        } else if text.trim_start().starts_with("test result: ") {
            *l = adjust_result(&text, n).into_bytes();
        }
    }
    if failed_names(&f).is_empty() && ran_to_end(&f) {
        f.exit = 0;
    }
    f
}

/// A `test result:` line with `n` failures moved to passed.
fn adjust_result(text: &str, n: u64) -> String {
    let num = |key: &str| -> Option<(usize, usize, u64)> {
        let end = text.find(key)?;
        let start = text[..end].rfind(' ').map_or(0, |i| i + 1);
        Some((start, end, text[start..end].parse().ok()?))
    };
    let (Some((ps, pe, p)), Some((fs, fe, fl))) = (num(" passed"), num(" failed")) else {
        return text.to_owned();
    };
    let fl2 = fl.saturating_sub(n);
    let p2 = p + (fl - fl2);
    let mut out = format!(
        "{}{}{}{}{}",
        &text[..ps],
        p2,
        &text[pe..fs],
        fl2,
        &text[fe..]
    );
    if fl2 == 0 {
        out = out.replacen("test result: FAILED.", "test result: ok.", 1);
    }
    out
}

/// Lets test processes run together (shared) or one alone (exclusive). A
/// waiting exclusive holder keeps new shared holders out.
#[derive(Default)]
struct Gate {
    state: Mutex<(usize, usize, bool)>,
    cv: Condvar,
}

struct GateGuard<'a> {
    gate: &'a Gate,
    exclusive: bool,
}

impl Gate {
    fn shared(&self) -> GateGuard<'_> {
        let mut st = self.state.lock().unwrap();
        // (active shared, waiting exclusive, exclusive held)
        while st.1 > 0 || st.2 {
            st = self.cv.wait(st).unwrap();
        }
        st.0 += 1;
        GateGuard {
            gate: self,
            exclusive: false,
        }
    }

    fn exclusive(&self) -> GateGuard<'_> {
        let mut st = self.state.lock().unwrap();
        st.1 += 1;
        while st.0 > 0 || st.2 {
            st = self.cv.wait(st).unwrap();
        }
        st.1 -= 1;
        st.2 = true;
        GateGuard {
            gate: self,
            exclusive: true,
        }
    }
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.gate.state.lock().unwrap();
        if self.exclusive {
            st.2 = false;
        } else {
            st.0 -= 1;
        }
        self.gate.cv.notify_all();
    }
}

/// `test name ... ok|FAILED [<1.2s>]`.
fn test_outcome(line: &str) -> Option<TestOutcome> {
    let rest = line.trim().strip_prefix("test ")?;
    let (name, status) = rest.rsplit_once(" ... ")?;
    let (status, time) = match status.split_once(" <") {
        Some((s, t)) => (s, t.strip_suffix("s>").and_then(|t| t.parse().ok())),
        None => (status, None),
    };
    let passed = match status {
        "ok" => true,
        "FAILED" => false,
        _ => return None,
    };
    Some(TestOutcome {
        name: name.to_owned(),
        passed,
        secs: time,
    })
}

/// History key of a test binary: its file name, `x-0123456789abcdef`.
fn stem_of(bin: &str) -> String {
    // Cargo's hash is stable across edits and tells apart a package's lib
    // and bin test binaries (both named after the package).
    bin.rsplit('/').next().unwrap_or(bin).to_owned()
}

// ------------------------------------------------------------------ split

/// Module path of a source file: `src/a/b.rs` and `src/a/b/mod.rs` -> `a::b`.
/// Crate roots and non-`src` files give `None`.
pub fn module_of(rel: &str) -> Option<String> {
    let p = rel.strip_prefix("src/")?.strip_suffix(".rs")?;
    let p = p.strip_suffix("/mod").unwrap_or(p);
    if matches!(p, "lib" | "main") || p.contains("bin/") {
        return None;
    }
    Some(p.replace('/', "::"))
}

/// Tests in `names` that live in one of `modules` (by path, or by the last
/// segment when the full path matches nothing, for `#[path]` modules).
pub fn affected<'a>(names: &'a [String], modules: &[String]) -> HashSet<&'a str> {
    let mut out = HashSet::new();
    for m in modules {
        let full = |n: &str| n.starts_with(&format!("{m}::")) || n.contains(&format!("::{m}::"));
        let before = out.len();
        out.extend(names.iter().filter(|n| full(n)).map(String::as_str));
        if out.len() == before
            && let Some(last) = m.rsplit("::").next()
            && last.len() >= 4
            && !matches!(last, "tests" | "test" | "util" | "utils")
        {
            let seg =
                |n: &str| n.starts_with(&format!("{last}::")) || n.contains(&format!("::{last}::"));
            out.extend(names.iter().filter(|n| seg(n)).map(String::as_str));
        }
    }
    out
}

/// Split one binary into processes, as exact-name lists drawn from its own
/// `--list` with the user's filters applied, so together they run exactly
/// the selected tests:
///
/// 1. tests that failed last time and tests in the edited modules (the ones
///    an agent is waiting on), reported as soon as they finish,
/// 2. each test whose recorded duration alone is a large part of the binary
///    (it would set the binary's wall time and hold a libtest thread),
/// 3. everything else.
///
/// `None` to run the binary whole, as cargo would.
fn plan(inner: &Inner, job: &Job) -> Option<Vec<Group>> {
    if matches!(
        std::env::var("JUSTRUST_TEST_SPLIT").as_deref(),
        Ok("0" | "off" | "false")
    ) || selection::controlled(&job.req)
    {
        return None;
    }
    let selection = Selection::parse(&job.req.args)?;
    // An exact single-name invocation cannot have two disjoint groups.
    // Avoid even walking the package sources in this common edit loop.
    if selection.exact_count() == Some(1) {
        return None;
    }
    let (failed, durations, last_run) = {
        let h = inner.history.lock().unwrap();
        (
            h.failed(&job.stem),
            h.durations(&job.stem),
            h.last_run(&job.stem),
        )
    };
    // Files of this package edited since this binary last ran.
    let modules: Vec<String> = match (
        last_run,
        job.req.env.iter().find(|(k, _)| k == "CARGO_MANIFEST_DIR"),
    ) {
        (Some(since), Some((_, dir))) => edited_modules(Path::new(dir), since),
        _ => Vec::new(),
    };
    if modules.is_empty()
        && !failed.iter().any(|name| selection.matches(name))
        && !durations
            .iter()
            .any(|(name, &d)| d >= SLOW_TEST_SECS && selection.matches(name))
    {
        return None;
    }
    let out = Command::new(&job.req.bin)
        .args(&selection.list)
        .current_dir(&job.req.cwd)
        .env_clear()
        .envs(job.req.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let names = selection.names(&out.stdout)?;
    let mut groups = partition(&names, &modules, &failed, &durations);
    if groups.len() < 2 {
        // Don't add processes to existing priority splits, edited modules,
        // previous failures or an already busy pool. Only one running job can
        // observe itself as the sole job until that job has fully drained.
        if !modules.is_empty()
            || names.iter().any(|name| failed.contains(name))
            || !queue::eligible(&job.req, &selection)
            || inner.jobs < 2
            || inner.state.lock().unwrap().running.len() != 1
        {
            return None;
        }
        let threads = std::thread::available_parallelism().ok()?.get();
        groups = queue::advance(&names, &durations, threads)?;
    }
    exact_groups(&job.req, &selection.base, names.len(), groups)
}

fn exact_groups(
    req: &Request,
    base: &[String],
    selected: usize,
    groups: Vec<Vec<&str>>,
) -> Option<Vec<Group>> {
    // Report the user's filtering exactly once on the largest group. Its
    // selected + filtered count then cannot match a sibling's unfiltered
    // count, which the recorder would mistake for a nested harness result.
    let (reporter, _) = groups.iter().enumerate().max_by_key(|(_, g)| g.len())?;
    groups
        .into_iter()
        .enumerate()
        .map(|(i, g)| {
            let hide = if i == reporter {
                (selected - g.len()) as u64
            } else {
                u64::MAX
            };
            let mut args = base.to_vec();
            args.push("--exact".into());
            args.extend(g.into_iter().map(str::to_owned));
            selection::fits(req, &args).then_some(Group {
                args,
                hide_filtered: Some(hide),
            })
        })
        .collect()
}

/// Modules (`a::b`) of `.rs` files under `<pkg>/src` modified after `since`.
fn edited_modules(pkg: &Path, since: f64) -> Vec<String> {
    let src = pkg.join("src");
    let mut out = Vec::new();
    let mut stack = vec![src.clone()];
    let mut seen = 0usize;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > 20_000 {
                return out;
            }
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs")
                && let Ok(m) = e.metadata()
                && let Ok(mt) = m.modified()
                && mt
                    .duration_since(std::time::UNIX_EPOCH)
                    .is_ok_and(|d| d.as_secs_f64() > since)
                && let Ok(rel) = p.strip_prefix(pkg)
                && let Some(m) = module_of(&rel.to_string_lossy())
            {
                out.push(m);
            }
        }
    }
    out
}

/// A test this slow (recorded) is worth its own process.
const SLOW_TEST_SECS: f64 = 1.0;
/// At most this many slow tests get their own process per binary.
const MAX_SLOW_SPLITS: usize = 4;

/// The groups of [`plan`], first group first. Every name lands in exactly one.
fn partition<'a>(
    names: &'a [String],
    modules: &[String],
    failed: &HashSet<String>,
    durations: &HashMap<String, f64>,
) -> Vec<Vec<&'a str>> {
    let mut first = affected(names, modules);
    first.extend(
        names
            .iter()
            .filter(|n| failed.contains(*n))
            .map(String::as_str),
    );
    let total: f64 = names.iter().filter_map(|n| durations.get(n)).sum();
    let mut slow: Vec<(&str, f64)> = names
        .iter()
        .map(String::as_str)
        .filter(|n| !first.contains(n))
        .filter_map(|n| durations.get(n).map(|&d| (n, d)))
        .filter(|&(_, d)| d >= SLOW_TEST_SECS && d >= 0.25 * total)
        .collect();
    slow.sort_by(|a, b| b.1.total_cmp(&a.1));
    slow.truncate(MAX_SLOW_SPLITS);
    let slow_set: HashSet<&str> = slow.iter().map(|s| s.0).collect();
    let rest: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| !first.contains(n) && !slow_set.contains(n))
        .collect();
    let mut groups = Vec::new();
    if !first.is_empty() {
        let mut first: Vec<&str> = first.into_iter().collect();
        first.sort_unstable();
        groups.push(first);
    }
    groups.extend(slow.into_iter().map(|s| vec![s.0]));
    if !rest.is_empty() {
        groups.push(rest);
    }
    groups
}

// ------------------------------------------------------------------ history

/// Per workspace: per binary, the last wall time, the tests that failed and
/// have not passed since, and recorded per-test durations.
#[derive(Debug, Serialize, Deserialize, Default)]
struct History {
    #[serde(skip)]
    path: Option<PathBuf>,
    #[serde(default)]
    binaries: HashMap<String, BinHistory>,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
struct BinHistory {
    wall: f64,
    #[serde(default)]
    failed: Vec<String>,
    /// Only tests of at least `KEEP_TEST_SECS`, to keep the file small.
    #[serde(default)]
    slow: HashMap<String, f64>,
    updated: f64,
    /// Start of the last run: files modified after it are new edits.
    #[serde(default)]
    started: f64,
}

const KEEP_TEST_SECS: f64 = 0.2;

impl History {
    fn load(cwd: &Path) -> History {
        let Ok(home) = paths::home() else {
            return History::default();
        };
        let path = home.join("tests").join(format!(
            "{:016x}.json",
            fnv(cwd.as_os_str().as_encoded_bytes())
        ));
        let mut h: History = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        h.path = Some(path);
        h
    }

    /// (failed last time, recorded wall). Unknown binaries sort as long.
    fn priority(&self, stem: &str) -> (bool, f64) {
        match self.binaries.get(stem) {
            Some(b) => (!b.failed.is_empty(), b.wall),
            None => (false, f64::MAX),
        }
    }

    fn failed(&self, stem: &str) -> HashSet<String> {
        self.binaries
            .get(stem)
            .map(|b| b.failed.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// When this binary's last recorded run started.
    fn last_run(&self, stem: &str) -> Option<f64> {
        self.binaries
            .get(stem)
            .map(|b| b.started)
            .filter(|&t| t > 0.0)
    }

    fn durations(&self, stem: &str) -> HashMap<String, f64> {
        self.binaries
            .get(stem)
            .map(|b| b.slow.clone())
            .unwrap_or_default()
    }

    /// Fold in every process of one run.
    fn update(&mut self, results: &[Finished]) {
        let mut wall: HashMap<&str, (f64, f64)> = HashMap::new();
        for f in results {
            let w = wall.entry(&f.stem).or_insert((f.start, f.end));
            w.0 = w.0.min(f.start);
            w.1 = w.1.max(f.end);
            let b = self.binaries.entry(f.stem.clone()).or_default();
            for o in &f.outcomes {
                b.failed.retain(|n| *n != o.name);
                if !o.passed {
                    b.failed.push(o.name.clone());
                }
                match o.secs {
                    Some(s) if s >= KEEP_TEST_SECS => {
                        b.slow.insert(o.name.clone(), s);
                    }
                    Some(_) => {
                        b.slow.remove(&o.name);
                    }
                    None => {}
                }
            }
            b.failed.sort();
            b.failed.dedup();
            b.updated = f.end;
        }
        for (stem, (s, e)) in wall {
            if let Some(b) = self.binaries.get_mut(stem) {
                // A filtered run is short; decay rather than forget the full wall.
                b.wall = (e - s).max(b.wall * 0.5);
                b.started = s;
            }
        }
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if let Ok(b) = serde_json::to_vec(self)
            && std::fs::write(&tmp, b).is_ok()
        {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn fnv(s: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct TmpDir(PathBuf);
    #[cfg(unix)]
    impl TmpDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    #[cfg(unix)]
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn output_chunks_preserve_every_byte_and_only_keep_line_storage() {
        let bytes = b"\n\n\xFF\0\r\nshort\na\nb\npartial";
        for size in 1..=bytes.len() {
            let mut lines = Vec::new();
            let mut partial = Vec::new();
            for chunk in bytes.chunks(size) {
                complete_lines(chunk, &mut partial, |line| lines.push(line));
            }
            assert_eq!(partial, b"partial");
            assert_eq!(lines, [&b""[..], b"", b"\xFF\0\r", b"short", b"a", b"b"]);
        }
        let mut partial = Vec::new();
        let mut retained = 0;
        complete_lines(&b"x\n".repeat(4096), &mut partial, |line| {
            retained += line.capacity();
        });
        assert!(retained <= 8192, "retained {retained} bytes for 4 KiB");
        assert!(partial.is_empty());
    }

    /// Run explicitly with `justrust test --remote --locked --lib measure_pool_output
    /// -- --ignored --nocapture`. Only the byte splitting loop is timed.
    #[test]
    #[ignore = "output capture microbenchmark"]
    fn measure_pool_output() {
        for (case, bytes) in [
            (
                "4096 timed results",
                b"test suite::example ... ok <1.001s>\n".repeat(4096),
            ),
            ("512 KiB diagnostic", vec![b'x'; 512 * 1024]),
        ] {
            let mut times = [Vec::new(), Vec::new()];
            let mut retained = [0; 2];
            for i in 0..7 {
                for arm in [i % 2, 1 - i % 2] {
                    let mut lines = Vec::new();
                    let mut partial = Vec::new();
                    let start = std::time::Instant::now();
                    for chunk in bytes.chunks(8192) {
                        if arm == 0 {
                            // Original per-line suffix-copy implementation.
                            partial.extend_from_slice(chunk);
                            while let Some(pos) = partial.iter().position(|&b| b == b'\n') {
                                let rest = partial.split_off(pos + 1);
                                let mut line = std::mem::replace(&mut partial, rest);
                                line.pop();
                                lines.push(line);
                            }
                        } else {
                            complete_lines(chunk, &mut partial, |line| lines.push(line));
                        }
                    }
                    times[arm].push(start.elapsed());
                    retained[arm] =
                        lines.iter().map(Vec::capacity).sum::<usize>() + partial.capacity();
                    let mut restored = Vec::with_capacity(bytes.len());
                    for line in lines {
                        restored.extend_from_slice(&line);
                        restored.push(b'\n');
                    }
                    restored.extend_from_slice(&partial);
                    assert_eq!(restored, bytes);
                }
            }
            times.iter_mut().for_each(|v| v.sort_unstable());
            eprintln!(
                "{case}, median of 7: {:?} -> {:?}, retained bytes {} -> {}",
                times[0][3], times[1][3], retained[0], retained[1]
            );
        }
    }

    #[test]
    fn drop_failures_counts_flaky_tests_as_passed() {
        let line = |t: &str| (0.0, "o", t.as_bytes().to_vec());
        let out = |name: &str, passed| TestOutcome {
            name: name.into(),
            passed,
            secs: None,
        };
        let f = Finished {
            bin: "b".into(),
            stem: "b".into(),
            exit: 101,
            start: 0.0,
            end: 1.0,
            lines: vec![
                line("test a::x ... FAILED <0.057s>"),
                line("test a::y ... FAILED"),
                line("test a::z ... ok"),
                line(
                    "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s",
                ),
            ],
            outcomes: vec![out("a::x", false), out("a::y", false), out("a::z", true)],
            hide_filtered: None,
        };
        let g = drop_failures(f, &["a::x"]);
        let text: Vec<String> = g
            .lines
            .iter()
            .map(|l| String::from_utf8_lossy(&l.2).into_owned())
            .collect();
        assert_eq!(text[0], "test a::x ... ok <0.057s>");
        assert_eq!(text[1], "test a::y ... FAILED");
        assert!(
            text[3].starts_with("test result: FAILED. 2 passed; 1 failed;"),
            "{}",
            text[3]
        );
        assert_eq!(g.exit, 101);
        let h = drop_failures(g, &["a::y"]);
        let last = String::from_utf8_lossy(&h.lines[3].2).into_owned();
        assert!(
            last.starts_with("test result: ok. 3 passed; 0 failed;"),
            "{last}"
        );
        assert_eq!(h.exit, 0);
        assert!(failed_names(&h).is_empty());
    }

    /// Run 20261125-204126511-1296150: a 1128-test process printed one
    /// FAILED line and then aborted ("failed to initiate panic"). The named
    /// test passed alone, the exit status was cleared, and the run was
    /// reported as "ok: 259 tests passed" with 870 outcomes missing.
    #[test]
    fn a_process_that_died_mid_run_keeps_its_exit_status() {
        let mut f = fin(&[("a::x", false, 0.1), ("a::z", true, 0.1)]);
        f.exit = 134;
        f.lines = vec![
            (0.0, "o", b"test a::x ... FAILED <0.100s>".to_vec()),
            (0.0, "o", b"test a::z ... ok <0.100s>".to_vec()),
            (
                0.0,
                "e",
                b"fatal runtime error: failed to initiate panic, error 5, aborting".to_vec(),
            ),
        ];
        assert!(!ran_to_end(&f));
        let g = drop_failures(f, &["a::x"]);
        assert!(failed_names(&g).is_empty());
        assert_eq!(g.exit, 134);
    }

    /// The same process end to end: the failed name passes by itself, the
    /// whole process dies again, so the failure stands.
    #[cfg(unix)]
    #[test]
    fn a_crash_is_not_settled_by_rerunning_its_named_failure() {
        let dir = TmpDir(std::env::temp_dir().join(format!("jr-crash-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let bin = dir.path().join("crash");
        let calls = dir.path().join("calls");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in *--exact*) echo 'test t0 ... ok'; echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.00s'; exit 0;; esac\necho 'test t0 ... ok'\necho 'fatal runtime error: failed to initiate panic, error 5, aborting' >&2\nexit 134\n",
                calls.display()
            ),
        )
        .unwrap();
        crate::sys::set_mode(&bin, 0o755).unwrap();
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, true).unwrap();
        let req = Request {
            bin: bin.to_string_lossy().into_owned(),
            args: s(&["group"]),
            cwd: dir.path().to_string_lossy().into_owned(),
            env: Vec::new(),
        };
        let mut first = fin(&[("t0", false, 0.1)]);
        first.exit = 134;
        first.lines = vec![(0.0, "o", b"test t0 ... FAILED <0.100s>".to_vec())];
        let result = confirm_alone(&pool.inner, &req, "crash", &req.args, first);
        assert_eq!(result.exit, 134);
        let calls = std::fs::read_to_string(calls).unwrap();
        assert!(!calls.contains("--exact"), "{calls}");
        pool.finish();
    }

    /// A test binary that dies and leaves a child holding its stdout is
    /// reported when it exits, with everything it printed, not when the
    /// child lets go of the pipe.
    #[cfg(unix)]
    #[test]
    fn an_orphan_holding_the_output_does_not_delay_the_report() {
        let dir = TmpDir(std::env::temp_dir().join(format!("jr-orphan-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let bin = dir.path().join("orphan");
        std::fs::write(
            &bin,
            "#!/bin/sh\nsleep 20 &\necho 'test t0 ... ok'\nprintf 'test t1 ... '\necho 'fatal runtime error: aborting' >&2\nexit 134\n",
        )
        .unwrap();
        crate::sys::set_mode(&bin, 0o755).unwrap();
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, true).unwrap();
        let req = Request {
            bin: bin.to_string_lossy().into_owned(),
            args: Vec::new(),
            cwd: dir.path().to_string_lossy().into_owned(),
            env: Vec::new(),
        };
        let started = std::time::Instant::now();
        let f = execute(&pool.inner, &req, &req.args, "orphan");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert_eq!(f.exit, 134);
        let text: Vec<String> = f
            .lines
            .iter()
            .map(|(_, _, l)| String::from_utf8_lossy(l).into_owned())
            .collect();
        assert!(text.iter().any(|l| l == "test t0 ... ok"), "{text:?}");
        assert!(text.iter().any(|l| l == "test t1 ... "), "{text:?}");
        assert!(
            text.iter().any(|l| l.contains("fatal runtime error")),
            "{text:?}"
        );
        assert!(
            text.last()
                .unwrap()
                .contains("still holding its output open"),
            "{text:?}"
        );
        assert_eq!(f.outcomes.len(), 1);
        pool.finish();
    }

    /// Output is complete and unannotated when nothing outlives the process,
    /// including a last line without a newline.
    #[cfg(unix)]
    #[test]
    fn output_of_a_plain_process_is_captured_whole() {
        let dir = TmpDir(std::env::temp_dir().join(format!("jr-plain-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let bin = dir.path().join("plain");
        std::fs::write(
            &bin,
            "#!/bin/sh\ni=0\nwhile [ $i -lt 3000 ]; do echo \"test t$i ... ok\"; i=$((i+1)); done\nprintf 'tail without newline'\n",
        )
        .unwrap();
        crate::sys::set_mode(&bin, 0o755).unwrap();
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, true).unwrap();
        let req = Request {
            bin: bin.to_string_lossy().into_owned(),
            args: Vec::new(),
            cwd: dir.path().to_string_lossy().into_owned(),
            env: Vec::new(),
        };
        let f = execute(&pool.inner, &req, &req.args, "plain");
        assert_eq!(f.exit, 0);
        assert_eq!(f.outcomes.len(), 3000);
        assert_eq!(f.lines.len(), 3001);
        assert_eq!(f.lines.last().unwrap().2, b"tail without newline");
        assert_eq!(f.lines[2999].2, b"test t2999 ... ok");
        pool.finish();
    }

    /// Another thread starting a process holds every open pipe for a moment,
    /// between its fork and its exec. That is not a process the test binary
    /// left behind: no note, and the output has exactly its own lines.
    #[cfg(unix)]
    #[test]
    fn a_process_starting_elsewhere_is_not_taken_for_one_holding_the_output() {
        let dir = TmpDir(std::env::temp_dir().join(format!("jr-forks-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let bin = dir.path().join("plain");
        std::fs::write(&bin, "#!/bin/sh\necho 'test t ... ok'\nprintf 'tail'\n").unwrap();
        crate::sys::set_mode(&bin, 0o755).unwrap();
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, true).unwrap();
        let req = Request {
            bin: bin.to_string_lossy().into_owned(),
            args: Vec::new(),
            cwd: dir.path().to_string_lossy().into_owned(),
            env: Vec::new(),
        };
        // macOS has /usr/bin/true, not /bin/true. Spinning on failed spawns
        // can exhaust process resources instead of exercising fork and exec.
        let true_bin = ["/bin/true", "/usr/bin/true"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .expect("locate the true executable");
        let stop = Arc::new(AtomicBool::new(false));
        let forkers: Vec<_> = (0..8)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut started = false;
                    while !stop.load(Ordering::Relaxed) {
                        let status = Command::new(true_bin).status().expect("start true");
                        assert!(status.success(), "{true_bin}: {status}");
                        started = true;
                    }
                    assert!(started, "no concurrent process started");
                })
            })
            .collect();
        let runs: Vec<_> = (0..150)
            .map(|_| execute(&pool.inner, &req, &req.args, "plain"))
            .collect();
        stop.store(true, Ordering::Relaxed);
        for t in forkers {
            t.join().unwrap();
        }
        pool.finish();
        for (i, run) in runs.iter().enumerate() {
            let lines: Vec<_> = run
                .lines
                .iter()
                .map(|(_, stream, line)| (*stream, std::str::from_utf8(line).unwrap()))
                .collect();
            assert_eq!(run.exit, 0, "run {i}: {lines:?}");
            assert_eq!(lines, [("o", "test t ... ok"), ("o", "tail")], "run {i}");
        }
    }

    #[test]
    fn job_cap_follows_the_cores_of_a_large_machine() {
        assert_eq!(default_jobs(1), 2);
        assert_eq!(default_jobs(16), 4);
        assert_eq!(default_jobs(32), 8);
        assert_eq!(default_jobs(96), 24);
        assert_eq!(default_jobs(256), 24);
    }

    #[test]
    fn binaries_are_keyed_by_file_name() {
        assert_eq!(
            stem_of("/t/debug/deps/jcode_desktop_ui-945cf00a983ec5be"),
            "jcode_desktop_ui-945cf00a983ec5be"
        );
    }

    #[test]
    fn maps_files_to_modules() {
        assert_eq!(module_of("src/a/b.rs").as_deref(), Some("a::b"));
        assert_eq!(module_of("src/a/b/mod.rs").as_deref(), Some("a::b"));
        assert_eq!(module_of("src/lib.rs"), None);
        assert_eq!(module_of("tests/x.rs"), None);
    }

    #[test]
    fn finds_tests_in_edited_modules() {
        let names = s(&[
            "slots::tests::refresh",
            "slots_extra::tests::x",
            "panel::panel_login::tests::y",
            "other::z",
        ]);
        let got = affected(&names, &s(&["slots"]));
        assert_eq!(got, HashSet::from(["slots::tests::refresh"]));
        // `#[path]`-style: file panel_login.rs, module panel::panel_login.
        let got = affected(&names, &s(&["panel_login"]));
        assert_eq!(got, HashSet::from(["panel::panel_login::tests::y"]));
    }

    #[test]
    fn strips_filters_and_keeps_known_flags() {
        let args = s(&[
            "-Z",
            "unstable-options",
            "--report-time",
            "fps",
            "--skip",
            "x",
            "-q",
            "--exact",
        ]);
        let parsed = Selection::parse(&args).unwrap();
        assert_eq!(
            parsed.base,
            s(&["-Z", "unstable-options", "--report-time", "-q"])
        );
        assert_eq!(parsed.list, ["--list", "fps", "--skip", "x", "--exact"]);
        assert_eq!(parsed.exact_count(), Some(1));
        assert!(Selection::parse(&s(&["--weird"])).is_none());
    }

    #[test]
    fn pool_refuses_live_output_and_one_thread() {
        assert!(poolable_args(&s(&["fps"])));
        assert!(!poolable_args(&s(&["--nocapture"])));
        assert!(!poolable_args(&s(&["--test-threads", "1"])));
        assert!(!poolable_args(&s(&["--test-threads=1"])));
        assert!(poolable_args(&s(&["--test-threads", "4"])));
        assert!(!poolable_args(&s(&["--list"])));
        assert!(!poolable_args(&s(&[
            "-Z",
            "unstable-options",
            "--format",
            "json"
        ])));
    }

    #[test]
    fn parses_test_outcomes() {
        let o = |n: &str, p, secs| TestOutcome {
            name: n.into(),
            passed: p,
            secs,
        };
        assert_eq!(
            test_outcome("test a::b ... ok <0.100s>"),
            Some(o("a::b", true, Some(0.1)))
        );
        assert_eq!(test_outcome("test a ... FAILED"), Some(o("a", false, None)));
        assert_eq!(test_outcome("test a ... ignored"), None);
    }

    fn fin(outcomes: &[(&str, bool, f64)]) -> Finished {
        Finished {
            bin: "/t/deps/b-0123456789abcdef".into(),
            stem: "b".into(),
            exit: 0,
            start: 0.0,
            end: 2.0,
            lines: Vec::new(),
            hide_filtered: None,
            outcomes: outcomes
                .iter()
                .map(|&(n, p, s)| TestOutcome {
                    name: n.into(),
                    passed: p,
                    secs: Some(s),
                })
                .collect(),
        }
    }

    #[test]
    fn retry_policy_keeps_small_failures_selective() {
        assert!(selective_retry_is_cheap(&fin(&[("a", false, 0.1)])));
        assert!(selective_retry_is_cheap(&fin(&[("a", false, 4.0)])));
        assert!(!selective_retry_is_cheap(&fin(&[("a", false, 4.1)])));
        let mut many = fin(&[]);
        many.outcomes = (0..8)
            .map(|n| TestOutcome {
                name: format!("test_{n}"),
                passed: false,
                secs: None,
            })
            .collect();
        assert!(selective_retry_is_cheap(&many));
        many.outcomes.push(TestOutcome {
            name: "ninth".into(),
            passed: false,
            secs: None,
        });
        assert!(!selective_retry_is_cheap(&many));
    }

    #[test]
    fn missing_or_partial_confirmation_never_means_passed() {
        let line = |text: &str| (0.0, "o", text.as_bytes().to_vec());
        let mut r = fin(&[("a", true, 0.1), ("b", true, 0.1)]);
        let names = ["a", "b"];
        assert!(confirmed_failures(&r, &names).is_none());
        r.lines.push(line("test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 20 filtered out; finished in 0.10s"));
        assert_eq!(confirmed_failures(&r, &names), Some(HashSet::new()));
        r.lines.push(line("running 3 tests"));
        assert!(confirmed_failures(&r, &names).is_none());
        r.lines.pop();
        assert!(confirmed_failures(&r, &["a", "c"]).is_none());
        assert!(confirmed_failures(&r, &["a", "a"]).is_none());
        r.exit = 134;
        assert!(confirmed_failures(&r, &names).is_none());
        r.exit = 101;
        r.lines[0] = line(
            "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 20 filtered out; finished in 0.10s",
        );
        assert!(confirmed_failures(&r, &names).is_none());
        r.outcomes[1].passed = false;
        assert_eq!(
            confirmed_failures(&r, &names),
            Some(HashSet::from(["b".to_owned()]))
        );
        r.lines.push(r.lines[0].clone());
        assert!(confirmed_failures(&r, &names).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn empty_successful_replay_cannot_clear_a_failure_or_crash() {
        let dir = TmpDir(std::env::temp_dir().join(format!("jr-empty-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let bin = dir.path().join("empty");
        std::fs::write(&bin, "#!/bin/sh\necho attempt >> calls\necho 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.00s'\n").unwrap();
        crate::sys::set_mode(&bin, 0o755).unwrap();
        let mut req = Request {
            bin: bin.to_string_lossy().into_owned(),
            args: s(&["--exact", "slow"]),
            cwd: dir.path().to_string_lossy().into_owned(),
            env: Vec::new(),
        };
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, true).unwrap();
        for exit in [101, 134] {
            let mut first = fin(&[]);
            first.exit = exit;
            first.hide_filtered = Some(1);
            if exit == 101 {
                first.outcomes = fin(&[("slow", false, 0.1)]).outcomes;
                first.lines.push((0.0, "o", b"test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 11 filtered out; finished in 0.10s".to_vec()));
            }
            let confirmed = confirm_alone(&pool.inner, &req, "empty", &req.args, first);
            assert_eq!(confirmed.exit, exit);
            assert_eq!(confirmed.hide_filtered, Some(1));
        }
        for args in [s(&["--exact", "slow"]), Vec::new()] {
            req.args = args;
            let mut first = fin(&[]);
            first.exit = 134;
            let confirmed = confirm_alone(&pool.inner, &req, "empty", &req.args, first);
            assert_eq!(confirmed.exit, 134);
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("calls")).unwrap(),
            "attempt\n".repeat(4)
        );
        std::fs::write(&bin, "#!/bin/sh\necho 'test slow ... ok'\necho 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 11 filtered out; finished in 0.01s'\n").unwrap();
        for (name, exit) in [("other", 134), ("slow", 0)] {
            req.args = s(&["--exact", name]);
            let mut first = fin(&[]);
            first.exit = 134;
            let confirmed = confirm_alone(&pool.inner, &req, "slow", &req.args, first);
            assert_eq!(confirmed.exit, exit, "{name}");
        }
        pool.finish();
    }

    #[test]
    fn confirmations_require_a_complete_result_line() {
        let mut f = fin(&[("a", true, 0.1)]);
        let prefix = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured";
        for suffix in [
            "",
            "; 0 filtered out",
            "; 0 filtered out; finished in 0.01",
            "; many filtered out; finished in 0.01s",
            "; 0 filtered out; finished in NaNs",
            "; 0 filtered out; finished in 0.01s; extra",
        ] {
            f.lines = vec![(0.0, "o", format!("{prefix}{suffix}").into_bytes())];
            assert_eq!(confirmed_failures(&f, &["a"]), None, "{suffix}");
            assert!(!complete_group(&f, &[], None), "{suffix}");
        }
    }

    #[test]
    fn group_replay_requires_the_original_names_once_including_ignored() {
        let line = |s: &str| (0.0, "o", s.as_bytes().to_vec());
        let mut first = fin(&[("a", true, 0.1)]);
        first.exit = 134;
        first.lines = vec![line("running 3 tests"), line("test b ... ")];
        let mut replay = fin(&[("b", true, 0.1), ("a", true, 0.1)]);
        replay.lines = vec![
            line("test c ... ignored, needs network"),
            line(
                "test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 5 filtered out; finished in 0.01s",
            ),
        ];
        let args = s(&["--report-time", "--exact", "a", "b", "c"]);
        for split in [None, Some(5)] {
            replay.hide_filtered = split;
            assert!(complete_group(&replay, &args, Some(&first)));
            assert!(!complete_group(
                &replay,
                &s(&["--exact", "a", "b", "d"]),
                None
            ));
            replay.outcomes[0].name = "a".into();
            assert!(!complete_group(&replay, &args, None));
            replay.outcomes[0].name = "b".into();
            replay.lines[0] = line("test b ... ignored");
            assert!(!complete_group(&replay, &args, None));
            replay.lines[0] = line("test c ... ignored");
        }
        replay.hide_filtered = None;
        assert!(complete_group(&replay, &[], Some(&first)));
        first.lines[0] = line("running 4 tests");
        assert!(!complete_group(&replay, &[], Some(&first)));
        first.lines.clear();
        first.outcomes[0].name = "other".into();
        assert!(!complete_group(&replay, &[], Some(&first)));
        replay.outcomes.pop();
        assert!(!complete_group(&replay, &[], None));
        replay.outcomes.clear();
        replay.lines[1] = line(
            "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 5 filtered out; finished in 0.01s",
        );
        assert!(!complete_group(&replay, &[], None));
    }

    #[cfg(unix)]
    #[test]
    fn many_failures_replay_original_group_and_preserve_exit() {
        let dir = TmpDir(std::env::temp_dir().join(format!("jr-retry-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let bin = dir.path().join("retry");
        let calls = dir.path().join("calls");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho 'test t0 ... FAILED'\necho 'test t1 ... ok'\nexit 101\n",
                calls.display()
            ),
        )
        .unwrap();
        crate::sys::set_mode(&bin, 0o755).unwrap();
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, true).unwrap();
        let req = Request {
            bin: bin.to_string_lossy().into_owned(),
            args: s(&["group", "--skip", "excluded"]),
            cwd: dir.path().to_string_lossy().into_owned(),
            env: Vec::new(),
        };
        let mut first = fin(&[]);
        first.exit = 101;
        first.hide_filtered = Some(7);
        first.outcomes = (0..120)
            .map(|n| TestOutcome {
                name: format!("t{n}"),
                passed: false,
                secs: Some(0.1),
            })
            .collect();
        let replay = confirm_alone(&pool.inner, &req, "retry", &req.args, first);
        assert_eq!(replay.exit, 101);
        assert_eq!(replay.hide_filtered, Some(7));
        assert_eq!(failed_names(&replay), ["t0"]);
        assert_eq!(
            std::fs::read_to_string(calls).unwrap(),
            "group --skip excluded\ngroup --skip excluded\n"
        );
        pool.finish();
    }

    /// Repeatable expensive failures must not wait for an unrelated shared
    /// holder to drain. Release it on timeout too so regressions cannot hang.
    #[cfg(unix)]
    #[test]
    fn expensive_repeatable_failure_keeps_shared_gate() {
        let dir =
            TmpDir(std::env::temp_dir().join(format!("jr-shared-retry-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let bin = dir.path().join("retry");
        std::fs::write(&bin, "#!/bin/sh\necho 'test slow ... FAILED'\nexit 101\n").unwrap();
        crate::sys::set_mode(&bin, 0o755).unwrap();
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, true).unwrap();
        let req = Request {
            bin: bin.to_string_lossy().into_owned(),
            args: s(&["group", "--skip", "excluded"]),
            cwd: dir.path().to_string_lossy().into_owned(),
            env: Vec::new(),
        };
        let mut first = fin(&[]);
        first.exit = 101;
        first.hide_filtered = Some(7);
        first.outcomes = vec![TestOutcome {
            name: "slow".into(),
            passed: false,
            secs: Some(100.0),
        }];
        let shared = pool.inner.gate.shared();
        let inner = pool.inner.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = confirm_alone(&inner, &req, "retry", &req.args, first);
            tx.send(result).unwrap();
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(shared);
        worker.join().unwrap();
        let result = result.expect("repeatable failure waited for the exclusive gate");
        assert_eq!(result.exit, 101);
        assert_eq!(result.hide_filtered, Some(7));
        assert_eq!(failed_names(&result), ["slow"]);
        pool.finish();
    }

    #[cfg(unix)]
    struct VecSink(Mutex<Vec<String>>);
    #[cfg(unix)]
    impl Sink for VecSink {
        fn emit_block(&self, lines: &[(f64, &'static str, Vec<u8>)]) {
            let mut v = self.0.lock().unwrap();
            v.extend(
                lines
                    .iter()
                    .map(|l| String::from_utf8_lossy(&l.2).into_owned()),
            );
        }
    }

    #[test]
    fn timeout_warning_is_not_a_test_outcome() {
        assert!(long_running_warning(
            b"test module::slow has been running for over 60 seconds"
        ));
        assert!(long_running_warning(
            b"test module::slow has been running for over 120 seconds\r"
        ));
        for line in [
            &b"test module::slow ... FAILED"[..],
            b"test module::slow ... ok",
            b"test result: FAILED. 0 passed; 1 failed",
            b"test x has been running for over many seconds",
            b"test x has been running for over 60 seconds trailing output",
            b"\xfftest x has been running for over 60 seconds",
        ] {
            assert!(!long_running_warning(line));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_does_not_spawn_or_confirm_tests() {
        const FLAG: &str = "JUSTRUST_TEST_CANCEL_FIXTURE";
        if std::env::var_os(FLAG).is_some() {
            let dir =
                TmpDir(std::env::temp_dir().join(format!("jr-cancel-{}", std::process::id())));
            std::fs::create_dir_all(dir.path()).unwrap();
            let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
            let pool = Pool::start(dir.path(), dir.path(), Path::new("jr"), sink, false).unwrap();
            let req = Request {
                bin: "/bin/sh".into(),
                args: s(&["-c", "echo unexpected > spawned"]),
                cwd: dir.path().to_string_lossy().into_owned(),
                env: vec![],
            };
            let ready = dir.path().join("ready");
            let cancel = std::thread::spawn(move || {
                for _ in 0..250 {
                    if ready.exists() {
                        signal_live(libc::SIGTERM);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                panic!("test process did not become ready");
            });
            let first = execute(
                &pool.inner,
                &req,
                &s(&[
                    "-c",
                    "echo 'test failed ... FAILED'; echo ready > ready; exec /bin/sleep 5",
                ]),
                "cancelled",
            );
            cancel.join().unwrap();
            assert_eq!(first.exit, 128 + libc::SIGTERM);
            let result = confirm_alone(&pool.inner, &req, "cancelled", &req.args, first);
            assert_eq!(failed_names(&result), ["failed"]);
            assert_ne!(result.exit, 0);
            let pending = execute(&pool.inner, &req, &req.args, "pending");
            assert_eq!(pending.exit, 128 + libc::SIGTERM);
            assert!(!dir.path().join("spawned").exists());
            pool.finish();
            return;
        }
        assert!(should_confirm(101, true, 0));
        assert!(
            should_confirm(134, true, 0),
            "crashes still need confirmation"
        );
        assert!(!should_confirm(101, true, libc::SIGTERM));
        assert!(!should_confirm(101, true, libc::SIGINT));
        assert!(!should_confirm(0, true, 0));
        let nested = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_pool::tests::cancellation_does_not_spawn_or_confirm_tests",
                "--nocapture",
            ])
            .env(FLAG, "1")
            .output()
            .unwrap();
        assert!(
            nested.status.success(),
            "{}{}",
            String::from_utf8_lossy(&nested.stdout),
            String::from_utf8_lossy(&nested.stderr)
        );
    }

    /// A child waits for the sink to acknowledge its warning. Buffering until
    /// exit cannot pass this test, even on a fast machine.
    #[cfg(unix)]
    #[test]
    fn timeout_warning_is_live_and_not_replayed() {
        struct AcknowledgeSink {
            lines: Mutex<Vec<String>>,
            release: PathBuf,
        }
        impl Sink for AcknowledgeSink {
            fn emit_block(&self, lines: &[(f64, &'static str, Vec<u8>)]) {
                for (_, _, raw) in lines {
                    let text = String::from_utf8_lossy(raw).into_owned();
                    if text.contains("has been running for over") {
                        std::fs::write(&self.release, "ack").unwrap();
                    }
                    self.lines.lock().unwrap().push(text);
                }
            }
        }
        let dir = TmpDir(std::env::temp_dir().join(format!("jr-live-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let sink = Arc::new(AcknowledgeSink {
            lines: Mutex::new(Vec::new()),
            release: dir.path().join("release"),
        });
        let pool =
            Pool::start(dir.path(), dir.path(), Path::new("jr"), sink.clone(), false).unwrap();
        let req = Request {
            bin: "/bin/sh".into(),
            args: vec![],
            cwd: dir.path().to_string_lossy().into_owned(),
            env: vec![],
        };
        for stream in ["", " >&2"] {
            let _ = std::fs::remove_file(&sink.release);
            let script = format!(
                "echo 'test module::slow has been running for over 60 seconds'{stream}; \
                 i=0; while [ ! -f release ] && [ $i -lt 100 ]; do /bin/sleep 0.02; i=$((i+1)); done; \
                 [ -f release ] || exit 99; \
                 echo 'test module::slow ... FAILED'; echo 'failure details' >&2; exit 101"
            );
            let mut result = execute(&pool.inner, &req, &["-c".into(), script], "fixture");
            assert_eq!(result.exit, 101, "warning was not delivered before exit");
            assert_eq!(failed_names(&result), ["module::slow"]);
            assert!(
                result
                    .lines
                    .iter()
                    .any(|(_, s, l)| *s == "e" && l == b"failure details")
            );
            assert!(!result.lines.iter().any(|(_, _, l)| long_running_warning(l)));
            report(&pool.inner, &mut result);
            assert!(result.lines.is_empty());
        }
        let lines = sink.lines.lock().unwrap();
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("has been running for over"))
                .count(),
            2
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| *l == "test module::slow ... FAILED")
                .count(),
            2
        );
        assert!(
            lines
                .iter()
                .filter(|l| l.contains("has been running for over"))
                .all(|l| l.starts_with("justrust: fixture (pid "))
        );
        drop(lines);
        pool.finish();
    }

    /// Cargo stops at the first failing test binary unless --no-fail-fast.
    /// Running every binary anyway made `test --workspace` on Jcode run
    /// 8,911 tests against stock's 1,862 (FINDINGS 41).
    #[cfg(unix)]
    fn pool_run(fail_fast: bool) -> (bool, Vec<String>, Vec<String>) {
        // Short: the pool's socket path must fit in sockaddr_un.
        let dir =
            TmpDir(std::env::temp_dir().join(format!("jr-ff-{}-{fail_fast}", std::process::id())));
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        let mk = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(
                &p,
                format!(
                    "#!/bin/sh\necho ran >> {}/ran-{name}\n{body}\n",
                    dir.path().display()
                ),
            )
            .unwrap();
            crate::sys::set_mode(&p, 0o755).unwrap();
            p.to_string_lossy().into_owned()
        };
        let bad = mk("bad", "echo 'test t::a ... FAILED'; exit 101");
        let good = mk("good", "echo 'test t::b ... ok'; exit 0");
        let sink = Arc::new(VecSink(Mutex::new(Vec::new())));
        // One job at a time, so `good` is queued or arrives after `bad` failed.
        unsafe { std::env::set_var("JUSTRUST_TEST_JOBS", "1") };
        let pool = Pool::start(
            dir.path(),
            dir.path(),
            Path::new("jr"),
            sink.clone(),
            fail_fast,
        )
        .unwrap();
        assert!(submit(&pool.sock, &bad, &[]));
        // Let `bad` finish before `good` arrives (cargo runs binaries in order).
        let t0 = std::time::Instant::now();
        while pool.inner.state.lock().unwrap().results.is_empty() && t0.elapsed().as_secs() < 10 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(submit(&pool.sock, &good, &[]));
        let o = pool.finish();
        let ran: Vec<String> = ["bad", "good"]
            .into_iter()
            .filter(|n| dir.path().join(format!("ran-{n}")).exists())
            .map(String::from)
            .collect();
        let out = sink.0.lock().unwrap().clone();
        assert_eq!(o.process_spans.len(), ran.len());
        assert!(o.process_spans.iter().all(|(start, end)| end >= start));
        (o.any_failed, ran, out)
    }

    // Runs `sh` scripts.
    #[cfg(unix)]
    #[test]
    fn pool_stops_after_a_failing_binary_like_cargo() {
        let (failed, ran, out) = pool_run(true);
        assert!(failed);
        assert_eq!(ran, ["bad"]);
        assert!(
            out.iter().any(
                |l| l.contains("not run after the first failing test binary") && l.contains("good")
            ),
            "{out:?}"
        );
        let (failed, ran, out) = pool_run(false);
        assert!(failed);
        assert_eq!(ran, ["bad", "good"]);
        assert!(!out.iter().any(|l| l.contains("not run after")), "{out:?}");
    }

    #[test]
    fn history_tracks_failures_until_they_pass() {
        let mut h = History::default();
        h.update(&[fin(&[("x", false, 0.1), ("y", true, 3.0)])]);
        assert_eq!(h.priority("b"), (true, 2.0));
        assert!(h.failed("b").contains("x"));
        assert_eq!(h.durations("b").get("y"), Some(&3.0));
        h.update(&[fin(&[("y", true, 0.01)])]);
        assert!(h.failed("b").contains("x"), "x did not run, still suspect");
        assert!(h.durations("b").is_empty(), "y got fast");
        h.update(&[fin(&[("x", true, 0.1), ("y", true, 0.1)])]);
        assert!(h.failed("b").is_empty());
        assert_eq!(h.priority("nope"), (false, f64::MAX));
    }

    #[test]
    fn partition_runs_every_selected_test_exactly_once() {
        let names = s(&["a::t1", "a::t2", "b::slow", "b::fast", "c::flaky", "c::x"]);
        let failed = HashSet::from(["c::flaky".to_owned()]);
        let dur = HashMap::from([("b::slow".to_owned(), 5.0), ("b::fast".to_owned(), 0.3)]);
        let g = partition(&names, &s(&["a"]), &failed, &dur);
        assert_eq!(
            g,
            vec![
                vec!["a::t1", "a::t2", "c::flaky"],
                vec!["b::slow"],
                vec!["b::fast", "c::x"]
            ]
        );
        let mut all: Vec<&str> = g.concat();
        all.sort_unstable();
        let mut want: Vec<&str> = names.iter().map(String::as_str).collect();
        want.sort_unstable();
        assert_eq!(all, want);
        // Nothing known: one group (the caller then runs the binary whole).
        assert_eq!(
            partition(&names, &[], &HashSet::new(), &HashMap::new()).len(),
            1
        );
    }

    #[test]
    fn late_test_split_preserves_exact_selection_and_real_filtered_counts() {
        let req = Request {
            bin: "fixture".into(),
            cwd: ".".into(),
            args: s(&[
                "-Z",
                "unstable-options",
                "--report-time",
                "selected",
                "--skip=excluded",
            ]),
            env: Vec::new(),
        };
        let selection = Selection::parse(&req.args).unwrap();
        let names: Vec<_> = (0..290).map(|i| format!("selected::t_{i:03}")).collect();
        let history = names
            .iter()
            .enumerate()
            .map(|(i, name)| (name.clone(), if i < 288 { 0.3 } else { 1.5 }))
            .collect();
        let initial = partition(&names, &[], &HashSet::new(), &history);
        assert_eq!(initial.len(), 1, "not a pre-existing duration split");
        let groups = queue::advance(&names, &history, 96).unwrap();
        let groups = exact_groups(&req, &selection.base, names.len(), groups).unwrap();
        let mut selected = Vec::new();
        for group in &groups {
            assert_eq!(
                &group.args[..4],
                ["-Z", "unstable-options", "--report-time", "--exact"]
            );
            selected.extend_from_slice(&group.args[4..]);
        }
        selected.sort();
        assert_eq!(selected, names);
        // If 286 tests were filtered, 2 + 286 would look like a nested run
        // of the unfiltered group of 288 tests. Put the count on 288 instead.
        for filtered in [0, 286, 2000] {
            for (i, group) in groups.iter().enumerate() {
                let passed = group.args.len() - 4;
                let result = |n: usize| {
                    format!("test result: ok. {passed} passed; 0 failed; 0 ignored; 0 measured; {n} filtered out; finished in 1.50s").into_bytes()
                };
                let mut line = result(names.len() - passed + filtered);
                adjust_filtered(&mut line, group.hide_filtered.unwrap());
                assert_eq!(line, result(if i == 1 { filtered } else { 0 }));
            }
        }
    }
}
