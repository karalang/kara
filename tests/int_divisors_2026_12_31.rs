//! B-2026-12-25-10: `i64.divisors()` — positive divisors ascending,
//! negative via absolute value, zero empty, `i64.MIN` overflow panic.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn show(n: i64) {
    let ds = n.divisors();
    println(ds.len());
    for d in ds.iter() {
        println(d);
    }
}
fn main() {
    show(1);
    show(12);
    show(36);
    show(97);
    show(-12);
    show(0);
    show(2);
    show(720);
}
"#;
// len then divisors, per case: 1, 12, 36 (square), 97 (prime), -12, 0, 2, 720.
const WANT: &str = "1\n1\n\
6\n1\n2\n3\n4\n6\n12\n\
9\n1\n2\n3\n4\n6\n9\n12\n18\n36\n\
2\n1\n97\n\
6\n1\n2\n3\n4\n6\n12\n\
0\n\
2\n1\n2\n\
30\n1\n2\n3\n4\n5\n6\n8\n9\n10\n12\n15\n16\n18\n20\n24\n30\n36\n40\n45\n48\n60\n72\n80\n90\n120\n144\n180\n240\n360\n720\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-divisors-{tag}-{}", std::process::id()));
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

fn check_min_panics(out: Output, lane: &str) {
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{lane}: i64.MIN.divisors() accepted");
    assert!(msg.contains("integer overflow"), "{lane}: {msg}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n", "{lane}");
}

const MIN_SRC: &str =
    "fn main() { println(\"before\"); println(i64.MIN.divisors().len()); println(\"after\"); }";

#[test]
fn int_divisors_interp() {
    let file = program("interp", PROGRAM);
    check_output(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn int_divisors_min_panics_interp() {
    let file = program("min-interp", MIN_SRC);
    let checked = run("check", &file);
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    check_min_panics(run("__mir-run", &file), "interp");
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
fn int_divisors_jit_and_aot() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    check_output(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn int_divisors_min_panics_compiled() {
    let file = program("min-compiled", MIN_SRC);
    check_min_panics(run("__mir-llvm-run", &file), "JIT");
    check_min_panics(run("run", &file), "run");
    check_min_panics(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
