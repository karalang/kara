//! B-2026-12-24-9: `bit_length()` on integers, interp + JIT + AOT.
#[cfg(feature = "llvm")]
use std::path::PathBuf;
#[cfg(feature = "llvm")]
use std::process::Command;
const PROGRAM: &str = "fn main() {
    println((0).bit_length());
    println((-1).bit_length());
    println((255).bit_length());
    let a: i8 = -128;
    println(a.bit_length());
    let b: i64 = -9223372036854775808;
    println(b.bit_length());
    let c: i128 = -170141183460469231731687303715884105728;
    println(c.bit_length());
    let u: u128 = 340282366920938463463374607431768211455;
    println(u.bit_length());
    let w: u8 = 200;
    println(w.bit_length());
    let f: Fn(i64) -> i64 = i64.bit_length;
    println(f(-8));
    println((8).ilog2());
    println((0).checked_ilog2().is_none());
}
";
const EXPECTED: &str = "0\n1\n8\n8\n64\n128\n128\n8\n4\n3\ntrue\n";
#[cfg(feature = "llvm")]
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-bit-length-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, PROGRAM).unwrap();
    file
}
#[cfg(feature = "llvm")]
fn karac(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}
#[test]
fn int_bit_length_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn int_bit_length_jit_and_aot() {
    let file = program();
    let f = file.to_str().unwrap();
    for mode in ["run", "__mir-llvm-run"] {
        let (ok, out) = karac(&[mode, f]);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, EXPECTED, "{mode}");
    }
    let dir = file.parent().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara"])
        .output()
        .expect("karac build");
    let (ok, out) = (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert!(ok, "{out}");
    let out = Command::new(dir.join("main")).output().expect("aot exe");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
    let _ = std::fs::remove_dir_all(dir);
}
