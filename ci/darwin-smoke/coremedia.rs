#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMClockGetHostTimeClock() -> *const std::ffi::c_void;
}
fn main() {
    assert!(!unsafe { CMClockGetHostTimeClock() }.is_null());
    println!("CoreMedia SDK link succeeded");
}
