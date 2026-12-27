//! AOT images are data on the compiler host. They are never made executable here.
use super::*;

unsafe extern "C" {
    fn jrExport(ctx: *const u64, expected: u64, isa: usize, out: *mut u8, bytes: usize) -> usize;
}

impl Pilot {
    pub(super) fn export(&self, generation: u64, isa: usize, out: &mut [u8]) -> usize {
        // SAFETY: initialized session, no concurrent edits, disjoint destination.
        // Form must check generation, state, ISA and capacity before any store.
        unsafe {
            jrExport(
                self.arena.ptr(),
                generation,
                isa,
                out.as_mut_ptr(),
                out.len(),
            )
        }
    }
}

#[test]
fn fresh_export_is_transactional_and_independent_of_jit() {
    let mut f = FilePilot::new(4);
    let mut guard = [0xa5; 256];
    assert_eq!(f.p.export(0, 2, &mut guard), 13);
    let source = "fn f0(x:u32)->u32{f1()+x} fn f1()->u32{7}";
    assert_eq!(f.check(source), 0);
    assert_eq!(f.p.export(0, 2, &mut guard), 3);
    for bad in [0, 3, usize::MAX] {
        assert_eq!(f.p.export(1, bad, &mut guard), 15);
    }
    assert_eq!(f.p.export(1, 1, &mut guard[..127]), 14);
    assert_eq!(f.p.export(1, 2, &mut guard[..255]), 14);
    // SAFETY: a null destination is a rejected request even with enough space.
    assert_eq!(
        unsafe { jrExport(f.p.arena.ptr(), 1, 2, ptr::null_mut(), 256) },
        14
    );
    assert_eq!(guard, [0xa5; 256]);

    let mut x86 = [0xa5; 128];
    let mut arm = [0xa5; 256];
    assert_eq!(f.p.export(1, 1, &mut x86), 0);
    assert_eq!(f.p.export(1, 2, &mut arm), 0);
    assert_eq!(&x86[64..], &[0; 64]);
    assert_eq!(&arm[128..], &[0; 128]);
    assert_eq!(f.p.pending(), 2);
    assert!(!f.p.available(1, 0));
    assert_eq!(f.p.code(), &[0; 128]);
    f.build();
    assert_eq!(f.p.code(), &x86);
    assert_eq!(f.run("f0", 11), 18);

    assert_ne!(f.check("fn f0(x:u32)->u32{f1()+x}"), 0);
    assert_eq!(f.p.export(1, 2, &mut guard), 13);
    assert_eq!(guard, [0xa5; 256]);
    let edited = source.replace('7', "8");
    assert_eq!(f.check(&edited), 0);
    assert_eq!(f.p.export(1, 2, &mut guard), 3);
    assert_eq!(guard, [0xa5; 256]);
    assert_eq!(f.p.export(2, 2, &mut guard), 0);
    assert_eq!(&arm[..64], &guard[..64]);
    assert_ne!(&arm[64..128], &guard[64..128]);
    assert_eq!(f.p.pending(), 1);
    assert_eq!(f.p.code(), &x86);
    let mut fresh = FilePilot::new(4);
    assert_eq!(fresh.check(&edited), 0);
    assert_eq!(fresh.p.export(1, 2, &mut arm), 0);
    assert_eq!(arm, guard);
    f.build();
    assert_eq!(f.run("f0", 11), 19);
}

#[test]
fn arm_calls_reach_both_extreme_slots_and_clear_deletions() {
    const LAST: usize = 65535;
    let mut p = Pilot::new(LAST + 1);
    let mut buf = vec![0xa5; (LAST + 1) * 64 + 8];
    // Interpret BL independently: sign-extend imm26 and add to the instruction PC.
    let target = |image: &[u8], pc: usize| {
        let word = i32::from_le_bytes(image[pc..pc + 4].try_into().unwrap());
        assert_eq!((word as u32) >> 26, 0b100101);
        pc as i32 + ((word << 6) >> 4)
    };
    p.accept(&[
        (0, Some("fn f0()->u32{1}")),
        (LAST, Some("fn f65535()->u32{f0()+f0()}")),
    ]);
    assert_eq!(p.export(1, 2, &mut buf), 0);
    assert_eq!(target(&buf, LAST * 64 + 16), 0);
    assert_eq!(target(&buf, LAST * 64 + 32), 0);
    p.accept(&[
        (LAST, Some("fn f65535()->u32{2}")),
        (0, Some("fn f0()->u32{f65535()}")),
    ]);
    assert_eq!(p.export(2, 2, &mut buf), 0);
    assert_eq!(target(&buf, 16), (LAST * 64) as i32);
    p.accept(&[(0, None)]);
    assert_eq!(p.export(3, 2, &mut buf), 0);
    assert_eq!(&buf[..64], &[0; 64]);
    assert_eq!(&buf[(LAST + 1) * 64..], &[0xa5; 8]);
}
