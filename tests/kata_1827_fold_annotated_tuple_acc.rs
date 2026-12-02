//! B-2026-11-27-6: a `fold` over `iter()` whose closure annotates its tuple
//! accumulator, `|(prev, total): (i64, i64), x| (x, ..)`, was refused
//! "expected 'i64', found 'ref i64'" at the tuple's `x`, where the same
//! closure with a suffixed seed passes; so was an unannotated block body
//! whose `a.max(x)` fixes the seed's literal first. The element was checked
//! against the seed's literal variable after a use had solved it as `i64`;
//! a slot whose variables are all solved is now that type, so `x` reads as
//! its value. Kata 1827's fold arm.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn check_and_run(tag: &str, src: &str) -> (std::process::Output, std::process::Output) {
    let path =
        std::env::temp_dir().join(format!("karac-kata-1827-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    (check, run)
}

#[test]
fn kata_1827_fold_with_an_annotated_tuple_pattern_reads_the_item_as_its_value() {
    let (check, run) = check_and_run(
        "pattern",
        "fn main() {
    let nums: Vec[i64] = [3, 1, 2];
    let (_, total) = nums.iter().fold((0, 0), |(prev, total): (i64, i64), x| (x, total + x.max(prev)));
    println(f\"{total}\");
}
",
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "8\n");
}

#[test]
fn kata_1827_fold_with_an_annotated_tuple_binding_reads_the_item_as_its_value() {
    let (check, run) = check_and_run(
        "binding",
        "fn main() {
    let nums: Vec[i64] = [3, 1, 2];
    let t = nums.iter().fold((0, 0), |acc: (i64, i64), x| (x, acc.1 + x));
    println(f\"{t}\");
}
",
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "(2, 6)\n");
}

#[test]
fn kata_1827_fold_with_an_annotated_tuple_and_a_block_body() {
    let (check, run) = check_and_run(
        "block",
        "fn main() {
    let nums: Vec[i64] = [3, 1, 2];
    let (_, total) = nums.iter().fold((0, 0), |(a, b): (i64, i64), x| {
        let r = a.max(x);
        (x, b + r)
    });
    println(f\"{total}\");
}
",
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "8\n");
}

#[test]
fn kata_1827_fold_with_a_block_body_that_fixes_the_seed_first() {
    let (check, run) = check_and_run(
        "unannotated",
        "fn main() {
    let nums: Vec[i64] = [3, 1, 2];
    let (_, total) = nums.iter().fold((0, 0), |(a, b), x| {
        let r = a.max(x);
        (x, b + r)
    });
    println(f\"{total}\");
}
",
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "8\n");
}
