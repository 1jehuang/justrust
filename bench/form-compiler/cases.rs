use super::*;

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
