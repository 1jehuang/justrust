//! One authenticated, noninteractive process per Mac job. Only constant
//! program text reaches a remote shell. All request data travels on stdin.
use super::{Actions, Check, Destination, PrepareScope, hash, target_cpu};
use crate::macos_link::MAX_BYTES;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

const WORKER: &str = include_str!("worker.py");
const MAX_HEADER: u64 = 64 << 10;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Job<'a> {
    Image {
        link: bool,
        actions: &'a Actions,
        developer_id: Option<&'a str>,
    },
    Tests {
        filter: Option<&'a str>,
    },
    Probe {
        check: Check,
    },
    Xcode {
        project: &'a str,
        scheme: &'a str,
        product: Option<&'a str>,
        test: bool,
    },
}

impl Job<'_> {
    fn label(&self) -> &'static str {
        match self {
            Self::Image { link: true, .. } => "macos-link sdk",
            Self::Image { .. } => "macos-link native",
            Self::Tests { .. } => "macos-link test",
            Self::Probe { .. } => "macos-link probe",
            Self::Xcode { .. } => "macos-link xcode",
        }
    }
    fn compiles(&self) -> bool {
        matches!(
            self,
            Self::Image { link: true, .. } | Self::Probe { .. } | Self::Xcode { .. }
        )
    }
    fn runs(&self) -> bool {
        match self {
            Self::Image { actions, .. } => actions.run,
            _ => true,
        }
    }
}

#[derive(Serialize)]
struct Request<'a> {
    schema: u8,
    id: &'a str,
    target: &'a str,
    cpu: &'a str,
    job: Job<'a>,
    gzip: bool,
    window: bool,
    files: Vec<(usize, String)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: u8,
    request: String,
    size: u64,
    sha256: String,
}

pub(super) fn execute(
    dest: &Destination,
    scope: Option<&PrepareScope>,
    target: &str,
    job: Job<'_>,
    inputs: &[&[u8]],
    returning: bool,
) -> Result<Vec<u8>> {
    let cpu = target_cpu(target)?;
    ensure!(
        (1..=256).contains(&inputs.len())
            && inputs.iter().all(|b| !b.is_empty())
            && inputs.iter().map(|b| b.len() as u64).sum::<u64>() <= MAX_BYTES,
        "invalid native payload size"
    );
    if *dest == Destination::Hosted {
        ensure!(
            !matches!(
                job,
                Job::Image {
                    developer_id: Some(_),
                    ..
                }
            ),
            "no hosted Developer ID signing"
        );
        ensure!(
            !job.runs() || target == super::ARM,
            "the private hosted Mac runs arm64 natively, select an Intel Mac for Intel execution"
        );
    }
    if *dest == Destination::Local && job.compiles() && crate::nolocal::disabled() {
        bail!("local compilation is disabled, refusing a local link, probe build or Xcode job");
    }
    if let Some(scope) = scope {
        scope.verify()?;
    }
    let id = crate::record::new_run_id();
    let label = job.label();
    // Avoid sending raw Rust archives over the relay. Already compressed
    // Xcode snapshots and in-machine jobs don't need another codec.
    let gzip = *dest != Destination::Local
        && !matches!(job, Job::Xcode { .. })
        && inputs.iter().map(|b| b.len()).sum::<usize>() >= 128 << 10;
    let window = *dest == Destination::Hosted;
    let header = serde_json::to_vec(&Request {
        schema: 1,
        id: &id,
        target,
        cpu,
        job,
        gzip,
        window,
        files: inputs.iter().map(|data| (data.len(), hash(data))).collect(),
    })?;
    ensure!(
        (header.len() as u64) < MAX_HEADER,
        "native header too large"
    );
    let mut result = None;
    let mut perform = |cmd: Command| -> Result<i32> {
        if let Some(scope) = scope {
            scope.verify()?;
        }
        let (code, image) = exchange(cmd, &header, inputs, target, returning, gzip, window)?;
        result = Some(image);
        Ok(code)
    };
    let code = match dest {
        Destination::Hosted => {
            let current;
            let scope = match scope {
                Some(scope) => scope,
                None => {
                    current = PrepareScope::current()?;
                    &current
                }
            };
            crate::remote_build::mac_finish(scope, label, |t| {
                scope.verify()?;
                perform(remote(t.command(), "hosted"))
            })?
        }
        Destination::Local => perform(local()?)?,
        Destination::Ssh(host) => perform(remote(ssh(host), "customer"))?,
    };
    ensure!(
        code == 0,
        "{label} failed (exit {code}), no executable published"
    );
    if let Some(scope) = scope {
        scope.verify()?;
    }
    result.context("missing native response")
}

