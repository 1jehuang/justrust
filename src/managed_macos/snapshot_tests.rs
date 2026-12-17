use super::*;
use flate2::read::GzDecoder;
use serde_json::json;
use std::fs;

fn project() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Cargo.toml"), b"[package]").unwrap();
    fs::write(dir.path().join("Cargo.lock"), b"").unwrap();
    let listing = "100644 a 0\tCargo.toml\0\
                   100644 b 0\tCargo.lock\0";
    (dir, listing.into())
}

#[test]
fn current_regular_bytes_only_and_exact_digest() {
    let (dir, mut listing) = project();
    let root = dir.path();
    for path in [
        ".env.production",
        ".cargo/credentials.toml",
        "a/.SSH/key",
        "a/.git/config",
        "a/.aws/config",
        ".justrust/state",
        "target/generated.rs",
        "id_ed25519",
        "demo.pem",
        "nested/secret.p12",
        "x/.gnupg/foo",
        "key.key",
        "jcode-subscription.env",
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "synthetic-key").unwrap();
        listing.push_str(&format!("100644 f 0\t{path}\0"));
    }
    fs::write(root.join("not-tracked"), "synthetic-key").unwrap();
    fs::write(root.join("index-link"), "synthetic-key").unwrap();
    fs::write(root.join("submodule"), "synthetic-key").unwrap();
    fs::write(root.join("ünicode file"), [0, 0xfe]).unwrap();
    listing
        .push_str("120000 f 0\tindex-link\x00160000 f 0\tsubmodule\x00100644 d 0\tünicode file\0");
    let capture = || pack(root, Some("synthetic-key"), listing.as_bytes()).unwrap();
    let snapshot = capture();
    assert_eq!(snapshot.paths, ["Cargo.toml", "Cargo.lock", "ünicode file"]);
    let mut json = Vec::new();
    GzDecoder::new(snapshot.gzip.as_slice())
        .read_to_end(&mut json)
        .unwrap();
    assert_eq!(snapshot.expanded, json.len());
    assert_eq!(snapshot.sha256, sha256(&snapshot.gzip));
    assert_eq!(snapshot.gzip, capture().gzip);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json).unwrap(),
        json!({
            "schema":1, "files":[
                {"path":"Cargo.toml","executable":false,"data":"W3BhY2thZ2Vd"},
                {"path":"Cargo.lock","executable":false,"data":""},
                {"path":"ünicode file","executable":false,"data":"AP4="}
            ]
        })
    );
    fs::write(root.join("ünicode file"), "edited").unwrap();
    assert_ne!(snapshot.sha256, capture().sha256);
}

#[cfg(unix)]
#[test]
fn never_open_symlink_ancestors_or_send_hardlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (dir, mut listing) = project();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    fs::write(&secret, "synthetic-key").unwrap();
    symlink(&secret, dir.path().join("leaf")).unwrap();
    symlink(outside.path(), dir.path().join("parent")).unwrap();
    fs::hard_link(&secret, dir.path().join("hard")).unwrap();
    for name in ["leaf", "parent/secret", "hard", "deleted"] {
        listing.push_str(&format!("100644 f 0\t{name}\0"));
    }
    fs::set_permissions(
        dir.path().join("Cargo.toml"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let snapshot = pack(dir.path(), Some("synthetic-key"), listing.as_bytes()).unwrap();
    assert_eq!(snapshot.paths, ["Cargo.toml", "Cargo.lock"]);
    let payload: serde_json::Value =
        serde_json::from_reader(GzDecoder::new(snapshot.gzip.as_slice())).unwrap();
    assert_eq!(payload["files"][0]["executable"], true);
}

#[test]
fn path_collisions_unsafe_names_and_missing_lock_are_rejected() {
    for path in [
        "",
        "/root",
        "a//b",
        "a/./b",
        "../x",
        "x/..",
        "a:b",
        "a\\b",
        "\x1b[31m",
        "a\u{85}",
        "\u{202e}name",
        &"a".repeat(256),
    ] {
        assert!(eligible(path).is_err());
    }
    let (dir, listing) = project();
    assert!(pack(dir.path(), None, b"100644 a 0\tCargo.toml\0").is_err());
    for pair in [
        ["A", "a"],
        ["dir/a", "Dir/b"],
        ["foo", "foo/bar"],
        ["x", "x"],
    ] {
        let names = pair.map(|path| Entry {
            path,
            executable: false,
            data: String::new(),
        });
        assert!(check_names(&names).is_err());
    }
    for unsafe_entry in ["100644 f 0\t../bad", "100644 f 2\tunmerged"] {
        assert!(
            pack(
                dir.path(),
                None,
                format!("{listing}{unsafe_entry}\0").as_bytes()
            )
            .is_err()
        );
    }
}

#[test]
fn reject_embedded_credentials_and_oversize_snapshots() {
    let (dir, mut listing) = project();
    let path = dir.path().join("tracked");
    listing.push_str("100644 f 0\ttracked\0");
    let capture = || pack(dir.path(), Some("synthetic-key"), listing.as_bytes());
    for contents in ["hello synthetic-key", "-----BEGIN OPENSSH PRIVATE KEY-----"] {
        fs::write(&path, contents).unwrap();
        assert!(capture().is_err());
    }
    File::create(&path)
        .unwrap()
        .set_len((MAX_JSON / 4 * 3) as u64)
        .unwrap();
    assert!(capture().err().unwrap().to_string().contains("16 MiB"));
    let mut word = 1_u32;
    let random: Vec<_> = (0..MAX_GZIP + 65536)
        .map(|_| {
            word ^= word << 13;
            word ^= word >> 17;
            word ^= word << 5;
            word as u8
        })
        .collect();
    fs::write(&path, random).unwrap();
    assert!(capture().err().unwrap().to_string().contains("2 MiB"));
}
