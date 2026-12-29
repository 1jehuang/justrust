use super::*;
use crate::ir::MAX_ELEMENTS;

#[test]
fn widths_follow_later_assignments_and_tail_results() {
    let p = parse(
        r#"
        fn steps(mut n: u64) -> u32 {
            let mut count = 0;
            while n != 1 {
                n = if n % 2 == 0 { n / 2 } else { 3 * n + 1 };
                count += 1;
            }
            count
        }
        fn main() {
            let mut best = 0;
            let mut start = 0;
            for n in 1..10000u64 {
                let len = steps(n);
                if len > best { best = len; start = n; }
            }
            println!("{{{}}} {}", start, best);
        }
    "#,
    )
    .unwrap();
    assert!(p.code.contains(&Inst::new(Op::Mul, 64)));
    assert!(p.code.contains(&Inst::new(Op::Add, 32)));
    assert!(p.code.contains(&Inst::new(Op::Gt, 32)));
    assert!(p.code.contains(&Inst::new(Op::Store, (-8i32) as u32)));
    assert_eq!(p.data, b"{} \n");
}

#[test]
fn forward_recursion_and_frame_offsets() {
    let p = parse(
        "fn main(){sum(0,3);} fn sum(a:u64,n:u64)->u64 {
        if n == 0 {return a;} sum(a+n,n-1)
    }",
    )
    .unwrap();
    let targets: Vec<_> = p
        .code
        .iter()
        .filter(|i| i.op == Op::Call)
        .map(|i| i.a)
        .collect();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0], targets[1]);
    assert_eq!(p.code[targets[0] as usize].op, Op::Enter);
    assert!(p.code.contains(&Inst::new(Op::Load, 24)));
    assert!(p.code.contains(&Inst::new(Op::Load, 16)));
    assert!(p.code.contains(&Inst::new(Op::Ret, 2)));
}

#[test]
fn maps_reference_enter_and_checked_indices() {
    let p = parse(
        r#"
        fn main() { println!("{} {}", A[0], B[N-1]); }
        const A: [u32;2] = [mix(0x1234_5678),mix(42),];
        const B: [u32;N] = {
            let mut t = [0; N]; let mut i = 0;
            while i < N { t[i] = mix(i as u32); i += 1; } t
        };
        const N:usize = 3;
        const fn mix(x:u32)->u32 {
            let mut x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x ^= x >> 16;
            x.rotate_left(7).rotate_right(1)
        }
    "#,
    )
    .unwrap();
    assert_eq!(
        &p.data[..20],
        &[
            0x78, 0x56, 0x34, 0x12, 42, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0
        ]
    );
    assert_eq!(p.maps.len(), 2);
    for (map, (offset, len)) in p.maps.iter().zip([(0, 2), (8, 3)]) {
        assert_eq!((map.offset, map.len), (offset, len));
        assert_eq!(p.code[map.function].op, Op::Enter);
        assert_ne!(map.function, p.main);
        assert!(p.code.windows(2).any(|w| w
            == [
                Inst::new(Op::Bounds, len as u32),
                Inst::new(Op::Index, offset as u32)
            ]));
    }
    for op in [Op::Mul, Op::Add] {
        assert!(p.code.contains(&Inst { op, a: 32, b: 1 }));
    }
    assert!(p.code.contains(&Inst::new(Op::Shr, 32)));
}

#[test]
fn malformed_or_unsupported_is_not_silently_lowered() {
    for src in [
        "fn main(){ let x=1; x=2; }",
        "fn main(){ {let x=0;} x; }",
        "fn main(){ let n:u32=2u64; }",
        "fn main(){ if 1 {} }",
        "fn main(){ let x:u32=4294967296; }",
        "fn main(){ /*",
        "fn main(){ f(1); } fn f(){}",
        "fn main(){ let a=1; a(); }",
        "fn main(){println!(\"{}\",0-1);}",
        "fn main(){2147483648;}",
        "fn main(){println!(\"{}\");}",
        "fn main(){} fn main(){}",
        "fn main(){} const C:usize=1; fn f(C:u32){}",
        "fn main(){} const fn f(x:u32)->u32{x/2}",
        "fn main(){} const A:[u32;2]=[f(1)]; const fn f(x:u32)->u32{x}",
        "fn main(){} const A:[u32;1]=[f(1)]; fn f(x:u32)->u32{x}",
    ] {
        assert!(parse(src).is_err(), "accepted {src}");
    }
}

#[test]
fn bounded_inputs() {
    assert!(parse(&" ".repeat(MAX_SOURCE + 1)).is_err());
    let nested = format!("fn main(){{{}true;}}", "!".repeat(MAX_DEPTH + 1));
    assert!(parse(&nested).is_err());
    let locals = format!(
        "fn main(){{{}}}",
        "let x=1;".repeat(MAX_LOCALS as usize + 1)
    );
    assert!(parse(&locals).is_err());
    let table = format!("fn main(){{}} const A:[u32;{}]=[];", MAX_ELEMENTS + 1);
    assert!(
        parse(&table)
            .unwrap_err()
            .to_string()
            .contains("table length")
    );
}
