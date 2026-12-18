use super::*;
use clap::Parser;
use serde_json::json;

#[test]
fn destination_never_treats_options_or_relay_names_as_ssh_hosts() {
    assert_eq!(Destination::parse("hosted").unwrap(), Destination::Hosted);
    assert_eq!(Destination::parse("local").unwrap(), Destination::Local);
    assert_eq!(
        Destination::parse("ssh:dev@my-mac.local").unwrap(),
        Destination::Ssh("dev@my-mac.local".into())
    );
    for s in [
        "",
        "linux",
        "ssh:",
        "ssh:-oProxyCommand=x",
        "ssh:-oProxyCommand",
        "ssh:dev@-oX",
        "ssh:root@mac",
        "ssh:foo@bar@host",
        "ssh:host:22",
        "ssh:mac;pwd",
        "ssh:my mac",
        "ssh:me@macos-ssh.jcode.sh",
        "ssh:MACOS-SSH.JCODE.SH.",
        "ssh:host\n",
    ] {
        assert!(Destination::parse(s).is_err(), "{s:?}");
    }
}

#[test]
fn native_receipts_are_bound_to_the_exact_request_and_output() {
    let req = b"run1";
    let response = |id: &[u8], bytes: &[u8]| {
        let r = json!({"schema":1,"request":hash(id),"size":bytes.len(),"sha256":hash(bytes)});
        let mut data = format!("{r}\n").into_bytes();
        data.extend_from_slice(bytes);
        data
    };
    let validate = |data: &[u8], image| transport::receive(data, req, ARM, image);
    let mut receipt = response(req, &[]);
    assert!(validate(&receipt, false).unwrap().is_empty());
    assert!(validate(&receipt, true).is_err());
    assert!(validate(&response(b"other", &[]), false).is_err());
    let bogus = response(req, b"not an executable");
    assert!(validate(&bogus, true).is_err());
    assert!(validate(&bogus, false).is_err());
    assert!(validate(&bogus[..bogus.len() - 1], true).is_err());
    receipt.push(0);
    assert!(validate(&receipt, false).is_err());
    assert!(validate(&vec![0; 65537], false).is_err());
}

#[test]
fn commands_do_not_admit_arbitrary_linker_signing_or_xcode_options() {
    let parse = |args: &[&str]| {
        crate::Cli::try_parse_from(
            ["justrust", "macos-link"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .is_ok()
    };
    assert!(parse(&[
        "build", "--bin", "app", "--out", "output", "--ad-hoc", "--verify", "--run"
    ]));
    assert!(parse(&[
        "test",
        "--lib",
        "--filter",
        "test_name",
        "--mac",
        "local"
    ]));
    assert!(parse(&["probe", "enclave"]));
    assert!(parse(&[
        "xcode",
        "--project",
        "Tool.xcodeproj",
        "--scheme",
        "Tool",
        "--dry-run"
    ]));
    for args in [
        &["build", "--bin", "app", "--out", "x", "--identity", "key"][..],
        &["build", "--bin", "app", "--out", "x", "--linux-first"],
        &["prepare", "--bin", "app", "--linux-first"],
        &["test", "--", "--help"],
        &["native", "--input", "myapp", "--run"],
        &[
            "native",
            "--input",
            "myapp",
            "--sha256",
            "a",
            "--run",
            "--developer-id",
            "app",
        ],
        &["xcode", "--project", "Tool.xcodeproj", "--scheme", "Tool"],
        &[
            "xcode",
            "--project",
            "Tool.xcodeproj",
            "--scheme",
            "Tool",
            "--sha256",
            "a",
            "--dry-run",
        ],
    ] {
        assert!(!parse(args), "{args:?}");
    }
}
