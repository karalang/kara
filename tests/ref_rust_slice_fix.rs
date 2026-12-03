//! B-2026-12-03-74, kata 3096/3110: `ref [i64]`, Rust's slice under
//! Kāra's `ref`, was refused naming `Slice[T]` with no machine fix, while
//! `&[i64]` and `[i64; 3]` had one. A borrowed run of elements is
//! `Slice[T]`, a view already, so the fix drops `ref` and writes `Slice[`;
//! `mut ref [T]` becomes `mut Slice[T]`. `ref [T; N]` keeps its `Array`
//! fix and stays a `ref`.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-ref-rust-slice-{}-{}",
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

/// `karac fix` until nothing changes; the fixed text checks clean and
/// prints `out` on the interpreter and, with the backend, compiled.
fn mend(src: &str, out: &str) -> String {
    let f = file(src);
    let mut text = src.to_string();
    for _ in 0..6 {
        karac(&["fix"], &f);
        let now = std::fs::read_to_string(&f).unwrap();
        if now == text {
            break;
        }
        text = now;
    }
    let (clean, o, e) = karac(&["check"], &f);
    assert!(clean, "still refused after the fix:\n{text}\n{o}{e}");
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let (ok, o, e) = karac(&[cmd], &f);
        if *cmd != "__mir-run"
            && common::link_or_skip(if ok { Ok(()) } else { Err(e.clone()) }).is_none()
        {
            continue;
        }
        assert!(ok, "{cmd}: {e}");
        assert_eq!(o, out, "{cmd}\n{text}");
    }
    text
}

#[test]
fn ref_and_mut_ref_of_a_rust_slice_take_slice_b_2026_12_03_74() {
    let text = mend(
        "fn total(a: ref [i64]) -> i64 {
    let mut s = 0;
    for x in a.iter() {
        s += *x;
    }
    s
}
fn zero(a: mut ref [i64]) {
    a[0] = 0;
}
fn first(a: ref [i64; 3]) -> i64 {
    a[0]
}
fn main() {
    let v: Vec[i64] = [1, 2, 3];
    let arr: Array[i64, 3] = [7, 8, 9];
    println(f\"{total(v.as_slice())} {first(arr)}\");
}
",
        "6 7\n",
    );
    assert!(text.contains("fn total(a: Slice[i64]) -> i64 {"), "{text}");
    assert!(text.contains("fn zero(a: mut Slice[i64]) {"), "{text}");
    assert!(
        text.contains("fn first(a: ref Array[i64, 3]) -> i64 {"),
        "{text}"
    );
}

#[test]
fn ref_of_a_rust_slice_is_one_diagnostic_with_a_fix() {
    let f = file(
        "fn total(a: ref [i64]) -> i64 {
    a.len()
}
fn main() {
    let v: Vec[i64] = [1, 2];
    println(f\"{total(v.as_slice())}\");
}
",
    );
    let (clean, o, e) = karac(&["check", "--output=json"], &f);
    assert!(!clean, "{o}{e}");
    assert_eq!(o.matches("\"code\":\"E0001\"").count(), 1, "{o}");
    assert!(o.contains("`ref [T]` is Rust's slice"), "{o}");
    assert!(o.contains("Slice[i64]"), "the fix's diff is missing:\n{o}");
}
