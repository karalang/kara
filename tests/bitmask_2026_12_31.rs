//! B-2026-12-25-12 (partial): lazy `i64.bits()` / `i64.submasks()`
//! bitmask iterators.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    let b: Vec[i64] = 10.bits().collect();
    println(b);
    println(0.bits().count());
    let s: Vec[i64] = 5.submasks().collect();
    println(s);
    let z: Vec[i64] = 0.submasks().collect();
    println(z);
    let t: Vec[i64] = 7.submasks().collect();
    println(t);
    println((-1).bits().count());
    let m = i64.MIN;
    let mb: Vec[i64] = m.bits().collect();
    println(mb);
    let few: Vec[i64] = (-1).submasks().take(3).collect();
    println(few);
    let mut it = 6.bits();
    println(it.next());
    println(it.next());
    println(it.next());
    let mut total = 0;
    for i in 11.bits() {
        total = total + i;
    }
    println(total);
    let subs = 5.submasks();
    println(subs.clone().count());
    println(subs.count());
    let mixed = i64.MIN + 1;
    let ms: Vec[i64] = mixed.submasks().collect();
    println(ms);
    let mut empty_bits = 0.bits();
    println(empty_bits.next());
    println(empty_bits.next());
    let mut zero_subs = 0.submasks();
    println(zero_subs.next());
    println(zero_subs.next());
    println(zero_subs.next());
}
"#;
const WANT: &str = "[1, 3]\n0\n[5, 4, 1, 0]\n[0]\n[7, 6, 5, 4, 3, 2, 1, 0]\n64\n[63]\n[-1, -2, -3]\nSome(1)\nSome(2)\nNone\n4\n4\n4\n[-9223372036854775807, -9223372036854775808, 1, 0]\nNone\nNone\nSome(0)\nNone\nNone\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-bitmask-{tag}-{}", std::process::id()));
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

#[test]
fn bitmask_interp() {
    let file = program("interp", PROGRAM);
    check_output(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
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
fn bitmask_jit_and_aot() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    check_output(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn bitmask_rejects_arity() {
    for (tag, source) in [
        (
            "reject-bits-arity",
            "fn main() { println(5.bits(1).count()); }",
        ),
        (
            "reject-submasks-arity",
            "fn main() { println(5.submasks(1).count()); }",
        ),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{tag}: accepted");
        assert!(err.contains("E0202"), "{tag}: {err}");
        assert!(!err.contains("E0516"), "{tag}: {err}");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
