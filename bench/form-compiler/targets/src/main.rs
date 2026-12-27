use std::arch::naked_asm;

// Form parses this file directly, without Rust attributes or preprocessing.
#[rustfmt::skip]
#[expect(clippy::bool_comparison, reason = "Form tests literal equality, not unary !")]
mod corpus;

const TARGET: &str = env!("FORM_ABI_TARGET");

// Each image shares one text symbol with its dispatcher. Only the start is
// aligned, so the linker cannot reorder slots or invalidate relative calls.
#[cfg(target_arch = "x86_64")]
const SLOT_BYTES: usize = 32;

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn dispatch(_x: u32, _byte_offset: usize) -> u32 {
    naked_asm!(
        "lea rax, [rip + 2f]",
        "add rax, rsi",
        "jmp rax",
        ".p2align 5",
        "2:",
        include_str!("../images/x86_64.s"),
    );
}

#[cfg(target_arch = "aarch64")]
const SLOT_BYTES: usize = 64;

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn dispatch(_x: u32, _byte_offset: usize) -> u32 {
    // Branch via IP0 for the slots' BTI C landing pads. Preserve w0 and LR.
    naked_asm!(
        "adr x16, 2f",
        "add x16, x16, x1",
        "br x16",
        ".p2align 6",
        "2:",
        include_str!("../images/aarch64.s"),
    );
}

fn rust_results(x: u32) -> [u32; 22] {
    use corpus::*;
    [
        f0(x),
        f1(x),
        f2(x),
        f3(x),
        f4(x),
        f5(x),
        f6(x),
        u32::from(f7(x)),
        u32::from(f8(x)),
        u32::from(f9(x)),
        u32::from(f10(x)),
        u32::from(f11(x)),
        u32::from(f12(x)),
        u32::from(f13(x)),
        u32::from(f14(x)),
        u32::from(f15(x)),
        u32::from(f16(x)),
        f17(x),
        f18(x),
        f19(x),
        f20(x),
        f21(),
    ]
}

fn main() {
    let boundaries = [
        0,
        1,
        4,
        5,
        8,
        9,
        10,
        31,
        255,
        65535,
        65536,
        u32::MAX / 17,
        u32::MAX / 17 + 1,
        0x7fff_ffff,
        0x8000_0000,
        u32::MAX,
    ];
    let mut seed = 67123u32;
    let random = (0..4096).map(|_| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed
    });
    let mut comparisons = 0;
    for x in boundaries.into_iter().chain(random) {
        for (slot, expected) in rust_results(x).into_iter().enumerate() {
            // SAFETY: the trusted Form image contains exactly these 22 slots
            // in declaration order. All return a full u32, including bools,
            // and the nullary slot ignores the input register.
            let actual = unsafe { dispatch(x, slot * SLOT_BYTES) };
            assert_eq!(actual, expected, "{TARGET}: f{slot}, input {x:#010x}");
            comparisons += 1;
        }
    }
    println!("form-abi {TARGET} {comparisons} comparisons passed");
}

#[test]
fn compare_all_slots() {
    // Serial libtest prints a partial line before invoking the test.
    println!();
    main();
}
