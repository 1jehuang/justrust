#[cfg(not(target_os = "macos"))]
compile_error!("expected a macOS binary");

unsafe extern "C" {
    fn answer() -> i32;
    #[cfg(feature = "headers")]
    fn framework_headers() -> i32;
    #[cfg(feature = "objc")]
    fn foundation_strings() -> i32;
}

#[cfg(feature = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFAbsoluteTimeGetCurrent() -> f64;
}

#[cfg(feature = "headers")]
#[link(name = "iconv")]
unsafe extern "C" {
    fn iconv_open(
        to: *const std::ffi::c_char,
        from: *const std::ffi::c_char,
    ) -> *mut std::ffi::c_void;
    fn iconv_close(cd: *mut std::ffi::c_void) -> i32;
}

fn main() {
    assert_eq!(unsafe { answer() }, 42);
    #[cfg(feature = "framework")]
    assert!(unsafe { CFAbsoluteTimeGetCurrent() } > 0.0);
    #[cfg(feature = "headers")]
    {
        assert_eq!(unsafe { framework_headers() }, 1);
        let codec = unsafe { iconv_open(c"UTF-8".as_ptr(), c"UTF-8".as_ptr()) };
        assert_ne!(codec as isize, -1);
        assert_eq!(unsafe { iconv_close(codec) }, 0);
    }
    #[cfg(feature = "objc")]
    assert_eq!(unsafe { foundation_strings() }, 1);
    std::fs::write("ran", std::env::consts::ARCH).unwrap();
}

#[test]
fn darwin_c_archive() {
    assert_eq!(unsafe { answer() }, 42);
}
