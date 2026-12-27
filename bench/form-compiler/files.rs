use super::*;

#[test]
fn reordered_quotes_keep_ids_and_only_rebuild_changed_bodies() {
    let mut file = FilePilot::new(4);
    let quote = "pub fn net_cost(x: u32) -> u32 { line_sum(x) + ship_fee() }
                 fn line_sum(x: u32) -> u32 { 13 * x }
                 fn ship_fee() -> u32 { 4 + 3 }";
    assert_eq!(file.check(quote), 0);
    let names = ["net_cost", "line_sum", "ship_fee"];
    let ids = names.map(|name| file.id(name).unwrap());
    file.build();
    for x in [0, 1, 7, 1000] {
        assert_eq!(file.run("net_cost", x), 13 * x + (4 + 3));
    }

    let reordered = "fn ship_fee()->u32{4+3}\r\n\tfn line_sum(x:u32)->u32{13*x}
                     pub fn net_cost(x:u32)->u32{line_sum(x)+ship_fee()}";
    for src in [quote, reordered] {
        assert_eq!(file.check(src), 0);
        assert_eq!(names.map(|name| file.id(name).unwrap()), ids);
        assert_eq!((file.p.checked(), file.p.pending()), (0, 0));
        file.build();
        assert_eq!(file.p.emitted(), 0);
        assert_eq!(file.run("net_cost", 7), 13 * 7 + (4 + 3));
    }

    let revised = "fn line_sum(x: u32) -> u32 { x * 17 }
                   pub fn net_cost(x: u32) -> u32 { line_sum(x) + ship_fee() }
                   fn ship_fee() -> u32 { 7 - 2 }";
    assert_eq!(file.check(revised), 0);
    assert_eq!(names.map(|name| file.id(name).unwrap()), ids);
    assert_eq!(
        (file.p.checked(), file.p.shaped(), file.p.pending()),
        (2, 0, 2)
    );
    assert!(!file.p.available(file.p.generation(), ids[0]));
    file.build();
    assert_eq!(file.p.emitted(), 2);
    for x in [0, 1, 7, 1000] {
        assert_eq!(file.run("net_cost", x), x * 17 + (7 - 2));
    }
}

#[test]
fn rejected_files_preserve_definitions_and_symbol_budget() {
    let mut file = FilePilot::new(4);
    let base = "pub fn is_ready(x:u32)->bool{x>=min_qty()} fn min_qty()->u32{5}";
    assert_eq!(file.check(base), 0);
    file.build();
    let generation = file.p.generation();
    let caller = file.id("is_ready").unwrap();
    let callee = file.id("min_qty").unwrap();
    for bad in [
        "pub fn is_ready(x:u32)->bool{x>=min_qty()}",
        "fn min_qty()->u32{12} pub fn is_ready(x:u32)->bool{x>=lost_1()}",
        "fn min_qty()->u32{5} fn min_qty()->u32{5}",
        "fn dup_1()->u32{1} fn dup_1()->u32{2}",
        "fn new_1()->u32{1} fn new_2()->bool{3}",
        "fn new_1()->u32{1} fn new_2(",
        "fn a1()->u32{1} fn a2()->u32{2} fn a3()->u32{3}",
    ] {
        assert_ne!(file.check(bad), 0, "accepted {bad}");
        assert_eq!(file.p.generation(), generation);
        assert_eq!(file.p.pending(), 0);
        assert_eq!(file.id("is_ready"), Some(caller));
        assert_eq!(file.id("min_qty"), Some(callee));
        for name in ["lost_1", "dup_1", "new_1", "new_2", "a1", "a2", "a3"] {
            assert_eq!(file.id(name), None, "leaked {name} from {bad}");
        }
    }

    // Any leaked name would keep these last two definitions from fitting.
    let recovered = format!(
        "{base}
         fn batch_10(x:u32)->bool{{is_ready(x)}}
         fn batch_11(x:u32)->bool{{x>min_qty()}}"
    );
    assert_eq!(file.check(&recovered), 0);
    assert_eq!(file.p.pending(), 2);
    file.build();
    for x in [4, 5, 6] {
        assert_eq!(file.run("batch_10", x), (x >= 5) as u32);
        assert_eq!(file.run("batch_11", x), (x > 5) as u32);
    }
}

#[test]
fn rename_and_delete_reserve_ids_for_exact_spellings() {
    let mut file = FilePilot::new(2);
    assert_eq!(file.check("fn f0()->u32{1}"), 0);
    let first = file.id("f0").unwrap();
    file.build();
    assert_eq!(file.check("fn f00()->u32{1}"), 0);
    let second = file.id("f00").unwrap();
    assert_ne!(first, second);
    assert_eq!(file.id("f0"), None);
    file.build();
    assert!(!file.p.available(file.p.generation(), first));
    assert_eq!(file.check(""), 0);
    assert_eq!(file.id("f00"), None);
    file.build();
    assert!(!file.p.available(file.p.generation(), second));
    assert_ne!(file.check("fn f1()->u32{1}"), 0);
    assert_eq!(file.check("fn f00()->u32{2} fn f0()->u32{f00()+7}"), 0);
    assert_eq!(file.id("f0"), Some(first));
    assert_eq!(file.id("f00"), Some(second));
    file.build();
    assert_eq!(file.run("f0", 0), 9);
}

