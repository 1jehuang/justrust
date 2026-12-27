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
