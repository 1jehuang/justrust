//! Small, SDK-independent 64-bit Mach-O images for the artifact receiver.
use super::*;
use object::macho::*;

const MAC_ARM: &str = "aarch64-apple-darwin";
const MAC_INTEL: &str = "x86_64-apple-darwin";
const IOS: &str = "aarch64-apple-ios";
const VERSION: usize = 280;

fn put(data: &mut [u8], offset: usize, word: u32) {
    data[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
}

pub(super) fn image(cpu: u32, platform: u32, kind: u32) -> Vec<u8> {
    // __PAGEZERO (no sections), __TEXT with one byte at file offset 320,
    // LC_MAIN or an install name, then the platform declaration.
    let mut data = vec![0; 321];
    let version = if kind == MH_DYLIB {
        VERSION + 8
    } else {
        VERSION
    };
    for (offset, word) in [
        (0, MH_MAGIC_64),
        (4, cpu),
        (12, kind),
        (16, 4),
        (20, version as u32 + 24 - 32),
        (32, LC_SEGMENT_64),
        (36, 72),
        (64, 4096),
        (104, LC_SEGMENT_64),
        (108, 152),
        (128, 4096),
        (136, 4096),
        (152, 321),
        (160, 5),
        (164, 5),
        (168, 1),
        (208, 4096 + 320),
        (216, 1),
        (224, 320),
        (version, LC_BUILD_VERSION),
        (version + 4, 24),
        (version + 8, platform),
    ] {
        put(&mut data, offset, word);
    }
    data[40..50].copy_from_slice(b"__PAGEZERO");
    data[112..118].copy_from_slice(b"__TEXT");
    data[176..182].copy_from_slice(b"__text");
    data[192..198].copy_from_slice(b"__TEXT");
    if kind == MH_DYLIB {
        put(&mut data, 256, LC_ID_DYLIB);
        put(&mut data, 260, 32);
        put(&mut data, 264, 24);
        data[280..287].copy_from_slice(b"a.dylib");
    } else {
        put(&mut data, 256, LC_MAIN);
        put(&mut data, 260, 24);
        put(&mut data, 264, 320);
    }
    data
}

#[test]
fn darwin_requires_matching_architecture_platform_and_image_kind() {
    for (cpu, platform, target) in [
        (CPU_TYPE_ARM64, PLATFORM_MACOS, MAC_ARM),
        (CPU_TYPE_X86_64, PLATFORM_MACOS, MAC_INTEL),
        (CPU_TYPE_ARM64, PLATFORM_IOS, IOS),
    ] {
        let executable = image(cpu, platform, MH_EXECUTE);
        let dylib = image(cpu, platform, MH_DYLIB);
        for requested in [MAC_ARM, MAC_INTEL, IOS, "aarch64-apple-ios-sim"] {
            assert_eq!(
                check_darwin(&executable, requested).is_ok(),
                target == requested
            );
        }
        let build = Validation::for_target(Some(target), false);
        let test = Validation::for_target(Some(target), true);
        assert!(!build.is_test());
        assert!(test.is_test());
        build.check("examples/example", &executable).unwrap();
        build.check("libfoo.dylib", &dylib).unwrap();
        test.check("debug/deps/test-abc", &executable).unwrap();
        assert!(check_darwin(&dylib, target).is_err());
        assert!(build.check("app", &dylib).is_err());
        assert!(build.check("libfoo.dylib", &executable).is_err());
        assert!(test.check("test", &dylib).is_err());
        assert!(test.check("libfoo.dylib", &dylib).is_err());
        assert!(test.check("libfoo.dylib", &executable).is_err());
    }
    assert!(check_darwin(b"not a Mach-O", MAC_INTEL).is_err());
    for platform in [PLATFORM_IOSSIMULATOR, PLATFORM_MACCATALYST, PLATFORM_TVOS] {
        let data = image(CPU_TYPE_ARM64, platform, MH_EXECUTE);
        assert!(check_darwin(&data, MAC_ARM).is_err());
        assert!(check_darwin(&data, IOS).is_err());
    }
}

#[test]
fn darwin_platform_must_be_declared_and_unambiguous() {
    let original = image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_EXECUTE);
    for (command, target, other) in [
        (LC_VERSION_MIN_IPHONEOS, IOS, MAC_ARM),
        (LC_VERSION_MIN_MACOSX, MAC_ARM, IOS),
    ] {
        let mut legacy = original.clone();
        put(&mut legacy, 20, VERSION as u32 + 16 - 32);
        put(&mut legacy, VERSION, command);
        put(&mut legacy, VERSION + 4, 16);
        put(&mut legacy, VERSION + 8, 0x000c_0000);
        check_darwin(&legacy, target).unwrap();
        assert!(check_darwin(&legacy, other).is_err());
    }
    // LC_BUILD_VERSION bytes outside the command table are not evidence.
    let mut missing = original.clone();
    put(&mut missing, 16, 3);
    put(&mut missing, 20, VERSION as u32 - 32);
    assert!(check_darwin(&missing, MAC_ARM).is_err());

    let mut conflict = original;
    put(&mut conflict, 16, 5);
    put(&mut conflict, 20, VERSION as u32 + 24 + 16 - 32);
    put(&mut conflict, VERSION + 24, LC_VERSION_MIN_IPHONEOS);
    put(&mut conflict, VERSION + 28, 16);
    assert!(check_darwin(&conflict, MAC_ARM).is_err());
    assert!(check_darwin(&conflict, IOS).is_err());
}

