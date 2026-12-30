//! B-2026-12-25-10: Fraction.new normalizes sign and gcd without overflow.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"
fn show(num: i64, den: i64) {
    let f = Fraction.new(num, den);
    println(f.num);
    println(f.den);
}
fn main() {
    show(6, -8);
    show(0, 5);
    show(i64.MIN, -2);
    show(2, i64.MIN);
    show(0, i64.MIN);
    show(i64.MIN, i64.MIN);
    show(i64.MIN, 1);
    show(-6, -8);
}
"#;
const WANT: &str = "-3\n4\n0\n1\n4611686018427387904\n1\n-1\n4611686018427387904\n0\n1\n1\n1\n-9223372036854775808\n1\n3\n4\n";

const INVALID: &[(&str, &str)] = &[
    ("1, 0", "Fraction denominator must be non-zero"),
    ("i64.MIN, -1", "Fraction result out of i64 range"),
    ("1, i64.MIN", "Fraction result out of i64 range"),
];

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-fraction-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, source).expect("write");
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
fn panic_source(args: &str) -> String {
    format!(
        "fn main() {{ println(\"before\"); let f = Fraction.new({args}); println(f.num); println(\"after\"); }}"
    )
}
fn check_panic(out: Output, lane: &str, want: &str) {
    assert!(!out.status.success(), "{lane}: accepted invalid Fraction");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(want), "{lane}: {err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n");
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
fn fraction_boundary_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[test]
fn fraction_invalid_interp() {
    for (i, (args, want)) in INVALID.iter().enumerate() {
        let file = program(&format!("interp-invalid-{i}"), &panic_source(args));
        check_panic(run("__mir-run", &file), "interpreter", want);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
#[cfg(feature = "llvm")]
#[test]
fn fraction_native_matches_interpreter() {
    let file = program("native", PROGRAM);
    for mode in ["run", "__mir-llvm-run"] {
        check(run(mode, &file), mode);
    }
    check(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn fraction_invalid_native() {
    for (i, (args, want)) in INVALID.iter().enumerate() {
        let file = program(&format!("native-invalid-{i}"), &panic_source(args));
        for mode in ["run", "__mir-llvm-run"] {
            check_panic(run(mode, &file), mode, want);
        }
        check_panic(aot(&file), "AOT", want);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
