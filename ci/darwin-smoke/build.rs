fn main() {
    assert_eq!(std::env::consts::OS, "linux");
    let cpu = match std::env::var("TARGET").unwrap().as_str() {
        "aarch64-apple-darwin" => "__aarch64__",
        "x86_64-apple-darwin" => "__x86_64__",
        target => panic!("unexpected Darwin target: {target}"),
    };
    let native = |file: &str| {
        println!("cargo:rerun-if-changed={file}");
        let mut build = cc::Build::new();
        build
            .file(file)
            .define("EXPECTED_CPU", cpu)
            .warnings_into_errors(true);
        build
    };

    let mut c = native("answer.c");
    if cfg!(feature = "headers") {
        c.define("CHECK_FRAMEWORK_HEADERS", None);
        // CoreFoundation is already linked by the Rust framework feature.
        for name in [
            "Security",
            "IOKit",
            "SystemConfiguration",
            "CoreGraphics",
            "CoreAudio",
            "AudioUnit",
        ] {
            println!("cargo:rustc-link-lib=framework={name}");
        }
    }
    c.compile("answer");

    if cfg!(feature = "objc") {
        native("foundation.m")
            .flag("-fno-objc-arc")
            .compile("foundation");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=objc");
    }
}
