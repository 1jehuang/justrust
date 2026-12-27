use super::*;

#[path = "sessions.rs"]
mod sessions;

#[test]
fn edit_two_bodies_and_run_unchanged_caller() {
    let mut p = Pilot::new(8);
    p.accept(&[
        (3, Some("pub fn f3(x: u32) -> u32 { f0(x) - f7() }")),
        (7, Some("fn f7() -> u32 { 2 }")),
        (0, Some("fn f0(x: u32) -> u32 { 3 * x }")),
    ]);
    assert_eq!(
        (p.checked(), p.shaped(), p.pending(), p.emitted()),
        (3, 3, 3, 0)
    );
    assert!(!p.available(1, 3));
    p.build();
    let caller = p.code()[96..128].to_owned();
    assert_eq!(p.run(3, 10), 28);
    p.accept(&[
        (0, Some("fn f0(x: u32) -> u32 { 4 * x }")),
        (7, Some("fn f7() -> u32 { 3 }")),
    ]);
    assert_eq!((p.checked(), p.shaped(), p.pending()), (2, 0, 2));
    assert!(!p.available(2, 3));
    p.build();
    assert_eq!(p.emitted(), 2);
    assert_eq!(p.code()[96..128], caller);
    assert_eq!(p.run(3, 10), 37);
    println!("native f3(10): 28 -> 37, two slots changed, caller untouched");
}

// Compile the same source through the Rust compiler and Form. Test every
// supported operation, both call positions, bools and overflow boundaries.
macro_rules! oracle {
    ($($id:literal => fn $name:ident($arg:ident: u32) -> $ty:ident $body:block;)*) => {{
        $(fn $name($arg: u32) -> $ty $body)*
        let mut p = Pilot::new(32);
        p.accept(&[$(($id, Some(stringify!(fn $name($arg: u32) -> $ty $body)))),*]);
        p.build();
        for input in [0u32, 1, 4, 9, 10, 31, 255, 0x8000_0000, u32::MAX] {
            $(assert_eq!(p.run($id, input), $name(input) as u32,
                         "f{}({})", $id, input);)*
        }
    }}
}

#[test]
#[expect(
    clippy::bool_comparison,
    reason = "the shared Rust and Form fixture must exercise literal equality, not unsupported unary !"
)]
fn differential_against_rust() {
    oracle! {
        0 => fn f0(x: u32) -> u32 { x };
        1 => fn f1(x: u32) -> u32 { x + 1 };
        2 => fn f2(x: u32) -> u32 { 4 - x };
        3 => fn f3(x: u32) -> u32 { x * 17 };
        4 => fn f4(x: u32) -> u32 { x ^ 4294967295u32 };
        5 => fn f5(x: u32) -> u32 { f3(x) & x };
        6 => fn f6(x: u32) -> u32 { x | f1(x) };
        7 => fn f7(x: u32) -> bool { x == 9 };
        8 => fn f8(x: u32) -> bool { x < 9 };
        9 => fn f9(x: u32) -> bool { 9 != x };
        10 => fn f10(x: u32) -> bool { x <= 9 };
        11 => fn f11(x: u32) -> bool { x > 9 };
        12 => fn f12(x: u32) -> bool { x >= 9 };
        13 => fn f13(x: u32) -> bool { f7(x) | f8(x) };
        14 => fn f14(x: u32) -> bool { f9(x) ^ true };
        15 => fn f15(x: u32) -> bool { false == f11(x) };
        16 => fn f16(x: u32) -> bool { f4(x) < f3(x) };
        17 => fn f17(x: u32) -> u32 { f2(x) - f2(x) };
        18 => fn f18(x: u32) -> u32 { f19(x) * f3(x) };
        19 => fn f19(x: u32) -> u32 { f0(x) + x };
    }
}

