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

const XCODE_PROJECT: &str = "Demo App.xcodeproj";
const PBX: &str = "Demo App.xcodeproj/project.pbxproj";
const KEY: &str = "synthetic-xcode-key";

fn git(root: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    cmd.current_dir(root).env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    let status = cmd
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_ALLOW_PROTOCOL", "")
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn xcode_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(XCODE_PROJECT)).unwrap();
    fs::write(root.join(PBX), "project").unwrap();
    fs::write(root.join("main.swift"), "staged").unwrap();
    git(root, &["init", "-q", "--template="]);
    git(root, &["add", "-f", "."]);
    dir
}

#[test]
fn xcode_omits_user_state_signing_material_and_ignored_files_before_reading() {
    let dir = xcode_project();
    let root = dir.path();
    for path in [
        "build/DerivedData/generated",
        "Demo App.xcodeproj/xcuserdata/user/breakpoints",
        "view.XCUSERSTATE",
        "signing/Dev.mobileprovision",
        "signing/Store.provisionprofile",
        "login.keychain-db",
        "signing/auth.p8",
        "signing/key.p12",
        "credentials.json",
        ".env.local",
        "private/config",
        "src/local.tmp",
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, KEY).unwrap();
    }
    git(root, &["add", "-f", "."]);
    fs::write(root.join("untracked"), KEY).unwrap();
    let policy = root.join(".justrustignore");
    fs::write(&policy, "/private/\n*.tmp\n").unwrap();
    let snapshot = || xcode(root, XCODE_PROJECT, Some(KEY)).unwrap();
    let initial = snapshot();
    assert_eq!(initial.paths, [PBX, "main.swift"]);
    assert_eq!(initial.sha256, sha256(&initial.gzip));
    let clean = xcode_project();
    assert_eq!(
        initial.gzip,
        xcode(clean.path(), XCODE_PROJECT, None).unwrap().gzip
    );
    fs::write(root.join("main.swift"), "working").unwrap();
    let edited = snapshot();
    assert_ne!(edited.sha256, initial.sha256);
    let payload: serde_json::Value =
        serde_json::from_reader(GzDecoder::new(edited.gzip.as_slice())).unwrap();
    assert_eq!(
        payload["files"][1]["data"],
        BASE64_STANDARD.encode("working")
    );
    git(root, &["add", "-f", ".justrustignore"]);
    assert_eq!(snapshot().paths, [".justrustignore", PBX, "main.swift"]);
}

#[test]
fn only_xcode_accepts_a_project_without_cargo_and_requires_its_own_manifest() {
    let dir = xcode_project();
    let root = dir.path();
    assert!(xcode(root, XCODE_PROJECT, None).is_ok());
    let err = capture(root, None).err().unwrap().to_string();
    assert!(err.contains("Cargo.toml") && err.contains("Cargo.lock"));
    let listing = tracked(root, "support snapshots").unwrap();
    assert!(visit(root, &listing, "support", |_| true, |_, _, _| Ok(())).is_err());
    for name in [
        "Demo App.xcworkspace",
        ".xcodeproj",
        "../Demo App.xcodeproj",
        "./Demo App.xcodeproj",
        "sub/Demo App.xcodeproj",
        "/Demo App.xcodeproj",
        "sub\\Demo App.xcodeproj",
        "-flag.xcodeproj",
        "bad\nname.xcodeproj",
    ] {
        let err = xcode(root, name, None).err().unwrap().to_string();
        assert!(err.contains("single .xcodeproj"), "{err}");
    }
    fs::create_dir(root.join("Other.xcodeproj")).unwrap();
    fs::write(root.join("Other.xcodeproj/project.pbxproj"), "untracked").unwrap();
    assert!(xcode(root, "Other.xcodeproj", None).is_err());
    let policy = root.join(".justrustignore");
    fs::write(&policy, PBX).unwrap();
    let snapshot = || xcode(root, XCODE_PROJECT, None);
    assert!(
        snapshot()
            .err()
            .unwrap()
            .to_string()
            .contains("project.pbxproj")
    );
    fs::write(&policy, [0xff]).unwrap();
    assert!(snapshot().is_err());
    File::create(&policy)
        .unwrap()
        .set_len(MAX_IGNORE as u64 + 1)
        .unwrap();
    assert!(snapshot().is_err());
    fs::remove_file(policy).unwrap();
    fs::remove_file(root.join(PBX)).unwrap();
    assert!(snapshot().is_err());
}

#[test]
fn xcode_rejects_credentials_and_invalid_or_colliding_paths() {
    let dir = xcode_project();
    let root = dir.path();
    for data in [KEY, "-----BEGIN PRIVATE KEY-----"] {
        fs::write(root.join("main.swift"), data).unwrap();
        let err = xcode(root, XCODE_PROJECT, Some(KEY))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("credential") && !err.contains(data));
    }
    // Inject invalid index records portably, including on case-insensitive hosts.
    let pack = |listing: &[u8]| {
        pack_project(
            root,
            None,
            listing,
            Project::Xcode {
                manifest: PBX,
                rules: "",
            },
        )
    };
    let valid = format!("100644 a 0\t{PBX}\0");
    let mut invalid = valid.as_bytes().to_vec();
    invalid.extend_from_slice(b"100644 f 0\tbad\xff\0");
    assert!(pack(&invalid).err().unwrap().to_string().contains("UTF-8"));
    assert!(
        pack(valid.repeat(2).as_bytes())
            .err()
            .unwrap()
            .to_string()
            .contains("duplicate")
    );
}

#[cfg(unix)]
#[test]
fn xcode_never_follows_linked_project_manifest_or_exclusions() {
    use std::os::unix::fs::symlink;
    let dir = xcode_project();
    let root = dir.path();
    let external = tempfile::tempdir().unwrap();
    let file = external.path().join("project.pbxproj");
    fs::write(&file, "external").unwrap();
    let snapshot = || xcode(root, XCODE_PROJECT, None);
    for path in [root.join(".justrustignore"), root.join(PBX)] {
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
        symlink(&file, &path).unwrap();
        assert!(snapshot().is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&file, &path).unwrap();
        assert!(snapshot().is_err());
        fs::remove_file(path).unwrap();
    }
    fs::remove_dir(root.join(XCODE_PROJECT)).unwrap();
    symlink(external.path(), root.join(XCODE_PROJECT)).unwrap();
    assert!(snapshot().is_err());
}
