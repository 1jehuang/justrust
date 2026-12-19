//! Hosted resident selection is a performance hint only. Cargo still decides
//! freshness and builds every requested target in either mode.

use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(super) fn eligible(cwd: &Path, args: &[String], env: &[(String, String)]) -> bool {
    let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let mode = get("JUSTRUST_CARGO_RESIDENT");
    if get("JUSTRUST_CARGO_RESIDENT_DIR").is_some()
        || matches!(mode, Some("0" | "off" | "false" | "no"))
    {
        return false;
    }
    let target = if let Some(dir) = get("CARGO_TARGET_DIR") {
        cwd.join(dir)
    } else {
        let Some(root) = cwd
            .ancestors()
            .find(|d| d.join("Cargo.lock").is_file())
            .or_else(|| cwd.ancestors().find(|d| d.join("Cargo.toml").is_file()))
        else {
            return false;
        };
        root.join("target")
    };
    let debug = target.join("debug");
    if !debug.is_dir()
        && !target.join("release").is_dir()
        && !(get("CARGO_TARGET_DIR").is_none() && target.join("justrust-slots").is_dir())
    {
        return false;
    }
    if args.first().is_none_or(|s| s != "test")
        || matches!(mode, Some("1" | "on" | "true" | "yes" | "serial"))
    {
        return true;
    }
    test_candidate(&target, &args[1..])
}

fn test_candidate(target: &Path, args: &[String]) -> bool {
    // A prior check or an unrelated package's test is not a warm test build.
    // Do not start one resident process per linked workspace library: none
    // of those can park, and taking the native route bypasses the depcache.
    let mut package = None;
    let mut lib = false;
    let mut standard = true;
    let mut iter = args.iter().map(String::as_str).take_while(|a| *a != "--");
    while let Some(arg) = iter.next() {
        let name = match arg {
            "--workspace" | "--all" | "--all-targets" | "--tests" => return false,
            "--lib" => {
                lib = true;
                continue;
            }
            "-p" | "--package" => iter.next(),
            // remote_build::compile_only_args adds the JSON flag for --no-run.
            "--locked"
            | "--no-run"
            | "--offline"
            | "--frozen"
            | "--quiet"
            | "-q"
            | "--no-fail-fast"
            | "--message-format=json-render-diagnostics" => continue,
            a if a.starts_with("--package=") => a.strip_prefix("--package="),
            a if a.starts_with("-p") => a.strip_prefix("-p"),
            // Keep other profiles, custom target dirs and selectors unchanged
            // for a single package. A broad selection always wins, in any order.
            a if a.starts_with('-') => {
                standard = false;
                continue;
            }
            _ => continue,
        };
        if package.is_some() {
            return false;
        }
        package = name;
    }
    let Some(pkg) = package.filter(|p| standard && lib && simple_name(p)) else {
        return true;
    };
    let debug = target.join("debug");
    if debug.join(".fingerprint").is_dir() {
        return true;
    }
    // The recorder picks a slot *after* this decision. Do not demote an
    // existing private edit loop just because the shared target is cold.
    // An empty slots directory is normal on non-reflink hosts.
    warm_lib(&debug.join("build"), pkg) != Some(false)
        || entries(&target.join("justrust-slots"), 32).is_none_or(|slots| {
            slots
                .iter()
                .any(|s| s.path().join("debug/build").join(pkg).is_dir())
        })
}

fn simple_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

// Never decide based on an arbitrary prefix of read_dir. Missing directories
// are cold, but oversized or unreadable directories are inconclusive.
fn entries(dir: &Path, limit: usize) -> Option<Vec<fs::DirEntry>> {
    let dir = match fs::read_dir(dir) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let entries = dir.take(limit + 1).collect::<Result<Vec<_>, _>>().ok()?;
    (entries.len() <= limit).then_some(entries)
}

