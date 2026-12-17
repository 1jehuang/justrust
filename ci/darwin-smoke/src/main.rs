#[cfg(not(target_os = "macos"))]
compile_error!("expected a macOS binary");

unsafe extern "C" {
    fn answer() -> i32;
}

#[cfg(feature = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFAbsoluteTimeGetCurrent() -> f64;
}

fn main() {
    assert_eq!(unsafe { answer() }, 42);
    #[cfg(feature = "framework")]
    assert!(unsafe { CFAbsoluteTimeGetCurrent() } > 0.0);
    std::fs::write("ran", std::env::consts::ARCH).unwrap();
}

#[test]
fn darwin_c_archive() {
    assert_eq!(unsafe { answer() }, 42);
}
