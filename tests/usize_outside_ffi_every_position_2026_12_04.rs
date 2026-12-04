//! B-2026-12-04-6: `usize_outside_ffi` (W0327) judged only an `as usize`
//! used as an index or bound by a `let`, so a comparison of two casts, a
//! cast passed to a generic parameter, a receiver and its argument, a cast
//! in a `let`'s arithmetic, a returned one and one in an f-string hole all
//! checked silently. Every such cast is now linted, both sides of a
//! comparison are fixed in the same pass, and `karac fix` leaves a program
//! that checks and prints the same. A `vec![v; n as usize]` count stays
//! the `vec!` fix's to rewrite.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-usize-every-position-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &std::path::Path) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    )
}

/// The W0327 count, and the program after one `karac fix` pass: it checks
/// clean with no W0327 left and prints `out`, as it did before.
fn lint_then_fix(src: &str, out: &str) -> (usize, String) {
    let f = file(src);
    let (_, json, _) = karac(&["check", "--output=json"], &f);
    let n = json.matches("\"lint_name\":\"usize_outside_ffi\"").count();
    let (ok, o, e) = karac(&["__mir-run"], &f);
    assert!(ok && o == out, "before the fix: {o}{e}");
    karac(&["fix"], &f);
    let text = std::fs::read_to_string(&f).unwrap();
    let (clean, o, e) = karac(&["check", "--output=json"], &f);
    assert!(clean, "refused after the fix:\n{text}\n{o}{e}");
    assert!(!o.contains("usize_outside_ffi"), "{text}\n{o}");
    let (ok, o, e) = karac(&["__mir-run"], &f);
    assert!(ok && o == out, "after the fix:\n{text}\n{o}{e}");
    (n, text)
}

#[test]
fn a_comparison_of_two_casts_changes_both_sides_b_2026_12_04_6() {
    let (n, text) = lint_then_fix(
        "fn main() {
    let x: i32 = 3;
    let v: Vec[i64] = [1, 2, 3, 4];
    println(f\"{x as usize < v.len() as usize}\");
}
",
        "true\n",
    );
    assert_eq!(n, 2, "{text}");
    assert!(!text.contains("usize"), "{text}");
}

#[test]
fn an_argument_a_receiver_a_let_and_a_return_take_i64_b_2026_12_04_6() {
    let (n, text) = lint_then_fix(
        "fn g[T](x: own T) -> T {
    x
}
fn half(k: i32) -> i64 {
    (k as usize / 2) as i64
}
fn main() {
    let x: i32 = 7;
    let a = g(x as usize);
    let b = (x as usize).min(4 as usize);
    let s = x as usize % 3;
    println(f\"{a} {b} {s} {half(9)}\");
}
",
        "7 4 1 4\n",
    );
    assert!(n >= 5, "{n}\n{text}");
    assert!(!text.contains("usize"), "{text}");
}

#[test]
fn an_f_string_hole_cast_takes_i64_b_2026_12_04_6() {
    let (n, text) = lint_then_fix(
        "fn main() {
    let x: i32 = 5;
    println(f\"{x as usize}\");
}
",
        "5\n",
    );
    assert_eq!(n, 1, "{text}");
    assert!(!text.contains("usize"), "{text}");
}
