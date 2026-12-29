//! B-2026-12-25-10: integer lcm and coprimality, including checked overflow.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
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
    if b { println("coprime"); }
    let f: Fn(i64, i64) -> i64 = i64.lcm;
    println(f(4, 6));
    let g: Fn(i64, i64) -> bool = i64.is_coprime;
    println(g(8, 9));
    println(i128.MIN.lcm(0));
    println(i128.MIN.is_coprime(1));
    println(i128.MIN.is_coprime(i128.MIN));
    println(u8.MAX.lcm(1));
    println(u64.MAX.lcm(1));
    println(u128.MAX.lcm(1));
    println((1u128).lcm(u128.MAX));
    println((1u128).lcm(340282366920938463463374607431768211455));
    println((3u128).is_coprime(18446744073709551616));
    println((1i128).lcm(170141183460469231731687303715884105727));
    let n: i64 = 10;
    let k: u8 = 3;
    println(n.lcm(k));
    println(n.is_coprime(k));
    let signed: i8 = -6;
    println(n.lcm(signed));
    println(n.is_coprime(signed));
    let xs: Vec[i32] = [4];
    for lent in xs.iter() {
        println(n.lcm(lent));
        println(n.is_coprime(lent));
    }
    let u: u64 = 10;
    println(u.lcm(k));
    println(u.is_coprime(k));
}
"#;
const WANT: &str = "12\n12\n0\n42\ntrue\nfalse\ntrue\ntrue\n36\n0\n0\ncoprime\n12\ntrue\n0\ntrue\nfalse\n255\n18446744073709551615\n340282366920938463463374607431768211455\n340282366920938463463374607431768211455\n340282366920938463463374607431768211455\ntrue\n170141183460469231731687303715884105727\n30\ntrue\n30\nfalse\n20\nfalse\n30\ntrue\n";
const OVERFLOW: &[&str] = &[
    "(200u8).lcm(3u8)",
    "u64.MAX.lcm(2u64)",
    "u128.MAX.lcm(2u128)",
    "i8.MIN.lcm(1i8)",
    "i128.MIN.lcm(i128.MIN)",
    "(100i8).lcm(3i8)",
];

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-lcm-{tag}-{}", std::process::id()));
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
fn int_lcm_interp() {
    let file = program("interp", PROGRAM);
    check_output(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn int_lcm_interp_overflow() {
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
fn int_lcm_jit_and_aot() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    check_output(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn int_lcm_compiled_overflow() {
    for (i, expr) in OVERFLOW.iter().enumerate() {
        let file = program(&format!("overflow-compiled-{i}"), &overflow_source(expr));
        check_overflow(run("__mir-llvm-run", &file), "JIT", expr);
        check_overflow(run("run", &file), "run", expr);
        check_overflow(aot(&file), "AOT", expr);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[test]
fn int_lcm_rejects_non_lossless() {
    for (idx, (receiver, argument)) in [
        ("let n: u8 = 10;", "let k: u128 = 2;"),
        ("let n: u64 = 10;", "let k: i8 = -2;"),
        ("let n: i64 = 10;", "let k: u64 = 2;"),
    ]
    .iter()
    .enumerate()
    {
        for method in ["lcm", "is_coprime"] {
            let file = program(
                &format!("reject-{idx}-{method}"),
                &format!("fn main() {{ {receiver} {argument} println(n.{method}(k)); }}"),
            );
            let out = run("check", &file);
            assert!(
                !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("E0200"),
                "{method}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let _ = std::fs::remove_dir_all(file.parent().unwrap());
        }
    }
}
