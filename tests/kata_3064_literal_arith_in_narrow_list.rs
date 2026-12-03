//! B-2026-12-03-56: arithmetic of unsuffixed integer literals in a list
//! literal whose slot wants a narrower integer was refused E0200 ("implicit
//! coercion from 'i64' to 'i32' would narrow") at every element, with no
//! fix, where bare literals (`[31, 33]`) take the slot's type: `let c:
//! Vec[i32] = [1 << 3, 4 - 1];`. Kata 3064. An element whose value does
//! not fit the slot keeps the error. (Inside a tuple element, `[(2 + 3,
//! 1 << 4)]` for a `Vec[(u8, i32)]`, it is still refused: the row's
//! remainder.)

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn scratch(tag: &str, src: &str) -> std::path::PathBuf {
    let path =
        std::env::temp_dir().join(format!("karac-kata-3064-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path
}

#[test]
fn kata_3064_literal_arithmetic_takes_a_narrow_list_slot() {
    let src = "fn main() {
    let c: Vec[i32] = [1 << 3, 4 - 1, 2 * (3 + 4), -1 - 1, 7 % 4];
    let total: i32 = c.iter().sum();
    println(f\"{c} {total}\");
}
";
    let path = scratch("fits", src);
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "[8, 3, 14, -2, 3] 26\n"
    );
}

#[test]
fn kata_3064_literal_arithmetic_past_the_slot_keeps_its_error() {
    let src = "fn main() {
    let c: Vec[i32] = [1 << 40, 3];
    println(f\"{c}\");
}
";
    let path = scratch("wide", src);
    let check = karac(&["check", path.to_str().unwrap()]);
    let _ = std::fs::remove_file(&path);
    let err = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(!check.status.success(), "{err}");
    assert!(err.contains("'i32'"), "{err}");
}