// Keep the previous warm-target policy on ambiguous feature sets or layouts.
fn warm_lib(build: &Path, package: &str) -> Option<bool> {
    let mut test = None;
    let mut library = None;
    for unit in entries(&build.join(package), 32)? {
        if !unit.file_type().ok()?.is_dir() {
            continue;
        }
        let unit = unit.path();
        let hash = unit.file_name()?.to_str()?;
        let fp = unit.join("fingerprint");
        // [lib].name need not match the package. A check also leaves a
        // test-lib fingerprint, but no corresponding linked executable.
        for entry in entries(&fp, 16)? {
            let filename = entry.file_name();
            let file = filename.to_str()?;
            if let Some(name) = file.strip_prefix("test-lib-").filter(|s| simple_name(s))
                && unit.join(format!("out/{name}-{hash}")).is_file()
            {
                if test.is_some() {
                    return None;
                }
                test = Some((entry.path(), name.to_owned()));
            } else if let Some(name) = file.strip_prefix("lib-").filter(|s| simple_name(s))
                && unit.join(format!("out/lib{name}-{hash}.rlib")).is_file()
            {
                if library.is_some() {
                    return None;
                }
                library = Some(entry.path());
            }
        }
    }
    let Some((test, name)) = test else {
        return Some(false);
    };
    let Some(library) = library else {
        return Some(true);
    };
    // An rlib alongside a test can be unrelated (another package may have
    // built it). Only demote a confirmed test -> dev dependency -> same rlib
    // back edge. Rebuilding that library changes the test's resident key.
    let test = fingerprint(&test)?;
    let hash = stamp(&library)?;
    let regular: std::collections::HashSet<_> = fingerprint(&library)?
        .deps
        .into_iter()
        .map(|d| d.0)
        .collect();
    let dev = test.deps.iter().filter(|d| !regular.contains(&d.0));
    let mut remaining = 32;
    for (_, dep, _, dep_hash) in dev.take(16) {
        if !simple_name(dep) {
            continue;
        }
        let pkg = dep.replace('_', "-");
        let units = entries(&build.join(pkg), remaining)?;
        remaining -= units.len();
        for unit in units {
            if !unit.file_type().ok()?.is_dir() {
                continue;
            }
            let path = unit.path().join(format!("fingerprint/lib-{dep}"));
            if stamp(&path) == Some(*dep_hash)
                && fingerprint(&path)
                    .is_some_and(|fp| fp.deps.iter().any(|d| d.1 == name && d.3 == hash))
            {
                return Some(false);
            }
        }
    }
    Some(true)
}

// Cargo's DepFingerprint serializes (package id, extern name, public, hash).
// The adjacent short stamp is the little-endian hex encoding of the hash.
#[derive(serde::Deserialize)]
struct Fingerprint {
    deps: Vec<(u64, String, bool, u64)>,
}

