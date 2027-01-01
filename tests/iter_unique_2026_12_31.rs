//! B-2026-12-25-9 (partial): lazy `Iterator.unique()` — first occurrence
//! of each item in order, later repeats dropped.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    let v = [3, 1, 3, 2, 1, 3];
    let u: Vec[i64] = v.into_iter().unique().collect();
    println(u);
    let w = ["b", "a", "b", "a", "c"];
    let s: Vec[String] = w.iter().cloned().unique().collect();
    println(s);
    let e: Vec[i64] = Vec.new();
    let eu: Vec[i64] = e.into_iter().unique().collect();
    println(eu.len());
    let one = [7, 7, 7];
    let ou: Vec[i64] = one.into_iter().unique().collect();
    println(ou);
    let mut it = [5, 5, 6, 5, 7].into_iter().unique();
    println(it.next());
    println(it.next());
    println(it.next());
    println(it.next());
    println(repeat(5).unique().take(1).count());
    let src = [5, 6, 5, 6, 7, 6, 8];
    let mut partial = src.iter().cloned().unique();
    println(partial.next());
    println(partial.next());
    let cloned = partial.clone();
    let rest: Vec[i64] = cloned.collect();
    println(rest);
    let orig: Vec[i64] = partial.collect();
    println(orig);
}
"#;
const WANT: &str = "[3, 1, 2]\n[b, a, c]\n0\n[7]\nSome(5)\nSome(6)\nSome(7)\nNone\n1\nSome(5)\nSome(6)\n[7, 8]\n[7, 8]\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-iter-unique-{tag}-{}", std::process::id()));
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
fn iter_unique_interp() {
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
fn iter_unique_jit_and_aot() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    check_output(aot(&file), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn iter_unique_rejects_missing_bounds_and_arity() {
    for (tag, source, needle) in [
        (
            "reject-arity",
            "fn main() { let v = [1]; println(v.into_iter().unique(1).count()); }",
            "E0202",
        ),
        (
            "reject-no-eq",
            "#[derive(Clone)] struct NoEq { s: String } fn main() { let v = [NoEq { s: \"n\".to_string() }]; println(v.into_iter().unique().count()); }",
            "Item: PartialEq",
        ),
        (
            "reject-no-clone",
            "#[derive(PartialEq)] struct NoClone { s: String } fn main() { let v = [NoClone { s: \"n\".to_string() }]; println(v.into_iter().unique().count()); }",
            "Item: Clone",
        ),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{tag}: accepted");
        assert!(err.contains(needle), "{tag}: {err}");
        assert!(!err.contains("E0516"), "{tag}: {err}");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
