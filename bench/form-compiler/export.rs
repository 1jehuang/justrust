//! Communication with platforms.py for one closed fixture, not a general loader.
use super::*;
use std::fmt::Write;

#[test]
fn emit_fixture() {
    const SRC: &str = include_str!("corpus.rs");
    let mut f = FilePilot::new(32);
    // Exercise actual edit discovery and replacement, not just a fresh parse.
    let first = SRC.replace("2309737967u32", "7");
    assert_ne!(first, SRC);
    assert_eq!(f.check(&first), 0);
    assert_eq!(f.check(SRC), 0);
    assert_eq!(f.p.checked(), 1);
    let mut clean = FilePilot::new(32);
    assert_eq!(clean.check(SRC), 0);
    for id in 0..22 {
        let name = format!("f{id}");
        assert_eq!(f.id(&name), Some(id));
        assert_eq!(clean.id(&name), Some(id));
    }
    let mut records = String::new();
    for (isa, arch, stride) in [(1, "x86_64", 32), (2, "aarch64", 64)] {
        let mut bytes = vec![0xa5; 32 * stride];
        let mut fresh = vec![0; bytes.len()];
        assert_eq!(f.p.export(2, isa, &mut bytes), 0);
        assert_eq!(clean.p.export(1, isa, &mut fresh), 0);
        assert_eq!(bytes, fresh);
        assert!(bytes[22 * stride..].iter().all(|&byte| byte == 0));
        for (i, slot) in bytes[..22 * stride].chunks_exact(stride).enumerate() {
            write!(records, "form-slot {arch} {i} ").unwrap();
            for b in slot {
                write!(records, "{b:02x}").unwrap();
            }
            records.push('\n');
        }
    }
    println!("\n{records}");
}
