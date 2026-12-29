//! B-2026-12-25-10: integer binomial coefficient, ABI, widening and overflow.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    println((10).comb(3));
    println((10).comb(0));
    println((10).comb(11));
    println((52).comb(5));
    println((-7).comb(0));
    println((10).comb(-1));
    println((0).comb(0));
    println((10i8).comb(2i8));
    println((20u8).comb(2u8));
    println((20i16).comb(3i16));
    println((100u16).comb(2u16));
    println((30i32).comb(4i32));
    println((50u32).comb(5u32));
    println((60i64).comb(30i64));
    println(u64.MAX.comb(1));
    println(i128.MAX.comb(1));
    println(u128.MAX.comb(1));
    println((100i128).comb(50i128));
    println((131u128).comb(65u128));
    println((18446744073709551619u128).comb(2));
    println(i128.MIN.comb(1));
    println(u128.MAX.comb(u128.MAX));
    let f: Fn(i64, i64) -> i64 = i64.comb;
    println(f(6, 2));
    let n: i64 = 10;
    let k: u8 = 2;
    println(n.comb(k));
    let k32: i32 = 3;
    println(n.comb(k32));
    let neg: i8 = -1;
    println(n.comb(neg));
    let xs: Vec[i32] = [4];
    for lent in xs.iter() { println(n.comb(lent)); }
    let u: u128 = 10;
    println(u.comb(k));
    let p: isize = 10;
    let q: usize = 10;
    println(p.comb(2));
    println(q.comb(2));
}
"#;
const WANT: &str = "120\n1\n0\n2598960\n0\n0\n1\n45\n190\n1140\n4950\n27405\n2118760\n118264581564861424\n18446744073709551615\n170141183460469231731687303715884105727\n340282366920938463463374607431768211455\n100891344545564193334812497256\n188694833082770476622296176145946360850\n170141183460469231777804163900157984771\n0\n1\n15\n45\n120\n0\n210\n45\n45\n45\n";
const OVERFLOW: &[&str] = &[
    "(50i8).comb(2i8)",
    "(24u8).comb(2u8)",
    "(100i16).comb(5i16)",
    "u64.MAX.comb(2u64)",
    "u128.MAX.comb(2u128)",
    "i128.MAX.comb(2i128)",
];

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-comb-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("main.kara");
    std::fs::write(&path, src).expect("write");
    path
}

fn run(mode: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(file)
        .output()
        .expect("karac")
}

fn check_output(out: Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

fn check_overflow(out: Output, lane: &str, expr: &str) {
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{lane}: accepted {expr}");
    assert!(msg.contains("integer overflow"), "{lane}: {expr}: {msg}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n", "{expr}");
}

fn overflow_source(expr: &str) -> String {
    format!("fn main() {{ println(\"before\"); println({expr}); println(\"after\"); }}")
}

#[test]
fn int_comb_interp() {
    let file = program("interp", PROGRAM);
    check_output(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn int_comb_interp_overflow() {
    for (i, expr) in OVERFLOW.iter().enumerate() {
        let file = program(&format!("overflow-interp-{i}"), &overflow_source(expr));
        let checked = run("check", &file);
        assert!(
            checked.status.success(),
            "{}",
            String::from_utf8_lossy(&checked.stderr)
        );
        check_overflow(run("__mir-run", &file), "interp", expr);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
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
        .expect("karac build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Command::new(exe).output().expect("AOT exe")
}

#[cfg(feature = "llvm")]
#[test]
fn int_comb_jit_and_aot() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    check_output(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn int_comb_compiled_overflow() {
    for (i, expr) in OVERFLOW.iter().enumerate() {
        let file = program(&format!("overflow-compiled-{i}"), &overflow_source(expr));
        check_overflow(run("__mir-llvm-run", &file), "JIT", expr);
        check_overflow(run("run", &file), "run", expr);
        check_overflow(aot(&file), "AOT", expr);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[test]
fn int_comb_rejects_non_lossless() {
    for (idx, (source, code)) in [
        (
            "fn main() { let n: u8 = 10; let k: u128 = 2; println(n.comb(k)); }",
            "E0200",
        ),
        (
            "fn main() { let n: u64 = 10; let k: i8 = -2; println(n.comb(k)); }",
            "E0200",
        ),
        (
            "fn main() { let n: i64 = 10; let k: u64 = 2; println(n.comb(k)); }",
            "E0200",
        ),
        (
            "fn main() { let n: i64 = 10; let k: i128 = 2; println(n.comb(k)); }",
            "E0200",
        ),
        ("fn main() { println((10).comb()); }", "E0202"),
        ("fn main() { println((10).comb(2.0)); }", "E0200"),
    ]
    .iter()
    .enumerate()
    {
        let file = program(&format!("reject-{idx}"), source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(code) && !err.contains("E0516"),
            "{source}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
