//! B-2026-12-29-3: literal-true while without a targeting break diverges.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn immediate() -> i64 { while true { return 1; } }
fn counted(n: i64) -> i64 {
    let mut i = 0;
    while true { i += 1; if i < n { continue; } return i; }
}
fn nested() -> i64 {
    while true {
        while true { break; }
        return 2;
    }
}
fn bare() -> i64 { loop { return 3; } }
fn main() {
    println(immediate());
    println(counted(4));
    println(nested());
    println(bare());
    let mut i = 0;
    while i < 3 { i += 1; }
    while false { i += 100; }
    println(i);
    while true { i += 1; break; }
    println(i);
    let u: () = while true { break; };
    let _ = u;
    println(5);
    'outer: while true { while true { break 'outer; } }
    println(9);
}
"#;
const WANT: &str = "1\n4\n2\n3\n3\n4\n5\n9\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-while-true-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, source).unwrap();
    file
}

fn run(mode: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(file)
        .output()
        .unwrap()
}

fn assert_output(out: Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

#[test]
fn while_true_interprets() {
    let file = program("interp", PROGRAM);
    assert_output(run("__mir-run", &file), "MIR interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn while_true_native() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        assert_output(run(lane, &file), lane);
    }
    let exe = file.with_extension(std::env::consts::EXE_EXTENSION);
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("build")
        .arg(&file)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_output(Command::new(&exe).output().unwrap(), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn while_true_break_targets_and_nonliteral_conditions() {
    for (i, source) in [
        "fn f() -> i64 { while true { break; } } fn main() { println(f()); }",
        "fn f() -> i64 { 'outer: while true { while true { break 'outer; } } } fn main() { println(f()); }",
        "fn f() -> i64 { while true { if false { break; } return 1; } } fn main() { println(f()); }",
        "fn f(b: bool) -> i64 { while b { return 1; } } fn main() { println(f(true)); }",
        "fn f() -> i64 { while false { return 1; } } fn main() { println(f()); }",
    ].iter().enumerate() {
        let file = program(&format!("reject-{i}"), source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("E0213"), "{source}: {err}");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
    let file = program("valued-break", "fn main() { while true { break 1; } }");
    let out = run("check", &file);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success()
            && err.contains("Only `loop` and labeled blocks can break with a value"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