fn local() -> Result<Command> {
    ensure!(cfg!(target_os = "macos"), "local execution needs macOS");
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.env_clear().current_dir("/");
    for key in ["HOME", "JUSTRUST_HOME", "JUSTRUST_LOCAL"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.args(["-IS", "-c", WORKER, "local"])
        .arg(std::env::current_exe()?);
    Ok(cmd)
}

fn ssh(host: &str) -> Command {
    // Explicit customer SSH aliases may select a key or a port. Do not
    // inherit credential variables, agent forwarding or existing masters.
    let mut cmd = Command::new("ssh");
    cmd.env_clear();
    for key in ["PATH", "HOME", "SSH_AUTH_SOCK", "SystemRoot", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.args([
        "-T",
        "-S",
        "none",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oConnectTimeout=15",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=3",
        "-oForwardAgent=no",
        "-oForwardX11=no",
        "-oClearAllForwardings=yes",
        "-oPermitLocalCommand=no",
        "-oRemoteCommand=none",
        "--",
        host,
    ]);
    cmd
}

fn remote(mut cmd: Command, mode: &'static str) -> Command {
    cmd.arg(format!(
        "exec /usr/bin/python3 -IS -c {} {mode}",
        crate::remote_build::shell_quote(WORKER)
    ));
    cmd
}

// The owner relay can stall while SSH buffers several MiB of stdin. Bound
// each outstanding chunk and wait for the far end to read it. A lost ack
// cannot trigger replay. The Mac requires the terminal frame and EOF before
// starting any work, even if the last chunk already contained a full gzip.
const WINDOW: usize = 64 * 1024;
struct Upload<'a, W, R> {
    input: W,
    output: &'a mut R,
    framed: bool,
}

impl<W: Write, R: Read> Write for Upload<'_, W, R> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if !self.framed || data.is_empty() {
            return self.input.write(data);
        }
        let count = data.len().min(WINDOW);
        self.input.write_all(&(count as u32).to_be_bytes())?;
        self.input.write_all(&data[..count])?;
        self.input.flush()?;
        let mut ack = [0];
        self.output.read_exact(&mut ack)?;
        if ack != [1] {
            return Err(std::io::Error::other(
                "invalid native transfer acknowledgment",
            ));
        }
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.input.flush()
    }
}

#[test]
fn upload_window_requires_one_valid_ack_per_chunk() {
    let send = |mut acks: &[u8]| -> std::io::Result<Vec<u8>> {
        let mut upload = Upload {
            input: Vec::new(),
            output: &mut acks,
            framed: true,
        };
        upload.write_all(&vec![42; WINDOW + 1])?;
        Ok(upload.input)
    };
    assert!(send(&[]).is_err());
    assert!(send(&[1]).is_err());
    assert!(send(&[1, 0]).is_err());
    let data = send(&[1, 1]).unwrap();
    assert_eq!(&data[..4], &(WINDOW as u32).to_be_bytes());
    assert_eq!(&data[4 + WINDOW..], &[0, 0, 0, 1, 42]);
}

fn exchange(
    mut cmd: Command,
    header: &[u8],
    inputs: &[&[u8]],
    target: &str,
    returning: bool,
    gzip: bool,
    window: bool,
) -> Result<(i32, Vec<u8>)> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting native Mac operation")?;
    let mut input = child.stdin.take().context("Mac input")?;
    let mut output = BufReader::new(child.stdout.take().context("Mac output")?);
    let sent = (|| -> std::io::Result<()> {
        input.write_all(header)?;
        input.write_all(b"\n")?;
        let mut stream = std::io::BufWriter::with_capacity(
            WINDOW,
            Upload {
                input: &mut input,
                output: &mut output,
                framed: window,
            },
        );
        if gzip {
            let mut encoder =
                flate2::write::GzEncoder::new(&mut stream, flate2::Compression::fast());
            for file in inputs {
                encoder.write_all(file)?;
            }
            encoder.finish()?;
        } else {
            for file in inputs {
                stream.write_all(file)?;
            }
        }
        stream.flush()?;
        if window {
            stream.get_mut().input.write_all(&[0; 4])?;
        }
        Ok(())
    })();
    drop(input);
    let result = receive(output, header, target, returning);
    let status = child.wait()?;
    if !status.success() {
        return Ok((crate::sys::exit_code(status), Vec::new()));
    }
    sent.context("sending native Mac inputs")?;
    Ok((0, result?))
}

pub(super) fn receive(
    mut output: impl BufRead,
    header: &[u8],
    target: &str,
    returning: bool,
) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    (&mut output)
        .take(MAX_HEADER)
        .read_until(b'\n', &mut line)?;
    ensure!(
        line.last() == Some(&b'\n'),
        "missing or oversized Mac receipt"
    );
    let receipt: Receipt = serde_json::from_slice(&line).context("invalid Mac receipt")?;
    ensure!(
        receipt.schema == 1
            && receipt.request == hash(header)
            && receipt.size <= MAX_BYTES
            && (receipt.size > 0) == returning,
        "wrong native request or output size"
    );
    let mut bytes = Vec::new();
    output.take(receipt.size + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == receipt.size && hash(&bytes) == receipt.sha256,
        "Mac result size or SHA-256 mismatch"
    );
    if returning {
        crate::remote_artifacts::check_darwin(&bytes, target)?;
    }
    Ok(bytes)
}
