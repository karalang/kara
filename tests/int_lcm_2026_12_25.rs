//! B-2026-12-25-10: `lcm()` / `is_coprime()` on integers, interp + JIT + AOT.
#[cfg(feature = "llvm")]
use std::path::PathBuf;
#[cfg(feature = "llvm")]
use std::process::Command;
const PROGRAM: &str = "fn main() {
    println((4).lcm(6));
    println((-4).lcm(6));
    println((0).lcm(5));
    println((21).lcm(6));
    println((8).is_coprime(9));
    println((8).is_coprime(12));
    println((1).is_coprime(1));
    println((0).is_coprime(1));
    let w: u8 = 12;
    println(w.lcm(18));
    println((5).lcm(0));
    println((0).lcm(0));
    let b: bool = (8).is_coprime(9);
    if b { println(\"coprime\"); }
    let f: Fn(i64, i64) -> i64 = i64.lcm;
    println(f(4, 6));
    let g: Fn(i64, i64) -> bool = i64.is_coprime;
    println(g(8, 9));
}
";
const EXPECTED: &str = "12
12
0
42
true
false
true
true
36
0
0
coprime
12
true
";
#[cfg(feature = "llvm")]
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-lcm-{}", std::process::id()));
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
fn int_lcm_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn int_lcm_jit_and_aot() {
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

#[test]
fn int_lcm_overflow_traps_interp() {
    for src in [
        "fn main() { let x: u8 = 200; println(x.lcm(3)); }",
        "fn main() { let x: u64 = 18446744073709551615; println(x.lcm(2)); }",
        "fn main() { let x: i64 = -9223372036854775808; println(x.lcm(2)); }",
    ] {
        let r = karac::mir::lower::run_source(src).unwrap();
        assert!(
            matches!(r.outcome, karac::mir::interp::Outcome::Aborted(_)),
            "{src}: {:?}",
            r.outcome
        );
    }
    let ok = karac::mir::lower::run_source(
        "fn main() { let x: i64 = -9223372036854775808; println(x.lcm(0)); println(x.is_coprime(1)); }",
    )
    .unwrap()
    .output;
    assert_eq!(ok, "0\ntrue\n");
}
