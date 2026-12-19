fn banner() -> String {
    format!("{} {}", include_str!("banner.txt"), std::env::consts::ARCH)
}

fn main() {
    println!("{}", banner());
}

#[test]
fn release_arch() {
    assert_eq!(std::env::consts::OS, "macos");
    assert_eq!(banner(), "release-tool aarch64");
}
