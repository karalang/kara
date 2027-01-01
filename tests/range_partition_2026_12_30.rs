//! B-2026-12-25-11: `Range[T].partition_point(pred)` binary-searches the
//! discrete values of a range for the first one `pred` rejects, for every
//! type a range counts through (all integer widths and `char`). Each probe
//! is an O(1) midpoint (`RangeMidpoint`), so a full-width range needs only
//! log2(width) predicate calls and no bound arithmetic overflows; the
//! generic `Range[T]` methods (`contains`, `is_empty`) keep their wider
//! bounds, pinned by the `f64` controls.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"
fn main() {
    // Basic, all-true, all-false, empty, reversed.
    println((0..10).partition_point(|x| x < 4));
    println((0..10).partition_point(|x| x < 10));
    println((0..10).partition_point(|x| x < 0));
    println((5..5).partition_point(|x| x < 9));
    println((10..0).partition_point(|x| x < 9));
    // Every narrower integer width, across its full span.
    println((i8.MIN..i8.MAX).partition_point(|x| x < 0));
    println((i16.MIN..i16.MAX).partition_point(|x| x < 0));
    println((i32.MIN..i32.MAX).partition_point(|x| x < 0));
    println((u8.MIN..u8.MAX).partition_point(|x| x < 200));
    println((u16.MIN..u16.MAX).partition_point(|x| x < 200));
    println((u32.MIN..u32.MAX).partition_point(|x| x < 200));
    // Huge widths capped with counters (fail fast on linear regression).
    let mut c_isize = 0;
    println((isize.MIN..isize.MAX).partition_point(|x| { c_isize += 1; if c_isize > 200 { panic("too many calls"); } x < 0 }));
    println(c_isize);
    let mut c_u64 = 0;
    println((u64.MIN..u64.MAX).partition_point(|x| { c_u64 += 1; if c_u64 > 200 { panic("too many calls"); } x < 200 }));
    println(c_u64);
    let mut c_usize = 0;
    println((usize.MIN..usize.MAX).partition_point(|x| { c_usize += 1; if c_usize > 200 { panic("too many calls"); } x < 200 }));
    println(c_usize);
    // Full-width i64: exact predicate count, capped so a linear or
    // exponential search fails fast instead of hanging.
    let mut calls = 0;
    let ans = (i64.MIN..i64.MAX).partition_point(|x| {
        calls += 1;
        if calls > 200 {
            panic("partition_point: too many predicate calls");
        }
        x < 0
    });
    println(ans);
    println(calls);
    // Full-width i128 and u128, all-true and all-false.
    let mut calls128 = 0;
    let ans128 = (i128.MIN..i128.MAX).partition_point(|x| {
        calls128 += 1;
        if calls128 > 300 {
            panic("partition_point: too many predicate calls");
        }
        x < 0
    });
    println(ans128);
    println(calls128);
    let mut calls_u = 0;
    let ans_u = (0u128..u128.MAX).partition_point(|x| {
        calls_u += 1;
        if calls_u > 300 {
            panic("partition_point: too many predicate calls");
        }
        true
    });
    println(ans_u);
    println(calls_u);
    let mut c_uf = 0;
    println((0u128..u128.MAX).partition_point(|x| { c_uf += 1; if c_uf > 300 { panic("too many calls"); } false }));
    println(c_uf);
    // char: letters, the surrogate gap, and (nearly) the full scalar range.
    println(('a'..'z').partition_point(|c| c < 'm'));
    println(('\u{D7FF}'..'\u{E002}').partition_point(|c| c < '\u{E000}'));
    println(('\u{0}'..'\u{10FFFF}').partition_point(|c| c < 'a'));
    // Legacy generic controls: Range[f64] keeps contains/is_empty.
    let r = (0.0)..(1.0);
    println(r.contains(0.5));
    println(r.contains(1.0));
    println(r.is_empty());
    println(((1.0)..(1.0)).is_empty());
}
"#;

const WANT: &str = "4\n10\n0\n5\n0\n\
0\n0\n0\n200\n200\n200\n0\n64\n200\n64\n200\n64\n\
0\n64\n0\n128\n\
340282366920938463463374607431768211455\n128\n0\n128\n\
m\n\u{e000}\na\ntrue\nfalse\nfalse\ntrue\n";

fn program(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-range-partition-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, PROGRAM).expect("write");
    file
}

fn run(mode: &str, path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(path)
        .current_dir(path.parent().unwrap())
        .output()
        .expect("karac")
}

fn check(out: Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

#[cfg(feature = "llvm")]
fn aot(file: &Path) -> Output {
    let dir = file.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Command::new(exe).output().expect("AOT")
}

#[test]
fn range_partition_interp() {
    let file = program("interp");
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn range_partition_native_matches_interpreter() {
    let file = program("native");
    for mode in ["run", "__mir-llvm-run"] {
        check(run(mode, &file), mode);
    }
    check(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
