//! Transfer and account isolation checks for new-checkout dictionaries.
use super::super::{
    Basis, Frame, Validation, apply_frame, available, identical_artifact, install_frame,
    is_delta_failure, mtime_of, serve_dir,
};
use super::*;
use std::io::BufRead;
use std::os::unix::fs::{FileExt, PermissionsExt, symlink};

fn open(p: &Path) -> Cache {
    Cache::open(p.join("cache"), "a".repeat(64), "app".to_owned()).unwrap()
}

#[test]
fn restrict_checkout_to_single_native_output_and_exact_family() {
    let select = |args: &str| {
        selected(
            &args
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(select("build --bin app").as_deref(), Some("app"));
    assert_eq!(
        select("build -p app --example=demo").as_deref(),
        Some("examples/demo")
    );
    for bad in [
        "test --bin app",
        "build --target wasm32-unknown-unknown --bin app",
        "build --bin app --lib",
        "build --bin app --bin other",
        "build --examples",
        "build --bin ../app",
    ] {
        assert!(select(bad).is_none(), "{bad}");
    }
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    for root in [&a, &b] {
        fs::create_dir(root).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        fs::write(root.join("Cargo.lock"), "lock").unwrap();
    }
    let same = |root: &Path| family(root, "user", "prefix", "debug", "app");
    let k = same(&a).unwrap();
    assert_eq!(same(&b).as_deref(), Some(k.as_str()));
    for (scope, prefix, profile, name) in [
        ("other", "prefix", "debug", "app"),
        ("user", "different", "debug", "app"),
        ("user", "prefix", "release", "app"),
        ("user", "prefix", "debug", "examples/app"),
    ] {
        assert_ne!(family(&b, scope, prefix, profile, name).unwrap(), k);
    }
    fs::write(b.join("Cargo.lock"), "other").unwrap();
    assert_ne!(same(&b).unwrap(), k);
    fs::remove_file(b.join("Cargo.lock")).unwrap();
    symlink(a.join("Cargo.lock"), b.join("Cargo.lock")).unwrap();
    assert!(same(&b).is_none());
}

#[test]
fn cache_pins_only_private_regular_files_and_bounds_retention() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let bad = || Cache::open(d.join("cache"), "a".repeat(64), "app".into());
    symlink(d, d.join("cache")).unwrap();
    assert!(bad().is_none());
    fs::remove_file(d.join("cache")).unwrap();
    let c = open(d);
    let partial = c.dir.join(format!("{STAGE_PREFIX}interrupted"));
    File::create_new(&partial)
        .unwrap()
        .set_modified(SystemTime::now() - MAX_AGE - Duration::from_secs(10))
        .unwrap();
    let live = c.dir.join(format!("{STAGE_PREFIX}live"));
    File::create_new(&live).unwrap();
    let entry = |key: &str, id: u8, age: Duration| {
        let path = c.dir.join(format!("{key}-{id:032x}"));
        let f = File::create_new(&path).unwrap();
        f.set_len(stream::MIN_SIZE).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
        path
    };
    let expired = entry(&"e".repeat(64), 1, MAX_AGE + Duration::from_secs(1));
    let older = entry(&c.family, 2, Duration::from_secs(50));
    let newer = entry(&c.family, 3, Duration::from_secs(1));
    let link = c.dir.join(format!("{}-{:032x}", c.family, 4));
    symlink(&newer, &link).unwrap();
    let pin = open(d);
    assert!(!partial.exists() && live.exists());
    assert_eq!(pin.offer.previous.unwrap(), format!("{:032x}", 3));
    assert!(!expired.exists() && !older.exists() && newer.exists());
    assert!(trim(&c.dir, Some(&c.family), 1).is_none());
    assert!(!newer.exists() && link.is_symlink());
    assert_eq!(
        pin.pinned.unwrap().file.metadata().unwrap().len(),
        stream::MIN_SIZE
    );
    fs::set_permissions(&c.dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(bad().is_none());
}

#[test]
fn worker_bounds_unclaimed_tickets_without_evicting_normal_snapshots() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let sent = temp.path();
    let now = SystemTime::now();
    let mut links = Vec::new();
    for n in 1..=5 {
        let offer = Offer {
            name: "app".to_owned(),
            previous: None,
            next: format!("{n:032x}"),
        };
        let snap = sent.join(format!("path-{n}"));
        let f = File::create_new(&snap)?;
        f.set_len(prediction::MAX_V2)?;
        f.set_modified(now - Duration::from_secs(10 - n))?;
        offer.publish(sent, &snap);
        links.push(offer.path(sent, &offer.next));
    }
    assert!(!links[0].exists());
    assert!(links[1..].iter().all(|p| p.is_file()));
    assert!(sent.join("path-1").exists());
    Ok(())
}

fn header(input: &mut &[u8]) -> Frame {
    let mut line = String::new();
    input.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn fresh_checkout_receives_exact_bytes_after_original_was_removed() -> Result<()> {
    let size = stream::MIN_SIZE + 3;
    if !available() || !delta_memory_available(size) {
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    let d = tmp.path();
    let sent = d.join("sent");
    let one = d.join("one");
    let two = d.join("two");
    for path in [&sent, &one, &two] {
        fs::create_dir(path)?;
        if path != &sent {
            fs::copy("/bin/true", path.join("app"))?;
            File::options()
                .write(true)
                .open(path.join("app"))?
                .set_len(size)?;
        }
    }
    let transfer = |root: &Path, cache: &Cache| -> Result<Vec<u8>> {
        let req = Request {
            cwd: root.display().to_string(),
            args: ["build", "--bin", "app"].map(String::from).into(),
            start: 0.,
            have: vec![],
            test_run: None,
            anchors: true,
            stream_full_v1: true,
            prediction_v1: true,
            prediction_v2: true,
            large_prediction_v2: true,
            checkout_v1: Some(cache.offer.clone()),
        };
        let mut out = Vec::new();
        serve_dir(root, &req, &sent, &mut out)?;
        Ok(out)
    };
    let cold = open(d);
    let raw = transfer(&one, &cold)?;
    let mut input = raw.as_slice();
    assert!(matches!(header(&mut input), Frame::Hello { .. }));
    let full = header(&mut input);
    assert!(matches!(
        full,
        Frame::File {
            checkout_v1: true,
            patch: false,
            len: stream::TAG,
            ..
        }
    ));
    assert!(validate(&full, None).is_err());
    assert!(validate(&full, Some(&cold))?.is_none());
    let chunks = stream::Chunks::new(&mut input, size)?;
    let first = install_frame(
        d,
        "first",
        0o755,
        size,
        None,
        chunks.take(stream::TAG),
        Validation::NativeBuild,
    )?;
    assert_eq!(header(&mut input), Frame::End);
    assert!(identical_artifact(&one.join("app"), &first.path)?);
    // A same-size concurrent install replaces the destination before we
    // record provenance or copy the dictionary. Neither may reopen it.
    let verified = mtime_of(&first.path.metadata()?);
    let replacement = d.join("replacement");
    let f = File::create_new(&replacement)?;
    f.set_len(size)?;
    f.set_modified(SystemTime::now() - Duration::from_secs(60))?;
    fs::rename(replacement, &first.path)?;
    let record = first.record("original".into());
    assert_eq!(record.mtime, verified);
    assert_ne!(record.mtime, mtime_of(&first.path.metadata()?));
    cold.remember(first.file, size).context("remember basis")?;
    fs::remove_file(&first.path)?;
    let warm = open(d);
    let pin = warm.pinned.as_ref().unwrap();
    // A private dictionary must not inherit the executable's permissions.
    // Normalize the disposable original, not the pin, for the mode-aware comparison.
    fs::set_permissions(one.join("app"), fs::Permissions::from_mode(0o600))?;
    assert!(identical_artifact(&one.join("app"), &pin.path)?);
    fs::remove_dir_all(one)?;
    assert_eq!(
        warm.offer.previous.as_deref(),
        Some(cold.offer.next.as_str())
    );
    // Even identical bytes MUST be returned for a new destination, never a skip.
    let same = transfer(&two, &warm)?;
    let mut input = same.as_slice();
    header(&mut input);
    let Frame::File {
        checkout_v1: true,
        prediction_v2: true,
        patch: true,
        len,
        ..
    } = header(&mut input)
    else {
        panic!("missing v2 recipe for identical checkout")
    };
    assert!(!cold.offer.path(&sent, &cold.offer.next).exists());
    // Corrupt the offered pin in place. Refuse the install, drop the bad
    // ticket and allow retry_full to take the ordinary full transfer.
    File::options()
        .write(true)
        .open(&pin.path)?
        .write_all_at(b"bad", 0)?;
    fs::write(d.join("second"), "keep")?;
    let err = apply_frame(
        d,
        "second",
        0o755,
        size,
        Some(Basis::Checkout(pin)),
        (&mut input).take(len),
        Validation::NativeBuild,
    )
    .unwrap_err();
    assert!(is_delta_failure(&err) && format!("{err:#}").contains("checksum"));
    assert_eq!(fs::read(d.join("second"))?, b"keep");
    assert!(!pin.path.exists() && open(d).pinned.is_none());
    // Recreate the known-good identical pair for the changed-build case.
    warm.remember(File::open(two.join("app"))?, size)
        .context("remember identical basis")?;
    let old_id = warm.offer.next;
    let warm = open(d);
    assert_eq!(warm.offer.previous.as_deref(), Some(old_id.as_str()));
    File::options()
        .write(true)
        .open(two.join("app"))?
        .write_all_at(b"end", size - 3)?;
    let raw = transfer(&two, &warm)?;
    let mut input = raw.as_slice();
    header(&mut input);
    let mut frame = header(&mut input);
    assert!(is_delta_failure(
        &validate(&frame, Some(&cold)).unwrap_err()
    ));
    let basis = validate(&frame, Some(&warm))?.unwrap();
    let Frame::File {
        len,
        checkout_v1: true,
        prediction_v2: true,
        patch: true,
        ..
    } = frame
    else {
        panic!("expected a v2 recipe")
    };
    let pinned = trim(&warm.dir, Some(&warm.family), 0);
    assert!(pinned.is_none());
    let next = apply_frame(
        d,
        "second",
        0o755,
        size,
        Some(Basis::Checkout(basis)),
        (&mut input).take(len),
        Validation::NativeBuild,
    )?;
    assert_eq!(header(&mut input), Frame::End);
    assert!(identical_artifact(&two.join("app"), &next)?);
    if let Frame::File { ref mut name, .. } = frame {
        *name = "elsewhere".into();
    }
    assert!(validate(&frame, Some(&warm)).is_err());
    assert!(!warm.offer.path(&sent, &old_id).exists());
    let raw = transfer(&two, &warm)?;
    let mut input = raw.as_slice();
    header(&mut input);
    assert!(matches!(
        header(&mut input),
        Frame::File {
            patch: false,
            len: stream::TAG,
            ..
        }
    ));
    Ok(())
}
