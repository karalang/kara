//! B-2026-12-25-10: integer modular inverse, ABI, widening and overflow.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    println((3).mod_inverse(7));
    println((-3).mod_inverse(7));
    println((10).mod_inverse(17));
    println((0).mod_inverse(1));
    println(i8.MIN.mod_inverse(i8.MAX));
    println((3u8).mod_inverse(251u8));
    println((-3i16).mod_inverse(257i16));
    println((5u16).mod_inverse(65521u16));
    println(i32.MIN.mod_inverse(i32.MAX));
    println((7u32).mod_inverse(u32.MAX));
    println(i64.MIN.mod_inverse(i64.MAX));
    println((7u64).mod_inverse(u64.MAX));
    println(i128.MIN.mod_inverse(i128.MAX));
    println((1267650600228229401496703205377i128).mod_inverse(1267650600228229401496703205379i128));
    println((19u128).mod_inverse(170141183460469231731687303715884105729u128));
    println((7u128).mod_inverse(u128.MAX));
    println(u128.MAX.mod_inverse(170141183460469231731687303715884105727u128));
    println(u128.MAX.mod_inverse(97u128));
    println((1u128).mod_inverse(u128.MAX));
    println((0u128).mod_inverse(1u128));
    let f: Fn(i64, i64) -> i64 = i64.mod_inverse;
    println(f(2, 5));
    let g: Fn(u128, u128) -> u128 = u128.mod_inverse;
    println(g(7u128, u128.MAX));
    let n: i64 = 3;
    let m: u8 = 7;
    println(n.mod_inverse(m));
    let m32: i32 = 17;
    println(n.mod_inverse(m32));
    let xs: Vec[i32] = [11];
    for lent in xs.iter() { println(n.mod_inverse(lent)); }
    let u: u128 = 3;
    println(u.mod_inverse(m));
    let p: isize = 3;
    let q: usize = 3;
    println(p.mod_inverse(7));
    println(q.mod_inverse(7));
}
"#;
const WANT: &str = "5\n2\n12\n0\n126\n84\n171\n52417\n2147483646\n1227133513\n9223372036854775806\n15811494920322472813\n170141183460469231731687303715884105726\n633825300114114700748351602689\n53728794776990283704743359068173928125\n97223533405982418132392744980505203273\n1\n20\n1\n0\n3\n97223533405982418132392744980505203273\n5\n6\n4\n5\n5\n5\n";
const OVERFLOW: &[&str] = &[
    "(3).mod_inverse(0)",
    "(3).mod_inverse(-7)",
    "(6i8).mod_inverse(9i8)",
    "(0u8).mod_inverse(7u8)",
    "(3u128).mod_inverse(u128.MAX)",
    "(10i128).mod_inverse(20i128)",
];

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-mod-inverse-{tag}-{}", std::process::id()));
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
fn int_mod_inverse_interp() {
    let file = program("interp", PROGRAM);
    check_output(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn int_mod_inverse_interp_overflow() {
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
fn int_mod_inverse_jit_and_aot() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    check_output(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn int_mod_inverse_compiled_overflow() {
    for (i, expr) in OVERFLOW.iter().enumerate() {
        let file = program(&format!("overflow-compiled-{i}"), &overflow_source(expr));
        check_overflow(run("__mir-llvm-run", &file), "JIT", expr);
        check_overflow(run("run", &file), "run", expr);
        check_overflow(aot(&file), "AOT", expr);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[test]
fn int_mod_inverse_rejects_non_lossless() {
    for (idx, (source, code)) in [
        (
            "fn main() { let n: u8 = 3; let k: u128 = 2; println(n.mod_inverse(k)); }",
            "E0200",
        ),
        (
            "fn main() { let n: u64 = 3; let k: i8 = -2; println(n.mod_inverse(k)); }",
            "E0200",
        ),
        (
            "fn main() { let n: i64 = 3; let k: u64 = 2; println(n.mod_inverse(k)); }",
            "E0200",
        ),
        (
            "fn main() { let n: i64 = 3; let k: i128 = 2; println(n.mod_inverse(k)); }",
            "E0200",
        ),
        ("fn main() { println((3).mod_inverse()); }", "E0202"),
        ("fn main() { println((3).mod_inverse(2.0)); }", "E0200"),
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
