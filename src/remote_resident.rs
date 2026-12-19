//! Hosted resident selection is a performance hint only. Cargo still decides
//! freshness and builds every requested target in either mode.

use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

struct Inputs<'a> {
    env: &'a [(String, String)],
    edits: &'a super::SourceEdits,
    workspace: Option<&'a Path>,
}

pub(super) fn eligible(
    cwd: &Path,
    args: &[String],
    env: &[(String, String)],
    edits: &super::SourceEdits,
) -> bool {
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
    if matches!(mode, Some("1" | "on" | "true" | "yes" | "serial")) {
        return true;
    }
    let inputs = Inputs {
        env,
        edits,
        workspace: target
            .parent()
            .filter(|_| get("CARGO_TARGET_DIR").is_none()),
    };
    match args.first().map(String::as_str) {
        Some("check") => candidate(cwd, &target, &args[1..], true, &inputs),
        Some("test") => candidate(cwd, &target, &args[1..], false, &inputs),
        _ => true,
    }
}

fn candidate(cwd: &Path, target: &Path, args: &[String], check: bool, inputs: &Inputs<'_>) -> bool {
    // Cold fan-out bypasses both caches and the parallel frontend for the
    // sake of starting a serial compiler per workspace unit. A prior build
    // of a different package or kind doesn't make that work warm.
    let mut package = None;
    let mut lib = false;
    let mut named_test = None;
    let mut standard = true;
    let mut iter = args.iter().map(String::as_str).take_while(|a| *a != "--");
    while let Some(arg) = iter.next() {
        let name = match arg {
            "--workspace" | "--all" | "--all-targets" | "--tests" => return false,
            // jr-cargo refuses resident rustc for explicit targets. Don't
            // give up the shim's caches when the target can't park anyway.
            "--target" => return false,
            a if a.starts_with("--target=") => return false,
            "--lib" => {
                lib = true;
                continue;
            }
            a if !check && matches!(a.split('=').next(), Some("--test" | "--bin")) => {
                let (flag, name) = match a.split_once('=') {
                    Some(parts) => parts,
                    None => (a, iter.next().unwrap_or_default()),
                };
                let prefix = match flag {
                    "--test" => "test-integration-test-",
                    _ => "test-bin-",
                };
                if named_test.replace((prefix, name)).is_some()
                    || name.starts_with('-')
                    || !simple_name(name)
                {
                    standard = false;
                }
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
    let kind = match (check, lib, named_test) {
        _ if !standard => return true,
        (true, lib_only, None) => WarmTarget::Check { lib_only },
        (false, true, None) => WarmTarget::LibTest,
        (false, false, Some((prefix, name))) => WarmTarget::NamedTest { prefix, name },
        _ => return true,
    };
    let inferred = package.is_none().then(|| current_package(cwd)).flatten();
    let Some(pkg) = package.or(inferred.as_deref()).filter(|p| simple_name(p)) else {
        return true;
    };
    let debug = target.join("debug");
    if debug.join(".fingerprint").is_dir() {
        return true;
    }
    // The recorder picks a slot *after* this decision. Keep resident mode
    // if any possible target is warm or ambiguous, but a private directory
    // alone doesn't make an invalidated dependency chain warm. Bound the
    // extra fingerprint work to the default four slots.
    warm_unit(&debug.join("build"), pkg, kind, inputs) != Some(false)
        || entries(&target.join("justrust-slots"), 32).is_none_or(|slots| {
            slots
                .into_iter()
                .map(|s| s.path().join("debug"))
                .filter(|dir| dir.join("build").join(pkg).is_dir())
                .enumerate()
                .any(|(i, dir)| {
                    i >= 4
                        || dir.join(".fingerprint").is_dir()
                        || warm_unit(&dir.join("build"), pkg, kind, inputs) != Some(false)
                })
        })
}

// Only a hint for plain requests without -p. Never invoke Cargo to resolve a
// virtual workspace, or look past the nearest manifest to guess its package.
fn current_package(cwd: &Path) -> Option<String> {
    let manifest = cwd
        .ancestors()
        .map(|dir| dir.join("Cargo.toml"))
        .find(|p| p.is_file())?;
    let bytes = read(&manifest, 64 << 10)?;
    let table = std::str::from_utf8(&bytes)
        .ok()?
        .parse::<toml::Table>()
        .ok()?;
    Some(table.get("package")?.get("name")?.as_str()?.to_owned())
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

#[derive(Clone, Copy)]
enum WarmTarget<'a> {
    Check { lib_only: bool },
    LibTest,
    NamedTest { prefix: &'static str, name: &'a str },
}

// Keep the previous warm-target policy on ambiguous feature sets or layouts.
fn warm_unit(
    build: &Path,
    package: &str,
    kind: WarmTarget<'_>,
    inputs: &Inputs<'_>,
) -> Option<bool> {
    let mut test = None;
    let mut library = None;
    for unit in entries(&build.join(package), 32)? {
        if !unit.file_type().ok()?.is_dir() {
            continue;
        }
        let unit = unit.path();
        let hash = unit.file_name()?.to_str()?;
        let fp = unit.join("fingerprint");
        if let WarmTarget::NamedTest { prefix, name } = kind {
            // Cargo stamps the target's literal name, but rustc links the
            // crate name. A check leaves a stamp without a test executable.
            // Unlike a lib test, the package's own rlib is an expected input.
            if fp.join(format!("{prefix}{name}")).is_file()
                && unit
                    .join(format!("out/{}-{hash}", name.replace('-', "_")))
                    .is_file()
            {
                return Some(true);
            }
            continue;
        }
        // [lib].name need not match the package. A check also leaves a
        // test-lib fingerprint, but no corresponding linked executable.
        for entry in entries(&fp, 16)? {
            let filename = entry.file_name();
            let file = filename.to_str()?;
            if let WarmTarget::Check { lib_only } = kind {
                // A linked library has the same lib-<name> stamp AND an
                // .rmeta. Only the check unit leaves metadata without an
                // .rlib. Checked binaries also emit a (zero-byte) .rmeta.
                let name = match file.strip_prefix("lib-") {
                    Some(name) => Some(name),
                    None if !lib_only => file.strip_prefix("bin-"),
                    None => None,
                };
                if let Some(name) = name.filter(|s| simple_name(s)) {
                    let name = name.replace('-', "_");
                    let base = unit.join(format!("out/lib{name}-{hash}"));
                    if base.with_extension("rmeta").is_file()
                        && !base.with_extension("rlib").try_exists().ok()?
                    {
                        return Some(!upstream_rerun(build, &entry.path(), inputs));
                    }
                }
                continue;
            }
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
    if upstream_rerun(build, &test, inputs) {
        return Some(false);
    }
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

// Direct dependency edits invalidate an otherwise warm leaf. Linked libraries
// cannot park, and changing an extern changes the leaf's session key. Never
// walk the source tree: use the bounded set of recent mirror edits, resolving
// package names only for writes newer than this unit's last successful build.
fn upstream_rerun(build: &Path, stamp_path: &Path, inputs: &Inputs<'_>) -> bool {
    let edits = inputs.edits;
    if inputs.env.is_empty() && edits.rust_dirs.is_empty() && edits.files.is_empty() {
        return false;
    }
    let Some(leaf) = fingerprint(stamp_path) else {
        return false;
    };
    let mut changed = Vec::new();
    if let Some(root) = inputs.workspace
        && !(edits.rust_dirs.is_empty() && edits.files.is_empty())
        && let Ok(built) = stamp_path.metadata().and_then(|m| m.modified())
    {
        for (when, dir) in edits.rust_dirs.iter().rev() {
            if *when > built
                && dir.starts_with(root)
                && let Some(name) = current_package(dir)
                && simple_name(&name)
            {
                let krate = name.replace('-', "_");
                if leaf.deps.iter().any(|dep| dep.1 == krate) {
                    return true;
                }
            }
        }
        for (when, file) in &edits.files {
            if *when > built && file.starts_with(root) {
                changed.push(file.as_path());
            }
        }
    }
    if inputs.env.is_empty() && changed.is_empty() {
        return false;
    }
    // Build scripts can also trigger the cascade (e.g. a new revision in a
    // version crate). Only inspect forwarded variables, not the agent's env.
    let mut remaining = 128;
    for (id, dep, _, hash) in leaf.deps.into_iter().take(96) {
        if remaining == 0 || !simple_name(&dep) {
            continue;
        }
        let pkg = build.join(dep.replace('_', "-"));
        let Some(units) = entries(&pkg, remaining.min(16)) else {
            continue;
        };
        remaining -= units.len();
        let dirs: Vec<_> = units
            .into_iter()
            .filter(|u| u.file_type().is_ok_and(|k| k.is_dir()))
            .map(|u| u.path().join("fingerprint"))
            .collect();
        for dir in &dirs {
            let run = dir.join("run-build-script-build-script-build");
            let Some(run_hash) = stamp(&run) else {
                continue;
            };
            if !script_changed(&run, &dirs, id, inputs, &changed) {
                continue;
            }
            // There can be scripts for different feature sets or profiles in
            // this package directory. Follow the selected lib -> run edge.
            if dirs.iter().any(|dir| {
                let library = dir.join(format!("lib-{dep}"));
                stamp(&library) == Some(hash)
                    && fingerprint(&library).is_some_and(|lib| {
                        lib.deps
                            .iter()
                            .any(|d| d.0 == id && d.1 == "build_script_build" && d.3 == run_hash)
                    })
            }) {
                return true;
            }
        }
    }
    false
}

fn script_changed(
    run: &Path,
    dirs: &[PathBuf],
    id: u64,
    inputs: &Inputs<'_>,
    changed: &[&Path],
) -> bool {
    #[derive(serde::Deserialize)]
    struct Script {
        local: Vec<Input>,
        #[serde(default)]
        deps: Vec<(u64, String, bool, u64)>,
    }
    #[derive(serde::Deserialize)]
    struct Input {
        #[serde(rename = "RerunIfEnvChanged")]
        tracked: Option<Tracked>,
        #[serde(rename = "RerunIfChanged")]
        files: Option<Files>,
    }
    #[derive(serde::Deserialize)]
    struct Files {
        paths: Vec<PathBuf>,
    }
    #[derive(serde::Deserialize)]
    struct Tracked {
        var: String,
        val: Option<String>,
    }
    let Some(script) = read(&run.with_extension("json"), 64 << 10)
        .and_then(|bytes| serde_json::from_slice::<Script>(&bytes).ok())
    else {
        return false;
    };
    if script
        .local
        .iter()
        .filter_map(|i| i.tracked.as_ref())
        .any(|input| {
            inputs
                .env
                .iter()
                .any(|(k, v)| k == &input.var && Some(v) != input.val.as_ref())
        })
    {
        return true;
    }
    let Some(root) = inputs.workspace.filter(|_| !changed.is_empty()) else {
        return false;
    };
    // Relative watches are package-relative, not workspace-relative. Resolve
    // them only from the matching build-script compilation. Never open paths
    // supplied by dep-info or by a script, or walk a watched directory.
    let base = std::cell::OnceCell::new();
    script
        .local
        .into_iter()
        .filter_map(|i| i.files)
        .flat_map(|f| f.paths)
        .take(128)
        .any(|path| {
            let watched = if path.is_absolute() {
                path
            } else if let Some(dir) = base.get_or_init(|| {
                let (_, _, _, hash) = script
                    .deps
                    .iter()
                    .find(|d| d.0 == id && d.1 == "build_script_build")?;
                script_dir(root, dirs, *hash)
            }) {
                dir.join(path)
            } else {
                return false;
            };
            let watched = crate::remote_sync::lexical_normalize(&watched);
            watched.starts_with(root) && changed.iter().any(|p| p.starts_with(&watched))
        })
}

fn script_dir(root: &Path, dirs: &[PathBuf], hash: u64) -> Option<PathBuf> {
    let fp = dirs
        .iter()
        .find(|d| stamp(&d.join("build-script-build-script-build")) == Some(hash))?;
    let bytes = read(&fp.parent()?.join("out/build_script_build.d"), 64 << 10)?;
    let line = std::str::from_utf8(&bytes).ok()?.lines().next()?;
    let (files, _) = crate::depcache::parse_dep_info(line);
    let script = crate::remote_sync::lexical_normalize(&root.join(files.first()?));
    // Nonstandard script locations don't tell us the manifest directory.
    (script.starts_with(root) && script.ends_with("build.rs"))
        .then(|| script.parent().unwrap().to_owned())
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

    fn eligible(cwd: &Path, args: &[String], env: &[(String, String)]) -> bool {
        super::eligible(cwd, args, env, &Default::default())
    }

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
    fn a_named_test_needs_its_own_linked_unit() {
        let tmp = workspace();
        let root = tmp.path();
        fs::write(root.join("Cargo.toml"), "[package]\nname='pkg'\n").unwrap();
        let stamp = unit(
            root,
            "pkg",
            "1111111111111111",
            true,
            "0100000000000000",
            "",
        );
        let fp = stamp.parent().unwrap();
        let requests = [
            args("test --test api-test -p pkg -- --bin other"),
            args("test --package=pkg --test=api-test --locked"),
            crate::remote_build::compile_only_args(&args("test --test api-test --no-run")),
        ];
        let binary = args("test -ppkg --bin=api-test");
        let test = fp.join("test-integration-test-api-test");
        fs::write(&test, "0200000000000000").unwrap();
        for request in &requests {
            assert!(!eligible(root, request, &[])); // stamp alone, no executable
        }
        fs::write(fp.join("../out/api_test-1111111111111111"), "linked").unwrap();
        for request in &requests {
            assert!(eligible(root, request, &[]));
        }
        assert!(!eligible(root, &args("test --test other"), &[]));
        assert!(!eligible(root, &binary, &[]));
        fs::rename(test, fp.join("test-bin-api-test")).unwrap();
        assert!(eligible(root, &binary, &[]));
        let slot = root.join("target/justrust-slots/1/debug");
        fs::create_dir_all(&slot).unwrap();
        fs::rename(root.join("target/debug/build"), slot.join("build")).unwrap();
        assert!(eligible(root, &args("test --bin api-test"), &[]));
        assert!(!eligible(root, &requests[0], &[]));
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
    fn a_stale_private_target_does_not_override_a_direct_edit() {
        use super::super::SourceEdits;
        let tmp = workspace();
        let root = tmp.path();
        let upstream = root.join("upstream");
        fs::create_dir(&upstream).unwrap();
        fs::write(upstream.join("Cargo.toml"), "[package]\nname='upstream'\n").unwrap();
        let request = args("test -p leaf --lib");
        let make_unit = || {
            unit(
                root,
                "leaf",
                "1111111111111111",
                true,
                "0100000000000000",
                r#"[87,"upstream",false,1]"#,
            )
        };
        let slots = root.join("target/justrust-slots");
        let make_slot = |n: usize| {
            make_unit();
            let build = slots.join(n.to_string()).join("debug/build");
            fs::create_dir_all(&build).unwrap();
            fs::rename(root.join("target/debug/build/leaf"), build.join("leaf")).unwrap();
        };
        make_slot(0);
        let stamp = make_unit();
        let built = stamp.metadata().unwrap().modified().unwrap();
        let mut edits = SourceEdits {
            rust_dirs: [(built + std::time::Duration::from_secs(60), upstream)].into(),
            ..Default::default()
        };
        let eligible = |edits: &SourceEdits| super::eligible(root, &request, &[], edits);
        assert!(!eligible(&edits));
        // Once a private target has incorporated the edit, leave it alone
        // even though the shared target is still stale.
        let private = slots.join("0/debug/build/leaf/1111111111111111/fingerprint/test-lib-leaf");
        fs::File::open(&private)
            .unwrap()
            .set_modified(edits.rust_dirs[0].0)
            .unwrap();
        assert!(eligible(&edits));
        edits.rust_dirs[0].0 += std::time::Duration::from_secs(60);
        assert!(!eligible(&edits));
        fs::remove_dir_all(root.join("target/debug/build/leaf")).unwrap();
        for n in 1..=3 {
            make_slot(n);
        }
        assert!(!eligible(&edits));
        make_slot(4);
        assert!(eligible(&edits)); // no decision from a partial scan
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
    fn edits_only_demote_newer_direct_dependencies_of_this_workspace() {
        use super::super::{SourceEdits, note_edit};
        let tmp = workspace();
        let root = tmp.path();
        let other = workspace();
        let leaf = unit(
            root,
            "leaf",
            "1111111111111111",
            true,
            "0100000000000000",
            r#"[87,"upstream_lib",false,1]"#,
        );
        let built = leaf.metadata().unwrap().modified().unwrap();
        let request = args("test -p leaf --lib");
        let mut edits = SourceEdits::default();
        let modified = |dir: &Path, pkg: &str| {
            let parent = dir.join(pkg);
            fs::create_dir_all(parent.join("src")).unwrap();
            fs::write(
                parent.join("Cargo.toml"),
                format!("[package]\nname='{pkg}'\n"),
            )
            .unwrap();
            parent.join("src/mod.rs")
        };
        for path in [
            modified(root, "leaf"),
            modified(root, "unrelated"),
            modified(other.path(), "upstream-lib"),
        ] {
            note_edit(&mut edits, &path);
            edits.rust_dirs.back_mut().unwrap().0 = built + std::time::Duration::from_secs(1);
        }
        assert!(super::eligible(root, &request, &[], &edits));
        let changed = modified(root, "upstream-lib");
        note_edit(&mut edits, &changed.with_extension("md"));
        assert_eq!(edits.rust_dirs.len(), 3);
        note_edit(&mut edits, &changed);
        note_edit(&mut edits, &changed.with_file_name("lib.rs"));
        assert_eq!(edits.rust_dirs.len(), 4);
        edits.rust_dirs.back_mut().unwrap().0 = built + std::time::Duration::from_secs(1);
        assert!(!super::eligible(root, &request, &[], &edits));
        let force = [("JUSTRUST_CARGO_RESIDENT".into(), "on".into())];
        assert!(super::eligible(root, &request, &force, &edits));
        edits.rust_dirs.back_mut().unwrap().0 = built;
        assert!(super::eligible(root, &request, &[], &edits));
        for i in 0..32 {
            note_edit(&mut edits, &root.join(format!("{i}/a.rs")));
        }
        assert_eq!(edits.rust_dirs.len(), 16);
        assert_eq!(edits.files.len(), 16);
    }

    #[test]
    fn newer_watched_files_invalidate_only_the_selected_script() {
        use super::super::{SourceEdits, note_edit};
        use std::time::Duration;

        let tmp = workspace();
        let root = tmp.path();
        let request = args("test --lib -p leaf");
        let leaf = unit(
            root,
            "leaf",
            "1111111111111111",
            true,
            "0100000000000000",
            r#"[77,"build_info",false,2]"#,
        );
        let built = leaf.metadata().unwrap().modified().unwrap();
        unit(
            root,
            "build-info",
            "2222222222222222",
            false,
            "0200000000000000",
            r#"[77,"build_script_build",false,3]"#,
        );
        let pkg = root.join("target/debug/build/build-info");
        let run = pkg.join("3333333333333333/fingerprint/run-build-script-build-script-build");
        let compile = pkg.join("4444444444444444");
        let fp = compile.join("fingerprint/build-script-build-script-build");
        let depinfo = compile.join("out/build_script_build.d");
        for p in [&run, &fp, &depinfo] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        fs::write(&run, "0300000000000000").unwrap();
        fs::write(&fp, "0400000000000000").unwrap();
        let watches = serde_json::json!({
            "local": [{"RerunIfChanged": {"paths": ["../../src", "../../docs", "input.txt", root.join("VERSION")]}}],
            "deps": [[77, "build_script_build", false, 4]]
        });
        fs::write(run.with_extension("json"), watches.to_string()).unwrap();
        fs::write(
            &depinfo,
            r"out.d: crates/version\ info/build.rs crates/version\ info/extra.rs",
        )
        .unwrap();
        let warm = |name: &str, age| {
            let mut edits = SourceEdits::default();
            note_edit(&mut edits, &root.join(name));
            edits.files.back_mut().unwrap().0 = built + Duration::from_secs(age);
            super::eligible(root, &request, &[], &edits)
        };
        // No actual input is needed: a delete is an edit, too.
        assert!(!warm("src/views/view.rs", 1));
        assert!(!warm("docs/index.md", 1));
        assert!(!warm("crates/version info/input.txt", 1));
        assert!(warm("input.txt", 1));
        assert!(warm("src-other/view.rs", 1));
        assert!(warm("docs/index.md", 0));
        fs::write(&fp, "0500000000000000").unwrap();
        assert!(warm("docs/index.md", 1)); // not the selected compilation
        assert!(!warm("VERSION", 1)); // absolute watch needs no dep-info
        fs::write(&fp, "0400000000000000").unwrap();
        for invalid in ["out.d: unrelated.rs".into(), "x".repeat(65537)] {
            fs::write(&depinfo, invalid).unwrap();
            assert!(warm("src/view.rs", 1));
        }
        fs::write(&run, "0600000000000000").unwrap();
        assert!(warm("VERSION", 1)); // not the selected run
    }

    #[test]
    fn script_env_must_change_on_the_selected_dependency_chain() {
        let tmp = workspace();
        let root = tmp.path();
        let req = args("test -p leaf --lib");
        let vars = |value: &str| [("BUILD_REVISION".to_owned(), value.to_owned())];
        unit(
            root,
            "leaf",
            "1111111111111111",
            true,
            "0100000000000000",
            r#"[77,"build_info",false,2]"#,
        );
        let lib = unit(
            root,
            "build-info",
            "2222222222222222",
            false,
            "0200000000000000",
            r#"[77,"build_script_build",false,3]"#,
        );
        let script = root.join("target/debug/build/build-info/3333333333333333/fingerprint/run-build-script-build-script-build");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        let json = script.with_extension("json");
        fs::write(&json, r#"{"local":[{"RerunIfChanged":{"paths":["build.rs"]}},{"RerunIfEnvChanged":{"var":"BUILD_REVISION","val":"abc"}}]}"#).unwrap();
        fs::write(&script, "0400000000000000").unwrap();
        assert!(eligible(root, &req, &vars("def"))); // different script variant
        fs::write(&script, "0300000000000000").unwrap();
        assert!(eligible(root, &req, &vars("abc")));
        assert!(eligible(root, &req, &[("OTHER".into(), "def".into())]));
        assert!(!eligible(root, &req, &vars("def")));
        assert!(eligible(
            root,
            &req,
            &[
                ("JUSTRUST_CARGO_RESIDENT".into(), "on".into()),
                ("BUILD_REVISION".into(), "def".into())
            ]
        ));
        fs::write(&lib, "0500000000000000").unwrap();
        assert!(eligible(root, &req, &vars("def"))); // different library variant
        fs::write(&lib, "0200000000000000").unwrap();
        fs::write(
            &json,
            r#"{"local":[{"RerunIfEnvChanged":{"var":"BUILD_REVISION","val":null}}]}"#,
        )
        .unwrap();
        assert!(!eligible(root, &req, &vars("")));
        fs::write(&json, "{").unwrap();
        assert!(eligible(root, &req, &vars("def")));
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
    fn a_test_or_rlib_does_not_prime_a_check() {
        let tmp = workspace();
        let root = tmp.path();
        let requests = [
            "check -p my-lib",
            "check --package=my-lib --lib --locked",
            "check -q -pmy-lib --offline",
        ];
        for pkg in ["other", "my-lib"] {
            unit(root, pkg, "1111111111111111", true, "0100000000000000", "");
            unit(root, pkg, "2222222222222222", false, "0200000000000000", "");
            let out = root.join(format!("target/debug/build/{pkg}/2222222222222222/out"));
            let name = format!("lib{}-2222222222222222", pkg.replace('-', "_"));
            fs::write(out.join(format!("{name}.rmeta")), "metadata").unwrap();
            if pkg == "other" {
                fs::remove_file(out.join(format!("{name}.rlib"))).unwrap();
            }
        }
        assert!(eligible(root, &args("check -p other"), &[]));
        assert!(eligible(root, &args("test -p my-lib --lib"), &[]));
        for request in requests {
            assert!(!eligible(root, &args(request), &[]), "{request}");
        }
        // Cargo package name and library name need not agree.
        let dir = root.join("target/debug/build/my-lib/3333333333333333");
        fs::create_dir_all(dir.join("fingerprint")).unwrap();
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("fingerprint/lib-custom"), "0300000000000000").unwrap();
        fs::write(dir.join("out/libcustom-3333333333333333.rmeta"), "m").unwrap();
        for request in requests {
            assert!(eligible(root, &args(request), &[]), "{request}");
        }
    }

    #[test]
    fn implicit_package_uses_nearest_manifest_and_check_kind() {
        let tmp = workspace();
        let root = tmp.path();
        let cwd = root.join("crates/tool/src");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let manifest = cwd.parent().unwrap().join("Cargo.toml");
        fs::write(&manifest, "[package]\nname = 'tool'\n").unwrap();
        assert!(eligible(root, &args("check"), &[])); // virtual root
        assert!(!eligible(&cwd, &args("check -q"), &[]));
        assert!(!eligible(&cwd, &args("test --lib"), &[]));
        let dir = root.join("target/debug/build/tool/1111111111111111");
        fs::create_dir_all(dir.join("fingerprint")).unwrap();
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("fingerprint/bin-my-tool"), "0100000000000000").unwrap();
        fs::write(dir.join("out/libmy_tool-1111111111111111.rmeta"), "").unwrap();
        assert!(eligible(&cwd, &args("check -q"), &[]));
        assert!(!eligible(&cwd, &args("check --lib"), &[]));
        assert!(!eligible(&cwd, &args("test --lib"), &[]));
        unit(
            root,
            "tool",
            "2222222222222222",
            true,
            "0200000000000000",
            "",
        );
        assert!(eligible(&cwd, &args("test --lib -- --target=x"), &[]));
        fs::write(&manifest, "[package]\nname = 'other'\n").unwrap();
        assert!(!eligible(&cwd, &args("check"), &[]));
        fs::write(
            &manifest,
            "[package]\nname = 'other'\n".to_owned() + &" ".repeat(64 << 10),
        )
        .unwrap();
        assert!(eligible(&cwd, &args("check"), &[]));
    }

    #[test]
    fn warm_checks_overrides_and_nonstandard_requests() {
        let tmp = workspace();
        let root = tmp.path();
        let mode = |s: &str| [("JUSTRUST_CARGO_RESIDENT".to_owned(), s.to_owned())];
        for line in [
            "check --workspace --tests",
            "check --all-targets",
            "check -p a -p b",
            "check --lib --package a",
            "check --target=x86_64-unknown-linux-gnu",
            "test -p a --target aarch64-unknown-linux-gnu",
            "test --workspace --lib",
            "test --all-features --workspace --lib",
            "test --all-targets",
            "test -p a -p b --lib",
            "test -p a --features feature -p b --lib",
            "test --tests",
            "test -p a --lib",
            "test -p a --test suite",
            "test -p a --bin suite",
        ] {
            let request = args(line);
            assert!(!eligible(root, &request, &[]), "{line}");
            assert!(eligible(root, &request, &mode("on")));
            assert!(eligible(root, &request, &mode("serial")));
        }
        for line in [
            "check --manifest-path elsewhere/Cargo.toml",
            "check --lib --release -p a",
            "check --target-dir other -p a",
            "test -p a --test suite --lib",
            "test -p a --test suite --test=other",
            "test -p a --test suite --release",
            "test -p a --test ../suite",
            "test -p a --test=prefix*",
            "test -p a --test",
            "test -p a --bin=",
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
