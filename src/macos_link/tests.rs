//! Package tests need neither a Darwin toolchain nor a running build agent.
use super::bundle::{self, Input, Plan};
use super::{FILE, validate};
use object::macho::*;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;

const ARM: &str = "aarch64-apple-darwin";
const INTEL: &str = "x86_64-apple-darwin";
const JOB: &str = "run-123";
const MACOS: &[u32] = &[LC_BUILD_VERSION, 24, PLATFORM_MACOS, 0x000b_0000, 0, 0];

fn plan(len: usize) -> Plan {
    Plan {
        job: JOB.into(),
        target: ARM.into(),
        minimum: "11.0".into(),
        dead_strip: true,
        inputs: vec![Input::Object(len)],
    }
}

fn macho(cpu: u32, kind: u32, command: &[u32]) -> Vec<u8> {
    let size = std::mem::size_of_val(command) as u32;
    let header = [MH_MAGIC_64, cpu, 0, kind, 1, size, 0, 0];
    header
        .into_iter()
        .chain(command.iter().copied())
        .flat_map(u32::to_le_bytes)
        .collect()
}

fn archive(members: &[&[u8]]) -> Vec<u8> {
    let mut ar = b"!<arch>\n".to_vec();
    for (i, member) in members.iter().enumerate() {
        let name = format!("{i}.o/");
        writeln!(
            ar,
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`",
            0,
            0,
            0,
            100644,
            member.len()
        )
        .unwrap();
        ar.extend_from_slice(member);
        if !member.len().is_multiple_of(2) {
            ar.push(b'\n');
        }
    }
    ar
}

// Bypass write's own checks so invalid packages reach the receiver with a valid digest.
fn packet(header: &impl serde::Serialize, payload: &[u8]) -> Vec<u8> {
    let header = serde_json::to_vec(header).unwrap();
    let mut data = b"JRLINK\0\x01".to_vec();
    data.extend_from_slice(&(header.len() as u32).to_le_bytes());
    data.extend_from_slice(&header);
    data.extend_from_slice(payload);
    with_checksum(data)
}

fn with_checksum(mut data: Vec<u8>) -> Vec<u8> {
    let digest = Sha256::digest(&data);
    data.extend_from_slice(&digest);
    data
}

#[test]
fn typed_round_trip_binds_run_and_target_and_extracts_by_position() {
    for (cpu, target, other) in [(CPU_TYPE_ARM64, ARM, INTEL), (CPU_TYPE_X86_64, INTEL, ARM)] {
        let obj = macho(cpu, MH_OBJECT, MACOS);
        let ar = archive(&[&obj, &obj]);
        let mut plan = plan(obj.len());
        plan.target = target.into();
        if target == INTEL {
            plan.minimum = "11.0.0".into();
            plan.dead_strip = false;
        }
        plan.inputs.extend([
            Input::Framework("CoreFoundation".into()),
            Input::Archive(ar.len()),
            Input::Library("System".into()),
        ]);
        let src = tempfile::tempdir().unwrap();
        let files = [
            src.path().join("host-only.o"),
            src.path().join("host-only.rlib"),
        ];
        fs::write(&files[0], &obj).unwrap();
        fs::write(&files[1], &ar).unwrap();
        let path = src.path().join(FILE);
        bundle::write(&plan, &files, &path).unwrap();
        let data = bundle::read(&path).unwrap();
        assert_eq!(data, packet(&plan, &[obj.as_slice(), &ar].concat()));
        validate(&data, target, JOB).unwrap();
        assert!(validate(&data, other, JOB).is_err());
        assert!(validate(&data, target, "run-456").is_err());

        let dst = tempfile::tempdir().unwrap();
        let decoded = bundle::decode(&data, None, Some(dst.path())).unwrap();
        assert_eq!(
            serde_json::to_value(decoded).unwrap(),
            serde_json::to_value(plan).unwrap()
        );
        let first = dst.path().join("0.o");
        assert_eq!(fs::read(&first).unwrap(), obj);
        assert_eq!(fs::read(dst.path().join("2.a")).unwrap(), ar);
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 2);
        fs::write(&first, b"keep").unwrap();
        assert!(bundle::decode(&data, None, Some(dst.path())).is_err());
        assert_eq!(fs::read(first).unwrap(), b"keep");
    }
}

#[test]
fn writer_requires_exactly_the_planned_files_and_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("main.o");
    let out = dir.path().join(FILE);
    let obj = macho(CPU_TYPE_ARM64, MH_OBJECT, MACOS);
    fs::write(&file, &obj).unwrap();
    let plan = plan(obj.len());
    assert!(bundle::write(&plan, &[], &out).is_err());
    assert!(bundle::write(&plan, &[file.clone(), file.clone()], &out).is_err());
    fs::write(&file, macho(CPU_TYPE_X86_64, MH_OBJECT, MACOS)).unwrap();
    assert!(bundle::write(&plan, std::slice::from_ref(&file), &out).is_err());
    fs::write(&file, [obj, vec![0]].concat()).unwrap();
    assert!(bundle::write(&plan, &[file], &out).is_err());
    assert!(!out.exists());
}

#[test]
fn receiver_checks_framing_checksum_and_exact_payload_length() {
    let obj = macho(CPU_TYPE_ARM64, MH_OBJECT, MACOS);
    let plan = plan(obj.len());
    let mut data = packet(&plan, &obj);
    validate(&data, ARM, JOB).unwrap();
    assert!(validate(&data[..43], ARM, JOB).is_err());
    let body = &data[..data.len() - 32];
    let mut unknown_version = body.to_vec();
    unknown_version[7] = 2;
    assert!(validate(&with_checksum(unknown_version), ARM, JOB).is_err());
    let mut oversized = body.to_vec();
    oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(validate(&with_checksum(oversized), ARM, JOB).is_err());
    // Change only Mach-O's reserved field, leaving a structurally valid object.
    let reserved = body.len() - obj.len() + 28;
    data[reserved] ^= 1;
    assert!(
        validate(&data, ARM, JOB)
            .unwrap_err()
            .to_string()
            .contains("checksum")
    );
    let short = packet(&plan, &obj[..obj.len() - 1]);
    assert!(validate(&short, ARM, JOB).is_err());
    let extra = packet(&plan, &[obj, vec![0]].concat());
    assert!(validate(&extra, ARM, JOB).is_err());
}

#[test]
fn receiver_rejects_invalid_metadata_and_untyped_fields() {
    let obj = macho(CPU_TYPE_ARM64, MH_OBJECT, MACOS);
    for (key, value) in [
        ("job", ""),
        ("job", "../other"),
        ("job", "a/b"),
        ("target", "aarch64-apple-ios"),
        ("target", "x86_64-unknown-linux-gnu"),
        ("minimum", ""),
        ("minimum", "11..1"),
        ("minimum", "11.0.0.1"),
        ("minimum", "65536"),
        ("minimum", "11.0 -o out"),
        ("path", "../main.o"),
        ("args", "-force_load"),
    ] {
        let mut header = serde_json::to_value(plan(obj.len())).unwrap();
        header[key] = value.into();
        assert!(
            bundle::decode(&packet(&header, &obj), None, None).is_err(),
            "{key}: {value:?}"
        );
    }
}

#[test]
fn plan_limits_inputs_and_allows_only_named_sdk_imports() {
    let mut plan = plan(1);
    for input in [
        Input::Object(0),
        Input::Archive(bundle::LIMIT + 1),
        Input::Framework(String::new()),
        Input::Framework("../Foo".into()),
        Input::Framework("-o".into()),
        Input::Framework("@file".into()),
        Input::Framework("A".repeat(129)),
        Input::Library("/tmp/lib.a".into()),
        Input::Library("custom".into()),
    ] {
        plan.inputs.push(input);
        assert!(plan.validate().is_err(), "{:?}", plan.inputs);
        plan.inputs.pop();
    }
    plan.inputs
        .resize_with(4096, || Input::Library("c++".into()));
    plan.validate().unwrap();
    plan.inputs.push(Input::Object(1));
    assert!(plan.validate().is_err());
    plan.inputs = vec![Input::Archive(8)];
    assert!(plan.validate().is_err());
}

#[test]
fn receiver_checks_objects_and_every_archive_member() {
    let obj = macho(CPU_TYPE_ARM64, MH_OBJECT, MACOS);
    let option = [LC_LINKER_OPTION, 16, 1, u32::from_le_bytes(*b"-lz\0")];
    let ios = [LC_BUILD_VERSION, 24, PLATFORM_IOS, 0, 0, 0];
    let legacy = [LC_VERSION_MIN_IPHONEOS, 16, 0, 0];
    for (case, bad) in [
        ("garbage", b"not an object".to_vec()),
        ("wrong CPU", macho(CPU_TYPE_X86_64, MH_OBJECT, MACOS)),
        ("executable", macho(CPU_TYPE_ARM64, MH_EXECUTE, MACOS)),
        ("iOS", macho(CPU_TYPE_ARM64, MH_OBJECT, &ios)),
        ("legacy iOS", macho(CPU_TYPE_ARM64, MH_OBJECT, &legacy)),
        ("linker option", macho(CPU_TYPE_ARM64, MH_OBJECT, &option)),
    ] {
        let direct = packet(&plan(bad.len()), &bad);
        assert!(validate(&direct, ARM, JOB).is_err(), "object: {case}");
        let ar = archive(&[&obj, &bad]);
        let mut plan = plan(obj.len());
        plan.inputs.push(Input::Archive(ar.len()));
        let nested = packet(&plan, &[obj.as_slice(), &ar].concat());
        assert!(validate(&nested, ARM, JOB).is_err(), "archive: {case}");
    }
    let mut plan = plan(obj.len());
    plan.inputs.push(Input::Archive(8));
    let thin = [obj.as_slice(), b"!<thin>\n"].concat();
    assert!(validate(&packet(&plan, &thin), ARM, JOB).is_err());
}
