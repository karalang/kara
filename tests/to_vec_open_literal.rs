//! B-2026-12-04-23: a list literal turned `.to_vec()` settled its
//! numbers to `i64` where written, so a later use could not fix them,
//! though `Vec.filled(1, 0)` and `[0].into_iter()` leave the literal
//! open (design.md §8 Literals: literals default last). `[0].to_vec()`
//! is the list literal itself, so its numbers now stay open for a
//! later use and default to `i64` only at the end of the body.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn check_and_run(tag: &str, src: &str) -> (bool, String, String) {
    let path = std::env::temp_dir().join(format!(
        "karac-to-vec-open-literal-{tag}-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    (
        check.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        ),
        String::from_utf8_lossy(&run.stdout).into_owned(),
    )
}

/// Kata 1483's form: rows of `to_vec` literals, a later `Vec[i32]`
/// parameter fixing every row's numbers.
#[test]
fn nested_to_vec_rows_take_a_later_parameters_number() {
    let src = "fn verdict(r: Vec[i32]) -> i64 { r.len() }
fn main() {
    let ex = [[1, 2, 3].to_vec(), [4, 5].to_vec()];
    println(f\"{ex.iter().map(|r| verdict(r)).sum()}\");
}
";
    let (ok, diags, out) = check_and_run("nested", src);
    assert!(ok, "{diags}");
    assert_eq!(out, "5\n");
}

/// Kata 1488's form: a bare `[0].to_vec()` whose element a later
/// `i32` binding fixes, through `pop`.
#[test]
fn a_bare_to_vec_takes_a_later_bindings_number() {
    let src = "fn main() {
    let mut q = [0].to_vec();
    let x: i32 = q.pop().unwrap();
    println(f\"{x}\");
}
";
    let (ok, diags, out) = check_and_run("pop", src);
    assert!(ok, "{diags}");
    assert_eq!(out, "0\n");
}

/// With no use fixing it, the literal defaults last: `i64`, through
/// index, clone, equality and Display.
#[test]
fn an_unfixed_to_vec_defaults_to_i64() {
    let src = "fn main() {
    let q = [5, 6].to_vec();
    let x: i64 = q[0];
    let r = q.clone();
    println(f\"{x} {q} {r == q}\");
}
";
    let (ok, diags, out) = check_and_run("default", src);
    assert!(ok, "{diags}");
    assert_eq!(out, "5 [5, 6] true\n");
}

/// A `push` of a narrower number fixes the seed literal instead of
/// widening into a defaulted `i64` element.
#[test]
fn a_push_fixes_the_seed_literal() {
    let src = "fn main() {
    let mut stack = [0].to_vec();
    let next: i32 = 1;
    stack.push(next);
    let city: i32 = stack[0];
    println(f\"{city} {stack}\");
}
";
    let (ok, diags, out) = check_and_run("push", src);
    assert!(ok, "{diags}");
    assert_eq!(out, "0 [0, 1]\n");
}
