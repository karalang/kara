//! B-2026-12-24-11: modular powers never overflow the receiver width.

use std::path::{Path, PathBuf};
use std::process::Command;

// Independent oracle: Python's integer pow(a, e, m) for each line.
const SOURCE: &str = r#"fn wide(a: u128, e: u64, m: u128) -> u128 { a.pow_mod(e, m) }
fn narrow(a: u64, e: u64, m: u64) -> u64 { a.pow_mod(e, m) }
fn main() {
    let x: i64 = 3;
    println(x.pow_mod(5, 7));
    println(0.pow_mod(0, 7));
    println(99.pow_mod(0, 1));
    println((-3).pow_mod(5, 7));
    let a: i8 = i8.MIN;
    println(a.pow_mod(65, 127));
    let b: u8 = 250;
    println(b.pow_mod(300, 251));
    let c: u16 = u16.MAX;
    println(c.pow_mod(257, 65521));
    let d: i32 = i32.MAX;
    println(d.pow_mod(123456, 2147483629));
    let e: i64 = i64.MIN;
    println(e.pow_mod(u64.MAX, i64.MAX));
    println(e.pow_mod(18446744073709551615, i64.MAX));
    println(narrow(u64.MAX - 1, u64.MAX, u64.MAX - 58));
    let f: i128 = i128.MIN;
    println(f.pow_mod(12345, i128.MAX));
    println(wide(u128.MAX - 1, u64.MAX, u128.MAX - 158));
    println(wide(u128.MAX, 123456789, u128.MAX - 1));
    println((u128.MAX - 1).pow_mod(18446744073709551615, 340282366920938463463374607431768211297));
    let fn_value: Fn(i64, u64, i64) -> i64 = i64.pow_mod;
    println(fn_value(i64.MAX, 7, 1000000007));
    let exp: u32 = 300;
    let modulus: i8 = 97;
    println(7.pow_mod(exp, modulus));
    let s: i16 = -12345;
    let w: u32 = u32.MAX;
    println(s.pow_mod(1001, 32749));
    println(w.pow_mod(261, u32.MAX - 4));
    let big: i128 = -123456789012345678901234567890123456789;
    println(big.pow_mod(4294967311, 170141183460469231731687303715884105677));
    let i: isize = 7;
    let u: usize = 7;
    println(i.pow_mod(300, 97));
    println(u.pow_mod(300, 97));
}
"#;
const WANT: &str = "5\n1\n0\n2\n126\n1\n54812\n1620012143\n9223372036854775806\n9223372036854775806\n2012073826774673798\n170141183460469231731687303715884105726\n232812935145876801582446778245237423381\n1\n232812935145876801582446778245237423381\n34702217\n47\n30925\n3384920711\n157246079491560018367236053908257199869\n47\n47\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-pow-mod-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("main.kara");
    std::fs::write(&path, src).expect("write");
    path
}

fn run(args: &[&str], file: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(file)
        .output()
        .expect("karac")
}

fn assert_result(out: std::process::Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

#[test]
fn pow_mod_interpreter() {
    let file = program("interp", SOURCE);
    assert_result(run(&["__mir-run"], &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn pow_mod_rejects_bad_arguments() {
    for (i, expr) in [
        "n.pow_mod(1)",
        "n.pow_mod(-1, 7)",
        "n.pow_mod(1, 300)",
        "n.pow_mod(1, 2.0)",
        "1.0.pow_mod(2, 7)",
    ]
    .iter()
    .enumerate()
    {
        let file = program(
            &format!("check-{i}"),
            &format!("fn main() {{ let n: u8 = 7; println({expr}); }}"),
        );
        let out = run(&["check"], &file);
        assert!(!out.status.success(), "accepted {expr}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("E0516"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

fn assert_bad_modulus(args: &[&str], tag: &str) {
    for (i, expr) in [
        "3.pow_mod(5, 0)",
        "3.pow_mod(5, -7)",
        "(3u128).pow_mod(0, 0)",
    ]
    .iter()
    .enumerate()
    {
        let file = program(
            &format!("{tag}-{i}"),
            &format!("fn main() {{ println({expr}); }}"),
        );
        let out = run(args, &file);
        assert!(!out.status.success(), "accepted {expr}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("modulus of modular exponentiation must be positive"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[test]
fn pow_mod_invalid_modulus_interp() {
    assert_bad_modulus(&["run", "--interp"], "bad-interp");
}

#[cfg(feature = "llvm")]
#[test]
fn pow_mod_compiled_matches_interpreter() {
    let file = program("compiled", SOURCE);
    for lane in ["run", "__mir-llvm-run"] {
        assert_result(run(&[lane], &file), lane);
    }
    let dir = file.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .expect("karac build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_result(Command::new(exe).output().expect("AOT exe"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
    assert_bad_modulus(&["__mir-llvm-run"], "bad-compiled");
}
