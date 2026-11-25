//! B-2026-12-04-11: `karac fix` wrote the `.map(|x| x as i64)` that widens a
//! `collect`'s items inside the parentheses of a parenthesized receiver:
//! `(0..n).collect()` into a `Vec[i64]`, with `n` an `i32`, became `(0..n
//! .map(|x| x as i64)).collect()`, which a second fix then made `n.max(..)`,
//! and the file was left with two errors and no fix (kata 1383). A
//! parenthesized receiver leaves no node of its own, so its node ends
//! inside the `)`; the parser now records where the receiver really ends
//! (`Program::receiver_ends`), and the fix goes there.

use std::path::PathBuf;
use std::process::Command;

fn karac() -> Command {
    Command::new(env!("CARGO_BIN_EXE_karac"))
}

fn fixture(tag: &str, src: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-paren-receiver-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(&path, src).unwrap();
    (dir, path)
}

/// `karac fix` until nothing is left, then the fixed text, whether it
/// checks clean, and what it prints on the interpreter.
fn fix_and_run(tag: &str, src: &str) -> (String, bool, String) {
    let (dir, path) = fixture(tag, src);
    for _ in 0..3 {
        karac().arg("fix").arg(&path).output().unwrap();
    }
    let fixed = std::fs::read_to_string(&path).unwrap();
    let check = karac().arg("check").arg(&path).output().unwrap();
    let run = karac().arg("__mir-run").arg(&path).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        fixed,
        check.status.success(),
        String::from_utf8_lossy(&run.stdout).into_owned(),
    )
}

/// Kata 1383's ★ arm in small: the engineers' indices as `i64`s, from a
/// range of the `i32` count. Twice parenthesized, the edit goes past both.
#[test]
fn a_widening_map_goes_after_the_parentheses_of_a_range_receiver() {
    let src = "fn indices(n: i32) -> Vec[i64] {
    let order: Vec[i64] = (0..n).collect();
    order
}

fn main() {
    let n: i32 = 4;
    let tail: Vec[i64] = ((1..n)).collect();
    println(f\"{indices(n)} {tail}\");
}
";
    let (fixed, clean, out) = fix_and_run("range", src);
    assert_eq!(
        fixed,
        "fn indices(n: i32) -> Vec[i64] {
    let order: Vec[i64] = (0..n).map(|x| x as i64).collect();
    order
}

fn main() {
    let n: i32 = 4;
    let tail: Vec[i64] = ((1..n)).map(|x| x as i64).collect();
    println(f\"{indices(n)} {tail}\");
}
"
    );
    assert!(clean, "{fixed}");
    assert_eq!(out, "[0, 1, 2, 3] [1, 2, 3]\n");
}

/// The control: a receiver whose node takes in its own `)`, a call, gets
/// the edit at its end as before.
#[test]
fn a_widening_map_after_a_call_receiver_is_where_it_was() {
    let src = "fn small() -> Vec[i32] {
    [1, 2, 3]
}

fn main() {
    let wide: Vec[i64] = small().into_iter().collect();
    println(f\"{wide}\");
}
";
    let (fixed, clean, out) = fix_and_run("call", src);
    assert!(
        fixed.contains("let wide: Vec[i64] = small().into_iter().map(|x| x as i64).collect();"),
        "{fixed}"
    );
    assert!(clean, "{fixed}");
    assert_eq!(out, "[1, 2, 3]\n");
}
