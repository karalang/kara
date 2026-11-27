//! B-2026-11-27-2: `f([][..])`, with `f` taking a `Slice[T]` of a concrete `T`,
//! was refused, with E0516 and then E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION:
//! the empty list literal named no element type of its own. A range
//! of it now takes the slot's element type, as a bare `[]` takes a
//! `Vec[T]` slot's. Kata 1840's harness passes `rows([][..])`.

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
        std::env::temp_dir().join(format!("karac-kata-1840-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    (check, run)
}

#[test]
fn kata_1840_empty_list_range_takes_the_slice_slots_element_type() {
    let (check, run) = check_and_run(
        "slice",
        "fn total(s: Slice[i64]) -> i64 {
    let mut t = 0;
    for x in s.iter() {
        t += *x;
    }
    t + s.len()
}

fn main() {
    println(f\"{total([][..])} {total([][0..0])} {total([3, 4][..])}\");
}
",
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "0 0 9\n");
}

#[test]
fn kata_1840_empty_list_range_of_tuples_into_a_slice_parameter() {
    let (check, run) = check_and_run(
        "rows",
        "fn rows(s: Slice[(i64, i64)]) -> Vec[Vec[i64]] {
    s.iter().map(|p| pair(p.0, p.1)).collect()
}

fn pair(a: i64, b: i64) -> Vec[i64] {
    [a, b]
}

fn main() {
    println(f\"{rows([][..]).len()} {rows([(1, 2)][..]).len()}\");
}
",
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "0 1\n");
}

#[test]
fn kata_1840_empty_list_range_into_a_generic_slice_still_asks_for_a_type() {
    let (check, _) = check_and_run(
        "generic",
        "fn count[T](s: Slice[T]) -> i64 {
    s.len()
}

fn main() {
    println(f\"{count([][..])}\");
}
",
    );
    let err = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(!check.status.success(), "{err}");
    assert!(
        err.contains("E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION"),
        "{err}"
    );
}