#[test]
fn darwin_checks_entire_command_table_sections_segments_and_entry() {
    let original = image(CPU_TYPE_X86_64, PLATFORM_MACOS, MH_EXECUTE);
    check_darwin(&original, MAC_INTEL).unwrap();
    assert!(check_darwin(&original[..320], MAC_INTEL).is_err());
    for (offset, invalid) in [
        (0, MH_MAGIC),
        (12, MH_OBJECT),
        (16, 5),
        (20, 280),
        (136, 320), // VM mapping too small
        (152, 322), // segment larger than the file
        (164, VM_PROT_READ),
        (168, 2), // no executable segment or truncated section table
        (208, 8192),
        (216, u32::MAX),
        (224, 321), // section VM/file extents
        (256, LC_UUID),
        (264, 0),
        (264, 64),
        (264, 321), // missing or invalid LC_MAIN
        (VERSION + 4, 32),
        (VERSION + 20, u32::MAX), // invalid version tool table
    ] {
        let mut broken = original.clone();
        put(&mut broken, offset, invalid);
        assert!(
            check_darwin(&broken, MAC_INTEL).is_err(),
            "{offset} = {invalid}"
        );
    }
}

#[test]
#[cfg(unix)]
fn attached_darwin_test_receivers_never_remove_each_others_staging_file() {
    // Run another receiver on the first read, after the outer one has
    // opened its output. No scheduler or network timing assumptions.
    struct Overlap<'a, F> {
        input: &'a [u8],
        on_read: Option<F>,
    }
    impl<F: FnOnce()> Read for Overlap<'_, F> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(f) = self.on_read.take() {
                f();
            }
            self.input.read(buf)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let name = "deps/harness-abcd";
    let target = Validation::for_target(Some(MAC_ARM), true);
    let exe = image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_EXECUTE);
    let frame = zstd::stream::encode_all(&exe[..], 1).unwrap();
    let size = exe.len() as u64;
    let nested = || {
        let receive = |bytes| apply(dir.path(), name, 0o755, size, None, bytes, target);
        assert!(receive(&frame[..frame.len() / 2]).is_err());
        assert!(!dir.path().join(name).exists());
        let path = receive(&frame).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), exe);
    };
    let transfer = Overlap {
        input: &frame,
        on_read: Some(nested),
    };
    let dst = apply_frame(
        dir.path(),
        name,
        0o755,
        size,
        None,
        transfer.take(frame.len() as u64),
        target,
    )
    .unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), exe);
    assert_eq!(dst.parent().unwrap().read_dir().unwrap().count(), 1);
}

#[test]
#[cfg(unix)]
fn darwin_no_run_checks_before_replacement_and_contains_destinations() {
    let root = TestScratch::new(&std::env::temp_dir()).unwrap();
    let dir = root.0.join("target");
    let name = "aarch64-apple-darwin/debug/deps/app-abc";
    let validation = Validation::for_target(Some(MAC_ARM), true);
    let install = |name: &str, bytes: &[u8], mode| {
        let compressed = zstd::stream::encode_all(bytes, 1).unwrap();
        apply(
            &dir,
            name,
            mode,
            bytes.len() as u64,
            None,
            &compressed,
            validation,
        )
    };
    let exe = image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_EXECUTE);
    let destination = install(name, &exe, 0o755).unwrap();
    assert!(install(name, &exe, 0o644).is_err());
    assert!(
        install(
            name,
            &image(CPU_TYPE_ARM64, PLATFORM_IOS, MH_EXECUTE),
            0o755
        )
        .is_err()
    );
    assert!(
        install(
            name,
            &image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_DYLIB),
            0o755
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&destination).unwrap(), exe);
    assert!(!destination.with_file_name(".app-abc.jrtmp").exists());

    let outside = root.0.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("redirect")).unwrap();
    assert!(install("redirect/deps/app", &exe, 0o755).is_err());
    assert!(install("../outside/app", &exe, 0o755).is_err());
    assert!(outside.read_dir().unwrap().next().is_none());
}

#[test]
#[cfg(unix)]
fn darwin_no_run_revalidates_cached_bytes_even_with_unchanged_metadata() {
    let root = TestScratch::new(&std::env::temp_dir()).unwrap();
    let dir = root.0.join("target");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("test-abc");
    let exe = image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_EXECUTE);
    std::fs::write(&path, &exe).unwrap();
    crate::sys::set_mode(&path, 0o755).unwrap();
    let metadata = path.metadata().unwrap();
    let records = BTreeMap::from([(
        path.display().to_string(),
        Record {
            id: "t1-offered".into(),
            size: metadata.len(),
            mtime: mtime_of(&metadata),
        },
    )]);
    let have = recorded_have_list(&dir, &records);
    let validation = Validation::for_target(Some(MAC_ARM), true);
    let verify = |offered: &[Have]| {
        verify_selected_test(&dir, &path, validation, offered, &Default::default())
    };
    verify(&have).unwrap();
    assert!(verify(&[]).is_err()); // A stale local file alone is not a cache hit.
    for invalid in [
        image(CPU_TYPE_ARM64, PLATFORM_MACOS, MH_DYLIB),
        image(CPU_TYPE_ARM64, PLATFORM_IOS, MH_EXECUTE),
        image(CPU_TYPE_X86_64, PLATFORM_MACOS, MH_EXECUTE),
    ] {
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&invalid).unwrap();
        file.set_modified(metadata.modified().unwrap()).unwrap();
        assert_eq!(recorded_have_list(&dir, &records), have);
        assert!(is_delta_failure(&verify(&have).unwrap_err()));
    }
    let outside = root.0.join("outside");
    std::fs::rename(&path, &outside).unwrap();
    std::fs::write(&outside, exe).unwrap();
    std::os::unix::fs::symlink(outside, &path).unwrap();
    assert!(recorded_have_list(&dir, &records).is_empty());
    assert!(verify(&have).is_err());
}
