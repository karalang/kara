//! Kata 1936 carried each rung below in a `fold` accumulator:
//! `rungs.iter().fold((0, 0), |(below, added), r| { let steps = (r - below
//! + dist - 1) / dist; (r, added + steps - 1) })`. The `let` fixed
//! `below`'s literal as an `i64` before the tail was checked, and the tail's
//! `r`, a `ref i64`, was then refused for that slot ("expected 'i64', found
//! 'ref i64'"), though core-semantics §5.10 reads a `ref` to a `Copy` value
//! as the value wherever the value is expected, and the same closure written
//! as one expression was accepted. A literal's slot an earlier use fixed
//! reads the `ref` as its value now (B-2026-12-02-224).

fn run(src: &str) -> String {
    karac::mir::lower::run_source(src)
        .expect("MIR interpreter")
        .output
}

#[test]
fn kata_1936_a_block_closure_hands_a_ref_item_to_a_fixed_tuple_slot() {
    let out = run("fn add_rungs(rungs: Vec[i64], dist: i64) -> i64 {
    let (_, added) = rungs.iter().fold((0, 0), |(below, added), r| {
        let steps = (r - below + dist - 1) / dist;
        (r, added + steps - 1)
    });
    added
}
fn main() {
    println(f\"{add_rungs([1, 3, 5, 10].to_vec(), 2)} {add_rungs([3, 6, 8, 10].to_vec(), 3)}\");
}
");
    assert_eq!(out, "2 0\n");
}

#[test]
fn kata_1936_a_block_closure_hands_a_ref_item_to_a_fixed_scalar_slot() {
    let out = run("fn main() {
    let v = [1, 2, 3].to_vec();
    let last = v.iter().fold(0, |below, r| {
        let gap = r - below;
        if gap > 5 { below } else { r }
    });
    let t = v.iter().fold((0, 0), |acc, r| {
        let steps = r + acc.0;
        (r, acc.1 + steps)
    });
    println(f\"{last} {t.0} {t.1}\");
}
");
    assert_eq!(out, "3 3 9\n");
}
