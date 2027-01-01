//! B-2026-12-25-2: explicit by-value removal, distinct from index `remove`.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    let mut v: Vec[i64] = [3, 0, 1, 0];
    println(v.remove_value(0));
    for n in v.iter() { println(n); }
    println(v.remove_value(9));
    println(v.len());
    println(v.remove_value(3));
    for n in v.iter() { println(n); }
    let mut empty: Vec[i64] = [];
    println(empty.remove_value(1));
    let mut words = ["a".to_string(), "b".to_string(), "a".to_string()];
    println(words.remove_value("a".to_string()));
    for w in words.iter() { println(w); }
}
"#;
const WANT: &str = "true\n3\n1\n0\nfalse\n3\ntrue\n1\n0\nfalse\ntrue\nb\na\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-remove-value-{tag}-{}", std::process::id()));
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
fn remove_value_first_match_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn remove_value_native_matches_interpreter() {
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
#[test]
fn remove_value_rejects_missing_bounds_and_arity() {
    for (tag, source, code, bound) in [
        (
            "arity",
            r#"fn main() { let mut a = [1]; println(a.remove_value()); }"#,
            "E0202",
            None,
        ),
        (
            "no-partialeq",
            r#"struct NoEq { s: String }
fn main() { let mut a = [NoEq { s: "x".to_string() }]; println(a.remove_value(NoEq { s: "x".to_string() })); }"#,
            "E0236",
            Some("T: PartialEq"),
        ),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && err.contains(code)
                && !err.contains("E0516")
                && bound.is_none_or(|b| err.contains(b)),
            "{tag}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
