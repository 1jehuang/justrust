//! Offline, synthetic replay formats and trust boundaries. No account or worker access.
use super::*;
use crate::remote_checkpoint::digest;
use pack::{Bundle, Pack};
use serde_json::json;
use std::fs;

fn words(line: &str) -> Vec<String> {
    line.split_ascii_whitespace().map(String::from).collect()
}

fn recipe() -> Recipe {
    let mut recipe = Recipe::new("linux", words("check --locked"), BTreeMap::new());
    recipe.roots = vec![".".into()];
    recipe.cwd = ".".into();
    recipe.files = 1;
    recipe.bytes = 3;
    recipe
}

// Construct format fixtures independently of the production encoder, so a
// corrupt inner record still gets a valid outer checksum.
fn raw(r: &Recipe, entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut out = b"JRR1".to_vec();
    let header = serde_json::to_vec(r).unwrap();
    out.extend((header.len() as u32).to_be_bytes());
    out.extend(header);
    for &(name, mode, data) in entries {
        out.extend((name.len() as u16).to_be_bytes());
        out.extend(name.as_bytes());
        out.extend(mode.to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(digest(data).as_bytes());
        out.extend(data);
    }
    out
}
fn packed(bytes: &[u8]) -> Pack {
    let data = zstd::bulk::compress(bytes, 1).unwrap();
    let sha = digest(&data);
    Pack::checked(data, sha).unwrap()
}
fn decode(data: &[u8]) -> Result<Bundle> {
    Bundle::decode(vec![packed(data)], "", None)
}

#[test]
fn checks_both_hashes_counts_lengths_modes_and_format() {
    let good = raw(&recipe(), &[("src/lib.rs", 0o644, b"abc")]);
    assert!(decode(&good).is_ok());
    assert!(Pack::checked(good.clone(), digest(b"no")).is_err());
    assert!(Bundle::decode(vec![], "", None).is_err());
    assert!(Bundle::decode(vec![packed(&good)], "", Some("stable")).is_err());
    for end in [0, 3, 5, 7, 10, good.len() - 1] {
        assert!(decode(&good[..end]).is_err());
    }
    for i in [0, 4, good.len() - 1, good.len() - 4] {
        let mut damaged = good.clone();
        damaged[i] ^= 1;
        assert!(decode(&damaged).is_err());
    }
    let bad = Pack::checked(b"bad zstd".to_vec(), digest(b"bad zstd")).unwrap();
    assert!(Bundle::decode(vec![bad], "", None).is_err());
    assert!(decode(&raw(&recipe(), &[("lib.rs", 0o4755, b"abc")])).is_err());
    let mut input = recipe();
    input.files = 2;
    assert!(decode(&raw(&input, &[("a", 0, b"abc")])).is_err());
    input.files = 1;
    input.bytes = 4;
    assert!(decode(&raw(&input, &[("a", 0, b"abc")])).is_err());
}

#[test]
fn traversal_case_collisions_and_credential_paths_are_not_materialized() {
    for name in [
        "",
        ".",
        "..",
        "a/..",
        "a//b",
        "/root",
        "C:/drive",
        "a\\b",
        "a/./b",
        "x\ny",
        "bad. ",
        ".GiT/config",
        "target/a",
        ".aws/config",
        "nested/.cargo/credentials.toml",
        "a/.env.dev",
        ".netrc",
        "a/key.pem",
        "id_rsa",
        "secrets.json",
    ] {
        assert!(
            decode(&raw(&recipe(), &[(name, 0o644, b"abc")])).is_err(),
            "{name:?}"
        );
    }
    let mut r = recipe();
    r.files = 2;
    for (x, y) in [
        ("a", "a"),
        ("a", "a/b"),
        ("Foo/a", "foo/b"),
        ("Cargo.toml", "cargo.toml"),
    ] {
        assert!(decode(&raw(&r, &[(x, 0o600, b"ab"), (y, 0o600, b"c")])).is_err());
    }
    r.roots = words("first sibling");
    r.cwd = "first/sub".into();
    assert!(
        decode(&raw(
            &r,
            &[("first/a", 0o600, b"ab"), ("sibling2/b", 0o600, b"c")]
        ))
        .is_err()
    );
    r.cwd = "elsewhere".into();
    assert!(r.validate("").is_err());
    r.cwd = "first".into();
    r.roots = words("first first/child");
    assert!(r.validate("").is_err());
}

#[test]
fn secrets_fail_closed_in_content_controls_and_filenames() {
    for value in [
        concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----\nabc"),
        concat!("token = '", "examplecredential0123456789'"),
        concat!("https://", "user:password@example.invalid"),
        concat!("github_pat_", "syntheticexample0000"),
        concat!("jck_test_", "demonstration0000000"),
    ] {
        assert!(pack::sensitive(value.as_bytes(), ""));
    }
    let mut r = recipe();
    r.env
        .insert("RUSTFLAGS".into(), "--cfg=private-example".into());
    assert!(r.validate("private-example").is_err());
    for (name, content) in [
        ("private-example.rs", "abc"),
        ("main.rs", "private-example"),
    ] {
        let mut r = recipe();
        r.bytes = content.len() as u64;
        let body = raw(&r, &[(name, 0o644, content.as_bytes())]);
        assert!(Bundle::decode(vec![packed(&body)], "private-example", None).is_err());
    }
    assert!(!pack::sensitive(b"[dependencies]\nserde = \"1\"", ""));
}

#[test]
fn recipe_is_a_wire_subset_not_a_credential_or_login_snapshot() {
    let mut env = BTreeMap::new();
    for key in [
        "JCODE_API_KEY",
        "HOME",
        "RUSTC_WRAPPER",
        "JUSTRUST_BUILD_BASE",
        "JUSTRUST_REMOTE",
        "JCODE_SESSION_ID",
        "JUSTRUST_SLOT_SESSION",
        "JUSTRUST_CLIENT_CARGO_HOME",
        "JUSTRUST_PEER_SOCK",
        crate::remote_session::SOURCE_ID,
        "CARGO_REGISTRIES_CRATES_IO_TOKEN",
    ] {
        env.insert(key.into(), "not-forwarded".into());
    }
    for (name, value) in [
        ("RUSTFLAGS", "--cfg=abc"),
        ("RUSTUP_TOOLCHAIN", "1.101.0"),
        (crate::remote_proto::CLIENT_UMASK, "0027"),
        ("CARGO_NET_OFFLINE", "true"),
    ] {
        env.insert(name.into(), value.into());
    }
    let mut r = recipe();
    r.env = controls(&env);
    assert_eq!(r.env.len(), 4);
    assert!(r.validate("").is_ok());
    assert!(!serde_json::to_string(&r).unwrap().contains("not-forwarded"));
    for key in [
        "JCODE_API_KEY",
        "JUSTRUST_REMOTE",
        "JUSTRUST_SLOT_SESSION",
        "JUSTRUST_CLIENT_UMASK",
        "RUSTUP_AUTO_INSTALL",
        "CARGO_BUILD_RUSTC_WRAPPER",
    ] {
        let mut altered = r.clone();
        altered.env.insert(key.into(), "invalid".into());
        assert!(altered.validate("").is_err(), "{key}");
    }
}

#[test]
fn only_compile_commands_and_relocatable_paths() {
    for line in [
        "",
        "support stop",
        "replay id",
        "publish",
        "login",
        "test --doc",
        "build --config=custom.toml",
        "check -Zbuild-std",
        "build --manifest-path ../Cargo.toml",
        "build --manifest-path=/absolute/Cargo.toml",
        "check --manifest-path --config",
        "build --target-dir=target/../other",
        "build --local",
        "rustc -- @args",
        "clippy -- --out-dir=/outside",
        "check -C/tmp",
        "check --token=confidential",
    ] {
        assert!(compile_args(&words(line)).is_err(), "{line}");
    }
    let line = "clippy --locked --manifest-path=sub/Cargo.toml -- -D warnings";
    assert_eq!(compile_args(&words(line)).unwrap(), words(line));
    let mut r = Recipe::new(
        "linux",
        words("test --lib -- --secret do-not-keep"),
        Default::default(),
    );
    assert_eq!(r.args, words("test --lib"));
    r.args = compile_args(&r.args).unwrap();
    assert_eq!(r.args, words("test --no-run --lib"));
    assert_eq!(compile_args(&r.args).unwrap(), r.args);
    assert_eq!(
        compile_args(&words("run --bin foo -- secret")).unwrap(),
        words("build --bin foo")
    );
}

#[test]
fn compiler_receipts_only_accept_immutable_identities() {
    for id in [
        "",
        "stable",
        "nightly",
        "../../tool",
        "rustup-stable",
        "1.2.3\n",
        "jr-ABCDEF1",
        "1.2.12345",
        "jr-abcdefg",
    ] {
        assert!(recipe().pin(Some(id)).is_err(), "{id}");
    }
    for id in ["1.100.0", "nightly-2026-01-01", "jr-0123456789abcdef"] {
        let mut r = recipe();
        r.pin(Some(id)).unwrap();
        assert_eq!(r.env["JUSTRUST_TOOLCHAIN"], id);
        assert_eq!(r.env["JUSTRUST_TOOLCHAIN_REQUIRED"], "1");
    }
    let mut r = recipe();
    r.pin(Some("rustup-1.101.0")).unwrap();
    assert_eq!(r.env["RUSTUP_TOOLCHAIN"], "1.101.0");
    assert!(!r.env.contains_key("JUSTRUST_TOOLCHAIN"));
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("rustc-release");
    for s in ["1.101.0", "nightly", "1.2.3\n", "1.110.0-not-a-release"] {
        fs::write(&release, s).unwrap();
        let data = crate::remote_proto::pack_run_files(dir.path(), true);
        assert_eq!(
            observed_release(&data).as_deref(),
            stable_release(s).then_some(s)
        );
        assert!(observed_release(&data[..5]).is_none());
    }
}

#[test]
fn bound_indices_cannot_alias_accounts_runs_or_parts() {
    for id in [
        "",
        "-x",
        "a/b",
        "a%2fb",
        "a?x",
        "a.b",
        "a#b",
        "x\n",
        &"x".repeat(129),
    ] {
        assert!(!api::valid_id(id));
    }
    let id = "20261231-120000000-12345";
    assert!(api::valid_id(id));
    let part = (digest(b"part"), 17);
    for parts in [
        vec![],
        vec![part.clone(); 2],
        vec![("A".repeat(64), 1)],
        vec![(part.0.clone(), 0)],
        vec![(part.0.clone(), (48 << 20) + 1)],
        (0..22).map(|i| (format!("{i:064x}"), 48 << 20)).collect(),
        (0..257).map(|i| (format!("{i:064x}"), 1)).collect(),
    ] {
        assert!(api::check_parts(&parts).is_err());
    }
    let now = crate::paths::now() as u64;
    let mut index: api::Index =
        serde_json::from_value(json!({"run_id":id,"schema":1,"expires_at":now+60,"parts":[part]}))
            .unwrap();
    index.validate(id).unwrap();
    assert!(index.validate("other").is_err());
    index.expires_at = now;
    assert!(index.validate(id).is_err());
    index.expires_at = now + 9 * 86400;
    assert!(index.validate(id).is_err());
    let mut r = recipe();
    r.files = 150001;
    assert!(r.validate("").is_err());
    r.files = 1;
    r.bytes = (2 << 30) + 1;
    assert!(r.validate("").is_err());
}

#[test]
fn frozen_transfer_does_not_rediscover_or_accept_changed_files() -> Result<()> {
    let mut r = recipe();
    r.files = 3;
    r.bytes = 10;
    let b = decode(&raw(
        &r,
        &[
            (".gitignore", 0o644, b"*"),
            ("Cargo.lock", 0o644, b"lock"),
            ("run.sh", 0o755, b"hello"),
        ],
    ))?;
    let files = b.manifest("")?;
    let (temp, root) = b.materialize("")?;
    fs::write(root.join("extra"), "unrelated")?;
    let mut seen = vec![];
    pack::read_files(&files, &root, |name, mode, data| {
        seen.push((name.to_owned(), mode, data.to_vec()));
        Ok(())
    })?;
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[1].0, "Cargo.lock");
    assert_eq!(seen[2].1, 0o755);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&root)?.permissions().mode() & 0o777, 0o700);
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o644))?;
        assert!(pack::read_files(&files, &root, |_, _, _| Ok(())).is_err());
    }
    fs::write(root.join("Cargo.lock"), "edit")?;
    assert!(pack::read_files(&files, &root, |_, _, _| Ok(())).is_err());
    temp.close()?;
    assert!(!root.exists());
    let (_fresh, root) = b.materialize("")?;
    assert_eq!(fs::read(root.join("Cargo.lock"))?, b"lock");
    assert!(!root.join("extra").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn freeze_sibling_roots_hash_checks_and_no_link_following() -> Result<()> {
    use crate::remote_sync::{Manifest, Stamp};

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let app = base.join("app");
    let dep = base.join("dep");
    let rel = PathBuf::from("lib.rs");
    for dir in [&app, &dep] {
        fs::create_dir_all(dir)?;
        fs::write(dir.join(&rel), b"abc")?;
        crate::sys::set_mode(&dir.join(&rel), 0o644)?;
    }
    let manifest = Manifest::from([(
        rel.clone(),
        Stamp {
            mtime_ns: 0,
            size: 3,
            mode: 0o644,
        },
    )]);
    let hashes = BTreeMap::from([(rel.clone(), digest(b"abc"))]);
    let roots = [
        Root {
            path: &app,
            manifest: &manifest,
            hashes: &hashes,
        },
        Root {
            path: &dep,
            manifest: &manifest,
            hashes: &hashes,
        },
    ];
    let freeze = || {
        Bundle::synced(
            Recipe::new("linux", words("build"), Default::default()),
            &app,
            &roots,
            "",
        )
    };
    let b = freeze()?;
    assert_eq!(b.index(), freeze()?.index());
    let b = Bundle::decode(b.packs, "", None)?;
    let (_tree, cwd) = b.materialize("")?;
    assert!(cwd.ends_with("app"));
    assert_eq!(fs::read(cwd.join("../dep/lib.rs"))?, b"abc");
    fs::write(app.join(&rel), b"def")?;
    assert!(freeze().is_err());
    fs::remove_file(app.join(&rel))?;
    std::os::unix::fs::symlink(dep.join(&rel), app.join(&rel))?;
    assert!(freeze().is_err());
    Ok(())
}

#[test]
fn windows_uses_only_the_serialized_source_and_portable_arguments() -> Result<()> {
    let mut v = json!({"args":["test","--target",crate::remote_windows::TARGET,"--","token"],"cwd":"pkg","env":{"RUSTFLAGS":"--cfg=original"},"files":[{"path":"pkg/Cargo.toml","data":"YWJj"}]});
    let b = Bundle::windows(&v, "")?;
    let b = Bundle::decode(b.packs, "", None)?;
    assert_eq!(b.recipe.platform, "windows");
    assert_eq!(b.recipe.files, 1);
    assert_eq!(b.recipe.env["RUSTFLAGS"], "--cfg=original");
    let again = compile_args(&b.recipe.args)?;
    assert_eq!(
        crate::remote_windows::native_args("test", &again[1..])?,
        again
    );
    assert!(!again.contains(&"token".into()));
    let (_temp, cwd) = b.materialize("")?;
    assert_eq!(fs::read(cwd.join("Cargo.toml"))?, b"abc");
    v["files"][0]["data"] = json!("invalid");
    assert!(Bundle::windows(&v, "").is_err());
    v["files"][0] = json!({"path":"../outside","data":"YWJj"});
    assert!(Bundle::windows(&v, "").is_err());
    Ok(())
}

#[test]
fn local_control_frame_cannot_be_confused_with_a_capture_request() -> Result<()> {
    assert!(Transfer::parse(&[])?.is_none());
    assert!(Transfer::parse(digest(b"scope").as_bytes())?.is_none());
    assert!(Transfer::parse(b"not a manifest").is_err());
    let mut json = json!({"scope":digest(b"scope"),"retain":false,"cwd":".","roots":["."],"files":{"Cargo.toml":[420,3,digest(b"abc")]}});
    assert_eq!(
        Transfer::parse(&serde_json::to_vec(&json)?)?.unwrap().len(),
        1
    );
    json["command"] = json!("launch");
    assert!(Transfer::parse(&serde_json::to_vec(&json)?).is_err());
    Ok(())
}
