use super::*;

#[test]
fn source_windows_match_rescans_and_fresh_builds() {
    let mut window = FilePilot::new(4);
    let mut full = FilePilot::new(4);
    let head = "fn unit_1(x:u32)->u32{x*3}";
    let tail = "fn cost_1(x:u32)->u32{unit_1(x)+fee_1()}";
    let names = ["unit_1", "fee_1", "cost_1", "fee_2"];
    let mut original_ids = None;
    let mut live = [None; 4];
    let mut generation = 0;

    // Each accepted middle supplies (fee_1, optional fee_2). The nearly identical
    // headers let the common prefix run into an inserted or reordered item.
    for (middle, expected) in [
        (
            "fn fee_1()->u32{17}fn fee_2()->u32{71}",
            Some((17, Some(71))),
        ),
        ("fn fee_1()->u32{17}", Some((17, None))),
        ("fn fee_1()->u32{107}", Some((107, None))),
        ("fn fee_1()->u32{1?7}", None),
        ("fn fee_1()->u32{107", None),
        ("fn fee_1()->u32{107}}", None),
        ("fn fee_1()->u32{107}!", None),
        ("fn unit_1()->u32{0}fn fee_1()->u32{107}", None),
        ("fn fee_1()->u32{107}fn cost_1()->u32{0}", None),
        ("", None), // The untouched caller still needs fee_1.
        ("fn fee_1()->u32{107}", Some((107, None))),
        ("\r\nfn fee_1()->u32{107}\t", Some((107, None))),
        ("\r\nfn fee_1() -> u32 { 107 }\t", Some((107, None))),
        ("fn fee_1()->u32{17}", Some((17, None))),
        (
            "fn fee_2()->u32{37}fn fee_1()->u32{17}",
            Some((17, Some(37))),
        ),
        (
            "fn fee_1()->u32{17}fn fee_2()->u32{37}",
            Some((17, Some(37))),
        ),
        ("fn fee_1()->u32{17}fn fee_2()->u32{3}", Some((17, Some(3)))),
    ] {
        let src = format!("{head}{middle}{tail}");
        let mut fresh = FilePilot::new(4);
        let status = fresh.check(&src);
        assert_eq!(status == 0, expected.is_some(), "{src}");
        assert_eq!(window.check(&src), status, "{src}");
        assert_eq!(full.rescan(&src), status, "{src}");
        assert_eq!(window.p.checked(), full.p.checked(), "{src}");
        assert_eq!(window.p.pending(), full.p.pending(), "{src}");

        if let Some((fee, extra)) = expected {
            generation += 1;
            live = *original_ids.get_or_insert_with(|| names.map(|n| window.id(n)));
            if extra.is_none() {
                live[3] = None;
            }
            for file in [&mut window, &mut full, &mut fresh] {
                file.build();
                assert_eq!(file.run("fee_1", 0), fee, "{src}");
                assert_eq!(file.id("fee_2").map(|id| file.p.run(id, 0)), extra, "{src}");
                for x in [0, 7] {
                    assert_eq!(file.run("unit_1", x), 3 * x, "{src}");
                    assert_eq!(file.run("cost_1", x), 3 * x + fee, "{src}");
                }
            }
        }

        // Only the two resident sessions have the same allocation history.
        for file in [&mut window, &mut full] {
            assert_eq!(file.p.generation(), generation, "{src}");
            assert_eq!(names.map(|n| file.id(n)), live, "{src}");
            if expected.is_none() {
                assert_eq!(file.p.build_at(generation), 13, "{src}");
                assert!(!file.p.available(generation, live[2].unwrap()), "{src}");
            }
        }
    }
}
