use std::{env, fs};

fn main() {
    // This script runs on HOST, which need not be a supported target. Never
    // choose or execute an image using the build script's own cfg values.
    let host = env::var("HOST").unwrap();
    let target = env::var("TARGET").unwrap();
    let (arch, directive, words_per_slot, max_word) = match target.as_str() {
        "x86_64-unknown-linux-gnu" | "x86_64-apple-darwin" => ("x86_64", ".byte", 32, 255),
        "aarch64-unknown-linux-gnu" | "aarch64-apple-darwin" => {
            ("aarch64", ".inst", 64 / 4, u32::MAX)
        }
        _ => panic!("unsupported form-abi target {target} (host {host})"),
    };
    assert_eq!(
        env::var("CARGO_CFG_TARGET_ARCH").unwrap(),
        arch,
        "wrong architecture for {target}"
    );

    // The generator supplies trusted native code. Check the assembly envelope
    // so labels, padding or truncated slots cannot change the dispatch layout.
    let path = format!("images/{arch}.s");
    println!("cargo::rerun-if-changed={path}");
    let image = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{target}: {path}: {e}"));
    let mut words = 0;
    for line in image.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let (op, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        assert_eq!(op, directive, "unexpected directive in {path}");
        for value in args.split(',').map(str::trim) {
            let word = match value.strip_prefix("0x") {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => value.parse::<u32>(),
            };
            assert!(
                word.is_ok_and(|n| n <= max_word),
                "invalid {directive} in {path}: {value}"
            );
            words += 1;
        }
    }
    assert_eq!(words, 22 * words_per_slot, "wrong image size in {path}");
    println!("cargo::rustc-env=FORM_ABI_TARGET={target}");
}