#[test]
fn invalid_names_do_not_claim_the_only_slot() {
    let mut file = FilePilot::new(1);
    for bad in ["price", "_fee", "1tax", "Tax_1", "tax_12345", "tax_é"] {
        assert_ne!(file.check(&format!("fn {bad}()->u32{{1}}")), 0, "{bad}");
    }
    assert_eq!(file.check("fn tax_1234()->u32{1}"), 0);
    file.build();
    assert_eq!(file.run("tax_1234", 0), 1);
}

#[test]
fn rejected_deletion_preserves_unbuilt_graph_and_allocation_order() {
    let mut file = FilePilot::new(4);
    let base = "fn a0()->u32{b0()} fn b0()->u32{1}";
    assert_eq!(file.check(base), 0);
    let rejected = "fn a0()->u32{b0()} fn c0()->u32{2} fn d0()->u32{3}";
    assert_eq!(file.check(rejected), 6);
    assert_eq!((file.p.generation(), file.p.pending()), (1, 2));
    assert_eq!(file.p.build_at(1), 13);
    assert_eq!(
        ["a0", "b0", "c0", "d0"].map(|name| file.id(name)),
        [Some(0), Some(1), None, None]
    );
    assert_eq!(
        file.check(&format!("{base} fn e0()->u32{{2}} fn f0()->u32{{3}}")),
        0
    );
    assert_eq!(["e0", "f0"].map(|name| file.id(name)), [Some(2), Some(3)]);
    file.build();
    assert_eq!(file.p.emitted(), 4);
    assert_eq!(file.run("a0", 0), 1);
    assert_eq!(file.check_at(1, rejected), 3);
    assert_eq!(file.p.generation(), 2);
    assert_eq!(file.run("a0", 0), 1);
}

#[test]
fn exact_keys_at_probe_limit_and_failed_reservations() {
    // Build a deliberately crowded *single* probe chain, wrapping at the
    // last bucket. Only the index layout, never an ID, is known to the input.
    let keys: Vec<_> = (0..1_000_000)
        .map(|i| format!("x{i}"))
        .filter(|name| {
            let key = name.bytes().fold(0u64, |k, c| (k << 8) | u64::from(c));
            (key.wrapping_mul(0x9e3779b97f4a7c15) >> 32) & 511 == 511
        })
        .take(129)
        .collect();
    assert_eq!(keys.len(), 129);
    let decl: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(i, name)| format!("fn {name}()->u32{{{i}}}"))
        .collect();
    let mut file = FilePilot::new(256);
    assert_eq!(file.check(&decl[..96].join("\n")), 0);
    assert_eq!(file.check(&decl.join("\n")), 12);
    assert_eq!(file.p.generation(), 1);
    assert_eq!(file.p.pending(), 96);
    let mut retry = decl[..128].to_vec();
    retry.reverse();
    assert_eq!(file.check(&retry.join("\n")), 0);
    file.build();
    assert_eq!(file.id(&keys[127]), Some(96));
    assert_eq!(file.id(&keys[128]), None);
    for (i, name) in keys[..128].iter().enumerate() {
        assert_eq!(file.run(name, 0), i as u32);
    }
}

#[test]
fn tail_edits_token_boundaries_and_snapshot_limits() {
    // Across all alignments the changed digit can land in either the word
    // comparison or its partial tail. Prefixes of literals are not literals.
    let mut file = FilePilot::new(4);
    for spaces in 0..8 {
        for value in 1..=2 {
            let gap = " ".repeat(spaces);
            let src = format!(
                "fn true_1()->u32{{{gap}{value}}} fn false_1()->u32{{true_1()+1}} fn x1()->u32{{false_1()+2}}"
            );
            assert_eq!(file.check(&src), 0);
            file.build();
            assert_eq!(file.run("x1", 0), value + 3);
        }
    }
    let generation = file.p.generation();
    let old = file.p.code().to_vec();
    let prefix = "fn x1()->u32{1";
    let exact = format!("{prefix}{}}}", " ".repeat(65535 - prefix.len() - 1));
    for (bad, reason) in [
        (
            format!("{prefix} {}}}", " ".repeat(65535 - prefix.len() - 1)),
            1,
        ),
        (" ".repeat(16 * 1024 * 1024 + 1), 4),
        ("fn x1()->u32{0} /*extra*/".into(), 1),
        ("fn x1()->u32{true_1()} fn true_1()->u32{x1()}".into(), 11),
    ] {
        assert_eq!(file.check(&bad), reason);
        assert_eq!(file.p.generation(), generation);
        assert_eq!(file.p.build_at(generation), 13);
        assert_eq!(file.p.code(), old);
    }
    assert_eq!(file.check(&exact), 0);
    file.build();
    assert_eq!(file.run("x1", 0), 1);
}