fn read(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn stamp(path: &Path) -> Option<u64> {
    let bytes = read(path, 16)?;
    let hex = std::str::from_utf8(&bytes).ok()?;
    if hex.len() != 16 {
        return None;
    }
    Some(u64::from_str_radix(hex, 16).ok()?.swap_bytes())
}

fn fingerprint(path: &Path) -> Option<Fingerprint> {
    serde_json::from_slice(&read(&path.with_extension("json"), 64 << 10)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    fn workspace() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.lock"), "").unwrap();
        fs::create_dir_all(tmp.path().join("target/debug/build")).unwrap();
        tmp
    }

    fn unit(
        root: &Path,
        package: &str,
        hash: &str,
        test: bool,
        stamp: &str,
        deps: &str,
    ) -> PathBuf {
        let unit = root.join("target/debug/build").join(package).join(hash);
        let name = package.replace('-', "_");
        let (prefix, output) = if test {
            ("test-lib", format!("{name}-{hash}"))
        } else {
            ("lib", format!("lib{name}-{hash}.rlib"))
        };
        fs::create_dir_all(unit.join("fingerprint")).unwrap();
        fs::create_dir_all(unit.join("out")).unwrap();
        fs::write(unit.join("out").join(output), "binary").unwrap();
        let path = unit.join(format!("fingerprint/{prefix}-{name}"));
        fs::write(&path, stamp).unwrap();
        fs::write(
            path.with_extension("json"),
            format!(r#"{{"deps":[{deps}]}}"#),
        )
        .unwrap();
        path
    }

    #[test]
    fn unrelated_builds_do_not_prime_a_lib_test() {
        let tmp = workspace();
        let root = tmp.path();
        let cwd = root.join("crates/my-lib");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(cwd.join("Cargo.toml"), "").unwrap();
        unit(
            root,
            "other",
            "1234567890123456",
            true,
            "0100000000000000",
            "",
        );
        let no_run = crate::remote_build::compile_only_args(&args(
            "test --locked --package=my-lib --lib --no-run --message-format human -- --tests",
        ));
        assert!(!eligible(&cwd, &no_run, &[]));
        let requests = [
            "test -p my-lib --lib pattern",
            "test --lib -pmy-lib -- --workspace -p other",
            "test --package my-lib --lib -- --exact example",
        ];
        for line in requests {
            assert!(!eligible(&cwd, &args(line), &[]), "{line}");
        }
        let path = unit(
            root,
            "my-lib",
            "0123456789abcdef",
            true,
            "0200000000000000",
            "",
        );
        for line in requests {
            assert!(eligible(&cwd, &args(line), &[]), "{line}");
        }
        assert!(eligible(&cwd, &no_run, &[]));
        fs::remove_file(
            path.parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("out/my_lib-0123456789abcdef"),
        )
        .unwrap();
        assert!(!eligible(&cwd, &args(requests[0]), &[]));
    }

    #[test]
    fn private_leaf_and_custom_library_names_remain_eligible() {
        let tmp = workspace();
        let root = tmp.path();
        let slots = root.join("target/justrust-slots");
        let request = args("test -p pkg --lib");
        fs::create_dir(&slots).unwrap();
        assert!(!eligible(root, &request, &[]));
        let pkg = root.join("target/debug/build/pkg");
        unit(
            root,
            "custom",
            "1111111111111111",
            true,
            "0200000000000000",
            "",
        );
        fs::rename(root.join("target/debug/build/custom"), &pkg).unwrap();
        assert!(eligible(root, &request, &[]));
        let private = slots.join("1/debug/build");
        fs::create_dir_all(&private).unwrap();
        fs::rename(pkg, private.join("pkg")).unwrap();
        assert!(eligible(root, &request, &[]));
        assert!(!eligible(root, &args("test -p unrelated --lib"), &[]));
    }

    #[test]
    fn require_matching_back_edge_not_just_an_rlib() {
        let tmp = workspace();
        let root = tmp.path();
        let request = args("test -p my-lib --lib --locked");
        unit(
            root,
            "my-lib",
            "0123456789abcdef",
            true,
            "0100000000000000",
            r#"[1,"down_stream",false,3]"#,
        );
        unit(
            root,
            "my-lib",
            "0123456789abcde1",
            false,
            "0200000000000000",
            "",
        );
        assert!(eligible(root, &request, &[]));
        let edge = unit(
            root,
            "down-stream",
            "0123456789abcde2",
            false,
            "0400000000000000",
            r#"[2,"my_lib",false,2]"#,
        );
        assert!(eligible(root, &request, &[])); // stale dependency
        fs::write(&edge, "0300000000000000").unwrap();
        assert!(!eligible(root, &request, &[]));
        fs::write(
            edge.with_extension("json"),
            r#"{"deps":[[2,"my_lib",false,4]]}"#,
        )
        .unwrap();
        assert!(eligible(root, &request, &[])); // another feature set
        fs::write(edge.with_extension("json"), "{").unwrap();
        assert!(eligible(root, &request, &[])); // interrupted write
        fs::write(
            edge.with_extension("json"),
            r#"{"deps":[[2,"my_lib",false,2]]}"#,
        )
        .unwrap();
        assert!(!eligible(root, &request, &[]));
        unit(
            root,
            "my-lib",
            "0123456789abcde3",
            true,
            "0500000000000000",
            "",
        );
        assert!(eligible(root, &request, &[])); // ambiguous linked tests
    }

    #[test]
    fn oversized_target_does_not_route_on_an_arbitrary_subset() {
        let tmp = workspace();
        let root = tmp.path();
        let pkg = root.join("target/debug/build/example");
        for i in 0..=32 {
            fs::create_dir_all(pkg.join(format!("{i:016x}"))).unwrap();
        }
        assert!(eligible(root, &args("test -p example --lib"), &[]));
    }

    #[test]
    fn warm_checks_overrides_and_nonstandard_requests() {
        let tmp = workspace();
        let root = tmp.path();
        let mode = |s: &str| [("JUSTRUST_CARGO_RESIDENT".to_owned(), s.to_owned())];
        for line in [
            "test --workspace --lib",
            "test --all-features --workspace --lib",
            "test --all-targets",
            "test -p a -p b --lib",
            "test -p a --features feature -p b --lib",
            "test --tests",
            "test -p a --lib",
        ] {
            let request = args(line);
            assert!(!eligible(root, &request, &[]), "{line}");
            assert!(eligible(root, &request, &mode("on")));
            assert!(eligible(root, &request, &mode("serial")));
        }
        for line in [
            "check --workspace --tests",
            "test -p a --test suite",
            "test -p a --lib --target-dir elsewhere",
            "test --lib",
            "test --lib -p ../bad",
            "test -p a --lib --release",
        ] {
            let request = args(line);
            assert!(eligible(root, &request, &[]), "{line}");
            assert!(!eligible(root, &request, &mode("off")));
            assert!(!eligible(
                root,
                &request,
                &[("JUSTRUST_CARGO_RESIDENT_DIR".into(), "/user".into())]
            ));
        }
        fs::create_dir(root.join("target/debug/.fingerprint")).unwrap();
        assert!(eligible(root, &args("test -p a --lib"), &[]));
        let cold = tempfile::tempdir().unwrap();
        fs::write(cold.path().join("Cargo.toml"), "").unwrap();
        assert!(!eligible(cold.path(), &args("check"), &mode("on")));
    }
}