#[test]
fn rejected_batch_never_leaks_and_recovery_is_relative_to_last_good() {
    let mut p = Pilot::new(8);
    p.accept(&[
        (0, Some("fn f0()->u32{7}")),
        (1, Some("fn f1()->u32{f0()+3}")),
    ]);
    p.build();
    let before = p.code().to_vec();
    for (edits, reason) in [
        (vec![(0, Some("fn f0()->u32{8}")), (1, Some("fn f1()"))], 1),
        (vec![(0, Some("fn f1()->bool{true}"))], 2),
        (vec![(8, None)], 4),
        (vec![(0, None), (0, Some("fn f0()->u32{9}"))], 5),
        (vec![(0, None)], 6),
        (vec![(0, Some("fn f0(x:u32)->u32{x}"))], 7),
        (vec![(2, Some("fn f2()->u32{x}"))], 8),
        (vec![(0, Some("fn f0()->bool{true}"))], 9),
        (
            vec![
                (0, Some("fn f0()->bool{true}")),
                (1, Some("fn f1()->u32{f0()+3}")),
            ],
            9,
        ),
        (vec![(3, Some("fn f3()->u32{4294967295u32+1}"))], 10),
        (vec![(0, Some("fn f0()->u32{f1()}"))], 11),
    ] {
        assert_eq!(p.check(&edits), reason, "{edits:?}");
        assert_eq!(p.generation(), 1);
        assert_eq!(p.build_at(1), 13);
        assert!(!p.available(1, 1));
        assert_eq!(p.pending(), 0);
        assert_eq!(p.code(), before);
    }
    // Recover without replacing the first definition, which must still be 7.
    p.accept(&[(1, Some("fn f1()->u32{f0()+4}"))]);
    p.build();
    assert_eq!(p.run(1, 0), 11);
    assert_eq!(p.check_at(1, &[(0, None)]), 3);
    assert_eq!(p.build_at(1), 3);
    assert!(!p.available(1, 1));
    assert_eq!(p.run(1, 0), 11);
}

#[test]
fn check_only_coalesces_then_retargets_and_deletes() {
    let mut p = Pilot::new(6);
    p.accept(&[
        (0, Some("fn f0()->u32{1}")),
        (1, Some("fn f1()->u32{f0()+f0()}")),
        (2, Some("fn f2()->u32{f1()}")),
        (3, Some("fn f3()->u32{8}")),
    ]);
    p.accept(&[(0, Some("fn f0()->u32{9}"))]);
    assert_eq!((p.checked(), p.shaped(), p.pending()), (1, 0, 4));
    assert!(p.code().iter().all(|b| *b == 0));
    assert_eq!(p.check(&[(4, Some("fn f4()->bool{0}"))]), 9);
    assert_eq!(p.pending(), 4);
    p.accept(&[(0, Some("fn f0()->u32{10}"))]);
    p.build();
    assert_eq!(p.emitted(), 4);
    assert_eq!(p.run(2, 0), 20);
    p.accept(&[(1, Some(" \tfn f1 ( ) -> u32 { f0() + f0() }\n"))]);
    assert_eq!((p.checked(), p.shaped(), p.pending()), (0, 0, 0));
    p.build();
    assert_eq!(p.emitted(), 0);
    // Replace one of two identical edges. The remaining one must still exist.
    p.accept(&[(1, Some("fn f1()->u32{f3()+f0()}"))]);
    assert_eq!(p.shaped(), 2);
    assert_eq!(p.check(&[(0, None)]), 6);
    assert_eq!(p.error().0, 1);
    // Delete and replace a caller together, in either order, after a failure.
    p.accept(&[(0, None), (1, Some("fn f1()->u32{f3()+4}"))]);
    p.build();
    assert_eq!(p.run(2, 0), 12);
    assert!(!p.available(p.generation(), 0));
    assert!(p.code()[..32].iter().all(|b| *b == 0));
    // Slot zero is reused with a different signature. No stale subscribers.
    p.accept(&[(0, Some("fn f0()->bool{true}"))]);
    assert_eq!(p.checked(), 1);
    p.accept(&[
        (1, Some("fn f1()->u32{5}")),
        (3, Some("fn f3(x:u32)->u32{x}")),
    ]);
    p.build();
    assert_eq!(p.run(2, 0), 5);
    assert_eq!(p.run(0, 0), 1);
}

