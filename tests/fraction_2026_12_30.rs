//! B-2026-12-25-11: String.fraction owned Vec[String].
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"
fn main() {
    let f = Fraction.new(6, -8);
    println(f.num);
    println(f.den);
    let z = Fraction.new(0, 5);
    println(z.num);
    println(z.den);
}
"#;
const WANT: &str = "-3\n4\n0\n1\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-string-fraction-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, source).expect("write");
    file
}
fn run(mode: &str, path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(path)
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
#[test]
fn fraction_boundary_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn fraction_native_matches_interpreter() {
    let file = program("native", PROGRAM);
    for mode in ["run", "__mir-llvm-run"] {
        check(run(mode, &file), mode);
    }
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
    check(Command::new(exe).output().expect("AOT"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}

fn panic_source(expr: &str) -> String {
    format!("fn main() {{ println(\"before\"); println({expr}); println(\"after\"); }}")
}

const INVALID_SIZE: &[&str] = &[
    r#""abcd".fraction(0)"#,
    r#""abcd".fraction(-1)"#,
    r#""".fraction(0)"#,
];

fn check_panic(out: Output, lane: &str, expr: &str) {
    assert!(!out.status.success(), "{lane}: accepted {expr}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("fraction: size must be positive"),
        "{lane}: {expr}: {err}"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n");
}

