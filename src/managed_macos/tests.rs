use super::*;
use base64::prelude::*;
use clap::Parser;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::thread::JoinHandle;

const ID: &str = "0123456789abcdef0123456789abcdef";
const KEY: &str = "synthetic-key";

fn state() -> Value {
    json!({
        "schema":1, "id":ID, "operation":"test", "source_sha256":"a".repeat(64),
        "state":"queued", "exit_code":null, "log":null, "artifact":null, "message":null
    })
}

#[test]
fn closed_cli_surface() {
    let parse = |args: &str| {
        crate::Cli::try_parse_from(
            ["justrust", "macos"]
                .into_iter()
                .chain(args.split_whitespace()),
        )
    };
    for args in [
        "check -p demo --features foo,bar --dry-run",
        "test --detach",
        "build --bin app --out app-mac",
        "build --bin app --detach",
        "status 0123456789abcdef0123456789abcdef",
        "cancel 0123456789abcdef0123456789abcdef",
        "wait 0123456789abcdef0123456789abcdef --out new-file",
    ] {
        assert!(matches!(
            parse(args).unwrap().command,
            crate::Command::Macos { .. }
        ));
    }
    for args in [
        "check --local",
        "test -- --ignored",
        "test --target aarch64-apple-darwin",
        "check --bin app",
        "check --dry-run --detach",
        "build --bin app",
        "build --out app",
        "build --bin app --out x --detach",
        "wait",
        "cancel ../bad --out out",
    ] {
        assert!(parse(args).is_err(), "accepted {args}");
    }
}

#[test]
fn only_bounded_named_inputs_and_lowercase_ids() {
    for name in [
        "",
        "-flag",
        "package/name",
        "x:test",
        "a+b",
        "x y",
        "--",
        "é",
        &"a".repeat(65),
    ] {
        assert!(!valid_name(name));
    }
    for name in ["_", "one_2-3", "0", &"x".repeat(64)] {
        assert!(valid_name(name));
    }
    let mut selection = Selection {
        package: Some("demo".into()),
        features: vec!["one".into(), "one".into()],
        dry_run: true,
        detach: false,
    };
    assert!(selection.validate(None).is_err());
    selection.features = (0..33).map(|n| n.to_string()).collect();
    assert!(selection.validate(None).is_err());
    selection.features.pop();
    selection.validate(Some("bin")).unwrap();
    assert!(selection.validate(Some("bin;arg")).is_err());
    for id in ["bad", "../outside", &"0".repeat(31), &"A".repeat(32)] {
        assert!(recover(id, Action::Status, None).is_err());
    }
    let first = fresh_id().unwrap();
    assert!(lower_hex(&first, 32));
    assert_ne!(first, fresh_id().unwrap());
}

#[test]
fn strict_states_and_stable_operation_and_digest() {
    let validate = |value| -> Result<()> {
        let job: Job = serde_json::from_value(value)?;
        job.validate(ID, Some((Operation::Test, &"a".repeat(64))))
    };
    for (field, value) in [
        ("id", json!("b".repeat(32))),
        ("source_sha256", json!("b".repeat(64))),
        ("operation", json!("check")),
        ("operation", json!("run")),
        ("schema", json!(2)),
        ("log", json!("early output")),
        ("state", json!("unknown")),
        ("exit_code", json!(0)),
        ("state", json!("succeeded")),
        ("extra", json!(true)),
    ] {
        let mut invalid = state();
        invalid[field] = value;
        assert!(validate(invalid).is_err(), "accepted invalid {field}");
    }
    let mut missing = state();
    missing.as_object_mut().unwrap().remove("exit_code");
    assert!(validate(missing).is_err());
    let mut value = state();
    for current in ["queued", "provisioning", "running", "cleaning"] {
        value["state"] = json!(current);
        validate(value.clone()).unwrap();
    }
    for (result, code) in [("succeeded", 0), ("failed", 101), ("cancelled", 130)] {
        value["state"] = json!(result);
        value["exit_code"] = json!(code);
        validate(value.clone()).unwrap();
        value["exit_code"] = json!(if code == 0 { 1 } else { 0 });
        assert!(validate(value.clone()).is_err());
    }
    value["state"] = json!("succeeded");
    value["exit_code"] = json!(0);
    value["operation"] = json!("build");
    let job: Job = serde_json::from_value(value.clone()).unwrap();
    assert!(job.validate(ID, None).is_err());
    for (size, valid) in [(0, false), (MAX_ARTIFACT, true), (MAX_ARTIFACT + 1, false)] {
        value["artifact"] = json!({"size":size,"sha256":"b".repeat(64)});
        let job: Job = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(job.validate(ID, None).is_ok(), valid);
    }
}

