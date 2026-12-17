fn main() {
    assert_eq!(std::env::consts::OS, "linux");
    cc::Build::new().file("answer.c").compile("answer");
}
