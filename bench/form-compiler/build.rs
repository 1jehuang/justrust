// Hosted test adapter. Keep the Form modules in separate assembler units so
// compiler-local labels remain local. Do not re-encode the generated assembly.
use std::{env, path::PathBuf, process::Command};

fn main() {
    assert_eq!(env::var("HOST").unwrap(), "x86_64-unknown-linux-gnu");
    assert_eq!(env::var("TARGET").unwrap(), "x86_64-unknown-linux-gnu");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut archive = Command::new("ar");
    archive.arg("crs").arg(out.join("libpilot.a"));
    for module in [
        "Policy", "Check", "Arena", "Parse", "Emit", "Shape", "Session", "Names", "Snapshot",
        "Window", "Aot",
    ] {
        let src = format!("asm/{module}.s");
        println!("cargo:rerun-if-changed={src}");
        let obj = out.join(format!("{module}.o"));
        assert!(
            Command::new("as")
                .args(["--64", "--noexecstack", "-o"])
                .arg(&obj)
                .arg(src)
                .status()
                .unwrap()
                .success()
        );
        archive.arg(obj);
    }
    assert!(archive.status().unwrap().success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=pilot");
}