// One executable segment with a one-byte entry, LC_MAIN and LC_BUILD_VERSION.
// This is a parser fixture, never run on the host.
fn image() -> Vec<u8> {
    use object::macho::*;
    let mut bytes = vec![0; 153];
    for (offset, value) in [
        (0, MH_MAGIC_64),
        (4, CPU_TYPE_ARM64),
        (12, MH_EXECUTE),
        (16, 3),
        (20, 120),
        (32, LC_SEGMENT_64),
        (36, 72),
        (64, 4096),
        (80, 153),
        (88, 5),
        (92, 5),
        (104, LC_MAIN),
        (108, 24),
        (112, 152),
        (128, LC_BUILD_VERSION),
        (132, 24),
        (136, PLATFORM_MACOS),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[40..46].copy_from_slice(b"__TEXT");
    bytes
}

fn download(data: &[u8]) -> Value {
    json!({"schema":1, "id":ID, "size":data.len(), "sha256":sha256(data), "content_base64":BASE64_STANDARD.encode(data)})
}

#[test]
fn artifact_is_verified_and_installed_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app");
    let valid = image();
    let expected = Artifact {
        sha256: sha256(&valid),
        size: valid.len(),
    };
    let publish =
        |value| artifact::install(serde_json::from_value(value).unwrap(), ID, &expected, &path);
    artifact::check_destination(&path).unwrap();
    for (field, value) in [
        ("id", json!("b".repeat(32))),
        ("sha256", json!("b".repeat(64))),
        ("size", json!(0)),
        ("content_base64", json!("!".repeat(204))),
        ("content_base64", json!(BASE64_STANDARD.encode([0; 153]))),
    ] {
        let mut invalid = download(&valid);
        invalid[field] = value;
        assert!(publish(invalid).is_err());
    }
    for offset in [0, 4, 12, 136] {
        let mut invalid = valid.clone();
        invalid[offset] ^= 1;
        let metadata = Artifact {
            sha256: sha256(&invalid),
            size: invalid.len(),
        };
        assert!(
            artifact::install(
                serde_json::from_value(download(&invalid)).unwrap(),
                ID,
                &metadata,
                &path
            )
            .is_err()
        );
    }
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    publish(download(&valid)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), valid);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, symlink};
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700);
        let dangling = dir.path().join("symlink");
        symlink("missing", &dangling).unwrap();
        assert!(artifact::check_destination(&dangling).is_err());
    }
    std::fs::write(&path, "sentinel").unwrap();
    assert!(artifact::check_destination(&path).is_err());
    assert!(publish(download(&valid)).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"sentinel");
}

struct Request {
    line: String,
    body: Vec<u8>,
    metadata: Option<Value>,
}

fn client(base: &str) -> Result<Client> {
    Client::new(crate::remote_hosted::Creds::new(
        base.to_owned(),
        KEY.to_owned(),
    )?)
}

// No environment credentials, provider endpoints, other hardware or tools.
// Status zero simulates losing the reply after the server consumed the body.
fn fixture(replies: Vec<(u16, String)>) -> (Client, JoinHandle<Vec<Request>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = client(&format!("http://{}/v1", listener.local_addr().unwrap())).unwrap();
    let join = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, payload) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut stream = BufReader::new(&socket);
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            let mut headers = std::collections::HashMap::new();
            for header in stream.by_ref().lines() {
                let header = header.unwrap();
                if header.is_empty() {
                    break;
                }
                let (k, v) = header.split_once(':').unwrap();
                headers.insert(k.to_ascii_lowercase(), v.trim().to_owned());
            }
            assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
            assert_eq!(
                headers["x-justrust-client-version"],
                env!("CARGO_PKG_VERSION")
            );
            let metadata = headers.get("x-justrust-mac-job").map(|h| {
                assert_eq!(headers["content-type"], "application/octet-stream");
                serde_json::from_slice(&BASE64_STANDARD.decode(h).unwrap()).unwrap()
            });
            if metadata.is_none() {
                assert_eq!(headers["content-type"], "application/json");
            }
            if line.starts_with("GET /v1/build/macos/jobs ") {
                assert_eq!(headers["x-justrust-mac-snapshot"], "2");
            }
            let length = headers
                .get("content-length")
                .map_or(0, |s| s.parse().unwrap());
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            requests.push(Request {
                line: line.trim().to_owned(),
                body,
                metadata,
            });
            if status != 0 {
                write!(socket, "HTTP/1.1 {status} test\r\nContent-Type: application/json\r\nLocation: /never\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).unwrap();
            }
        }
        requests
    });
    (api, join)
}

