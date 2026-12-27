pub fn f0(x: u32) -> u32 { x }
pub fn f1(x: u32) -> u32 { x + 1 }
pub fn f2(x: u32) -> u32 { 4 - x }
pub fn f3(x: u32) -> u32 { x * 17 }
pub fn f4(x: u32) -> u32 { x ^ 4294967295u32 }
pub fn f5(x: u32) -> u32 { f3(x) & x }
pub fn f6(x: u32) -> u32 { x | f1(x) }
pub fn f7(x: u32) -> bool { x == 9 }
pub fn f8(x: u32) -> bool { x < 9 }
pub fn f9(x: u32) -> bool { 9 != x }
pub fn f10(x: u32) -> bool { x <= 9 }
pub fn f11(x: u32) -> bool { x > 9 }
pub fn f12(x: u32) -> bool { x >= 9 }
pub fn f13(x: u32) -> bool { f7(x) | f8(x) }
pub fn f14(x: u32) -> bool { f9(x) ^ true }
pub fn f15(x: u32) -> bool { false == f11(x) }
pub fn f16(x: u32) -> bool { f4(x) < f3(x) }
pub fn f17(x: u32) -> u32 { f2(x) - f2(x) }
pub fn f18(x: u32) -> u32 { f19(x) * f3(x) }
pub fn f19(x: u32) -> u32 { f0(x) + x }
pub fn f20(x: u32) -> u32 { x - f21() }
pub fn f21() -> u32 { 2309737967u32 }