#[test]
fn malformed_or_unsupported_never_becomes_a_success() {
    let mut p = Pilot::new(4);
    let whole = "pub fn f0(x:u32) -> bool { x <= 123u32 }";
    for i in 0..whole.len() {
        assert_ne!(p.check(&[(0, Some(&whole[..i]))]), 0, "prefix {i}");
        assert!(p.error().1 <= i as u64);
    }
    for bad in [
        "fn f0()->u32{0}junk",
        "fn f0()->u32{0}\0",
        "fn f0()->u32{0} // tail",
        "fn f0()->u32{12345678901234567890}",
        "fn f0()->u32{4294967296u32}",
        "fn f0()->u32{f65536()}",
        "fn f0()->u32{01}",
        "fn f00()->u32{0}",
        "fnf0()->u32{0}",
        "pubfn f0()->u32{0}",
        "fn f0()->u32{é}",
        "fn f0()->bool{true||false}",
        "fn f0()->bool{true+true}",
        "fn f0()->u32{0-1}",
        "fn f0()->u32{65536*65536}",
        "fn f0()->u32{0b10}",
        "fn f0()->u32{1+2+3}",
        "fn f0()->u32{f0()}",
        "fn f0()->u32{f4()}",
        "fn f0()->u32{f1(x)}",
        "fn f0()->bool{true==0}",
        "fn f0<T>()->u32{0}",
        "async fn f0()->bool{true}",
        "fn f0()->u32{!0}",
    ] {
        assert_ne!(p.check(&[(0, Some(bad))]), 0, "accepted {bad:?}");
        assert_eq!(p.generation(), 0);
        assert!(!p.available(0, 0));
    }
    let long = " ".repeat(65536);
    assert_eq!(p.check(&[(0, Some(&long))]), 4);
    p.accept(&[(0, Some(whole))]);
    p.build();
    assert_eq!(p.run(0, 123), 1);
    assert_eq!(p.run(0, 124), 0);
}

fn all_items(src: &[String]) -> Vec<(usize, Option<&str>)> {
    src.iter()
        .enumerate()
        .map(|(i, s)| (i, Some(s.as_str())))
        .collect()
}

#[test]
fn graph_limits_are_transactional_and_follow_reverse_edges() {
    let mut p = Pilot::new(514);
    let mut src = vec![String::from("fn f0()->u32{42}")];
    for i in 1..512 {
        src.push(format!("fn f{i}()->u32{{f{}()}}", i - 1));
    }
    let mut edits = all_items(&src);
    edits.reverse();
    p.accept(&edits);
    p.build();
    assert_eq!(p.run(511, 0), 42);
    // The excessive depth is visible only at an OLD, unedited consumer.
    assert_eq!(
        p.check(&[
            (0, Some("fn f0()->u32{f512()}")),
            (512, Some("fn f512()->u32{1}"))
        ]),
        12
    );
    assert_eq!(p.error().0, 511);
    assert_eq!(p.check(&[(0, Some("fn f0()->u32{f511()}"))]), 11);
    p.accept(&[(0, Some("fn f0()->u32{43}"))]);
    assert_eq!(p.shaped(), 0);
    p.build();
    assert_eq!(p.run(511, 0), 43);
    let mut exponential = vec![String::from("fn f0()->u32{1}")];
    for i in 1..21 {
        let prev = i - 1;
        exponential.push(format!("fn f{i}()->u32{{f{prev}()+f{prev}()}}"));
    }
    let mut q = Pilot::new(21);
    assert_eq!(q.check(&all_items(&exponential)), 12);
    assert_eq!(q.pending(), 0);
    q.accept(&all_items(&exponential[..20]));
    q.build();
    assert_eq!(q.run(19, 0), 1 << 19);
}

#[test]
fn sparse_max_slot_and_abi_change() {
    // SAFETY: jrBytes is pure and rejects capacities before multiplying.
    unsafe {
        assert_eq!(jrBytes(0), 0);
        assert_eq!(jrBytes(65537), 0);
    }
    let mut p = Pilot::new(65536);
    p.accept(&[
        (0, Some("fn f0()->bool{f65535()}")),
        (65535, Some("fn f65535()->bool{false}")),
    ]);
    p.build();
    assert_eq!(p.run(0, 0), 0);
    p.accept(&[
        (65535, Some("fn f65535(x:u32)->u32{f0(x)}")),
        (0, Some("fn f0(x:u32)->u32{x^9}")),
    ]);
    p.build();
    assert_eq!(p.run(65535, 16), 25);
    assert!(!p.available(p.generation(), 65536));
}