#[test]
fn authenticated_request_replay_and_recovery() {
    let policy = json!({"schema":1, "snapshot":2, "target":TARGET, "provider":"nomac", "policy_sha256":"b".repeat(64)});
    let mut failed = state();
    failed["state"] = json!("failed");
    failed["exit_code"] = json!(101);
    let mut cancelled = state();
    cancelled["state"] = json!("cancelled");
    cancelled["exit_code"] = json!(130);
    let (api, server) = fixture(vec![
        (200, policy.to_string()),
        (0, String::new()),
        (202, state().to_string()),
        (200, state().to_string()),
        (200, failed.to_string()),
        (200, cancelled.to_string()),
        (200, download(&image()).to_string()),
    ]);
    let policy = api.preflight().unwrap();
    assert_eq!(policy, "b".repeat(64));
    let bytes = vec![0xfe; (3 << 20) + 1];
    let request = Submission {
        schema: 2,
        id: ID,
        operation: Operation::Test,
        package: None,
        bin: None,
        features: &["feat".into()],
        source_sha256: &"a".repeat(64),
        source_size: bytes.len(),
        policy_sha256: &policy,
    };
    let job = api.submit(&request, &bytes).unwrap();
    job.validate(ID, Some((Operation::Test, request.source_sha256)))
        .unwrap();
    let status = api.job(ID, Action::Status).unwrap();
    assert_eq!(status.state, "queued");
    for (operation, expected) in [(Action::Poll, 101), (Action::Cancel, 130)] {
        let job = api.job(ID, operation).unwrap();
        job.validate(ID, None).unwrap();
        assert_eq!(job.report(&api, None).unwrap(), expected);
    }
    api.download(ID).unwrap();
    let requests = server.join().unwrap();
    assert!(requests[1].body == bytes && requests[2].body == bytes);
    assert_eq!(requests[1].metadata, requests[2].metadata);
    assert_eq!(
        requests[1].metadata.as_ref().unwrap(),
        &json!({
            "schema":2,"id":ID,"operation":"test","package":null,"bin":null,"features":["feat"],
            "source_sha256":"a".repeat(64),"source_size":bytes.len(),"policy_sha256":policy,
        })
    );
    for (req, (method, suffix)) in requests.iter().zip([
        ("GET", String::new()),
        ("POST", String::new()),
        ("POST", String::new()),
        ("GET", format!("/{ID}")),
        ("POST", format!("/{ID}/poll")),
        ("POST", format!("/{ID}/cancel")),
        ("GET", format!("/{ID}/artifact")),
    ]) {
        assert_eq!(
            req.line,
            format!("{method} /v1/build/macos/jobs{suffix} HTTP/1.1")
        );
        if method == "GET" {
            assert!(req.body.is_empty());
        } else if !suffix.is_empty() {
            assert_eq!(req.body, b"{}");
        }
    }
}

#[test]
fn refuse_untrusted_endpoints_redirects_and_raw_error_bodies() {
    for bad in [
        "https://build.jcode.sh.invalid/v1",
        "https://example.org/v1",
        "http://127.0.0.1:8080/elsewhere",
        "http://127.0.0.1:8000/v1?q",
    ] {
        assert!(client(bad).is_err());
    }
    let api = client(crate::remote_hosted::DEFAULT_BUILD_BASE).unwrap();
    let log = api.safe_text(&format!("before\x1b[0m\r{KEY}\u{202e}\nnext"));
    assert!(!log.contains(['\x1b', '\r', '\u{202e}']));
    assert!(log.contains("[redacted]"));
    assert!(!log.contains(KEY));
    let error = json!({"error":{"code": "denied", "message":format!("{KEY} sensitive text")}});
    for (status, body) in [
        (307, error.to_string()), (403, error.to_string()), (200, error.to_string()),
        (200, "x".repeat(4097)), (200, json!({"schema":1, "snapshot":2, "target":TARGET, "provider":"other", "policy_sha256":"b".repeat(64)}).to_string()),
        (200, json!({"schema":1,"target":TARGET,"provider":"nomac","policy_sha256":"b".repeat(64)}).to_string()),
    ] {
        let (api, server) = fixture(vec![(status, body)]);
        let message = format!("{:#}", api.preflight().unwrap_err());
        assert!(!message.contains(KEY) && !message.contains("sensitive text"));
        if status != 200 { assert!(message.contains(&format!("HTTP {status}"))); }
        assert_eq!(server.join().unwrap().len(), 1);
    }
}