#[test]
fn replay_against_fresh_images_and_independent_values() {
    // Change the old graph as well as literals. Verify every function after
    // every revision, including ones not on the edited function's call chain.
    const N: usize = 64;
    let mut live = Pilot::new(N);
    let mut graph = [(0usize, 0u32); N];
    let mut src = vec![String::new(); N];
    let mut seed = 67123u32;
    let mut next = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed >> 8
    };
    for step in 0..128 {
        let mut changed = Vec::new();
        let batch = if step == 0 {
            N
        } else {
            next() as usize % 7 + 1
        };
        let start = next() as usize % N;
        for i in 0..batch {
            let id = (start + 11 * i) % N;
            let dep = next() as usize % id.max(1);
            let value = next();
            graph[id] = (dep, value);
            let lhs = if id == 0 {
                "x".to_string()
            } else {
                format!("f{dep}(x)")
            };
            src[id] = format!("fn f{id}(x:u32)->u32{{{lhs}+{value}}}");
            changed.push(id);
        }
        if step % 9 == 1 {
            let old = live.generation();
            let error = live.check(&[(0, Some("fn f0(x:u32)->u32{f0(x)}"))]);
            assert_eq!(error, 11);
            assert_eq!(live.generation(), old);
            assert!(!live.available(old, 1));
        }
        let delta: Vec<_> = changed
            .iter()
            .map(|&id| (id, Some(src[id].as_str())))
            .collect();
        live.accept(&delta);
        live.build();
        let mut clean = Pilot::new(N);
        clean.accept(&all_items(&src));
        clean.build();
        assert_eq!(clean.code(), live.code(), "step {step}");
        let input = next().wrapping_mul(9907);
        let mut expected = [input; N];
        for (id, &(dep, value)) in graph.iter().enumerate() {
            expected[id] = expected[dep].wrapping_add(value);
            assert_eq!(live.run(id, input), expected[id], "step {step}, f{id}");
            assert_eq!(clean.run(id, input), expected[id]);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Body,
    Spread,
    Edge,
    Retarget,
    Dense,
}

struct Revision {
    items: Vec<String>,
    delta: Vec<usize>,
    answer: u32,
}

// A fanout graph. f2 calls both leaves, all remaining functions depend on f2.
// Inputs and independent expected results are produced before either timer.
fn workload(n: usize, steps: usize, kind: Change) -> Vec<Revision> {
    (0..steps)
        .map(|step| {
            let value = if matches!(kind, Change::Edge | Change::Retarget) {
                0
            } else {
                step as u32
            };
            let mut items = vec![
                format!("fn f0(x:u32)->u32{{x+{value}}}"),
                format!("fn f1(x:u32)->u32{{x*{}}}", value + 2),
            ];
            let a = 41 + value;
            let b = 41 * (value + 2);
            let (expr, result) = if kind == Change::Edge && step % 2 == 1 {
                ("f1(x)-f0(x)", b.wrapping_sub(a))
            } else if kind == Change::Retarget && step % 2 == 1 {
                ("f1(x)-f1(x)", 0)
            } else if kind == Change::Dense && step % 2 == 1 {
                ("f0(x)+f1(x)", a + b)
            } else {
                ("f0(x)-f1(x)", a.wrapping_sub(b))
            };
            items.push(format!("fn f2(x:u32)->u32{{{expr}}}"));
            let suffix = if kind == Change::Dense { value } else { 0 };
            for id in 3..n {
                items.push(format!(
                    "fn f{id}(x:u32)->u32{{f2(x)^{}}}",
                    id as u32 + suffix
                ));
            }
            let answer = result ^ ((n - 1) as u32 + suffix);
            let delta = match (step, kind) {
                (0, _) | (_, Change::Dense) => (0..n).collect(),
                (_, Change::Edge | Change::Retarget) => vec![2],
                (_, Change::Body | Change::Spread) => vec![0, 1],
            };
            Revision {
                items,
                delta,
                answer,
            }
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Fresh,
    Scan,
    Delta,
}

// Timed from a new session, including first compile, allocation, delta packing,
// checking, codegen, making the image executable, a native call, and teardown.
fn replay(revs: &[Revision], mode: Mode) -> (u128, [u64; 3]) {
    let start = std::time::Instant::now();
    let mut counts = [0; 3];
    let mut state = None;
    for rev in revs {
        let n = rev.items.len();
        let p = state.get_or_insert_with(|| Pilot::new(n));
        let edits = if mode == Mode::Delta {
            rev.delta
                .iter()
                .map(|&i| (i, Some(rev.items[i].as_str())))
                .collect()
        } else {
            all_items(&rev.items)
        };
        p.accept(&edits);
        p.build();
        assert_eq!(p.run(n - 1, 41), rev.answer);
        counts[0] += p.checked();
        counts[1] += p.shaped();
        counts[2] += p.emitted();
        if mode == Mode::Fresh {
            drop(state.take());
        }
    }
    drop(state);
    (start.elapsed().as_nanos(), counts)
}

#[test]
#[ignore = "run with run.py --measure"]
fn session_comparison() {
    const TRIALS: usize = 36;
    // Balance all six permutations. No discarded runs, no prewarmed session.
    let orders = [
        [0, 1, 2],
        [2, 1, 0],
        [1, 2, 0],
        [0, 2, 1],
        [2, 0, 1],
        [1, 0, 2],
    ];
    let modes = [Mode::Fresh, Mode::Scan, Mode::Delta];
    for (n, steps, kind) in [
        (4096, 1, Change::Body),
        (16, 6, Change::Body),
        (4096, 2, Change::Body),
        (4096, 6, Change::Body),
        (4096, 16, Change::Body),
        (4096, 6, Change::Edge),
        (4096, 6, Change::Dense),
    ] {
        let revs = workload(n, steps, kind);
        let mut samples = [[0u128; TRIALS]; 3];
        let mut totals = [[0u64; 3]; 3];
        for trial in 0..TRIALS {
            for which in orders[trial % orders.len()] {
                let (ns, work) = replay(&revs, modes[which]);
                samples[which][trial] = ns;
                if trial == 0 {
                    totals[which] = work;
                } else {
                    assert_eq!(totals[which], work);
                }
            }
        }
        let full = (n * steps) as u64;
        assert_eq!(totals[0], [full; 3]);
        let partial = match kind {
            Change::Body | Change::Spread => 2,
            Change::Edge | Change::Retarget => 1,
            Change::Dense => n,
        };
        let touched = (n + (steps - 1) * partial) as u64;
        let shapes = if matches!(kind, Change::Edge | Change::Retarget) {
            n + (steps - 1) * (n - 2)
        } else {
            n
        };
        assert_eq!(totals[2], [touched, shapes as u64, touched]);
        assert_eq!(totals[1], totals[2]);
        let wins = samples[2]
            .iter()
            .zip(samples[0])
            .filter(|(d, f)| **d < *f)
            .count();
        let stats = samples.map(|mut a| {
            a.sort_unstable();
            let median = (a[TRIALS / 2 - 1] + a[TRIALS / 2]) / 2;
            [
                median,
                a[(95 * TRIALS).div_ceil(100) - 1],
                a.iter().sum::<u128>(),
            ]
        });
        println!(
            "session n={n} steps={steps} {kind:?} fresh/scan/delta [median,p95,sum] ns {stats:?} delta_work={:?} wins_vs_fresh={wins}/{TRIALS}",
            totals[2]
        );
    }
}

#[test]
fn overlapping_signature_changes_check_each_owner_once_and_report_lowest_error() {
    let mut p = Pilot::new(4);
    let start = [
        (0, Some("fn f0()->u32{1}")),
        (1, Some("fn f1()->u32{1}")),
        (2, Some("fn f2()->u32{f0()}")),
    ];
    p.accept(&start);
    p.build();
    let change = (0, Some("fn f0()->bool{true}"));
    let missing = (1, Some("fn f1()->u32{f3()}"));
    let mut fresh = Pilot::new(4);
    assert_eq!(fresh.check(&[change, missing, start[2]]), 6);
    assert_eq!(fresh.error().0, 1);
    for edits in [[change, missing], [missing, change]] {
        assert_eq!(p.check(&edits), 6);
        assert_eq!(p.error(), fresh.error());
        assert_eq!(p.checked(), 3);
        assert_eq!(p.generation(), 1);
        assert_eq!(p.build_at(1), 13);
    }
    p.accept(&[
        (2, Some("fn f2()->bool{f0()==f0()}")),
        (3, Some("fn f3()->bool{f0()==f1()}")),
    ]);
    p.build();
    let before = p.code()[64..].to_vec();
    p.accept(&[change, (1, Some("fn f1()->bool{false}"))]);
    assert_eq!((p.checked(), p.shaped(), p.pending()), (4, 0, 2));
    p.build();
    assert_eq!(p.emitted(), 2);
    assert_eq!(&p.code()[64..], &before);
    assert_eq!(p.run(2, 0), 1);
    assert_eq!(p.run(3, 0), 0);
    p.accept(&[(3, None)]);
    p.build();
    p.accept(&[start[0]]);
    assert_eq!(p.checked(), 2);
    p.build();
    assert_eq!(p.emitted(), 1);
    assert_eq!(p.run(2, 0), 1);
}
