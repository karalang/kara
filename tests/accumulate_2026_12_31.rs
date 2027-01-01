//! B-2026-12-25-9 (partial): eager accumulate preserves order and inputs.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    let a: Vec[i64] = [1, 2, 3, 4];
    for v in a.accumulate_eager(|acc, x| acc + x).iter() { println(v); }
    for v in a.accumulate_eager(|acc, x| acc * x).iter() { println(v); }
    let empty: Vec[i64] = [];
    println(empty.accumulate_eager(|acc, x| acc + x).len());
    let one: Vec[i64] = [7];
    for v in one.accumulate_eager(|acc, x| acc + x).iter() { println(v); }
    let l = a.as_slice();
    println(l.accumulate_eager(|acc, x| acc + x).len());
    println(a.len());
    println(a[0]);
    let words: Vec[String] = ["a".to_string(), "b".to_string(), "c".to_string()];
    for w in words.accumulate_eager(|acc, x| acc + x).iter() { println(w); }
    println(words[0]);
}
"#;
const WANT: &str = "1\n3\n6\n10\n1\n2\n6\n24\n0\n7\n4\n4\n1\na\nab\nabc\na\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-accumulate-eager-{tag}-{}",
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
fn accumulate_preserves_order_and_inputs_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn accumulate_native_matches_interpreter() {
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
fn accumulate_rejects_missing_bounds_and_arity() {
    for (tag, source, code, bound) in [
        (
            "arity",
            r#"fn main() { let a = [1]; println(a.accumulate_eager().len()); }"#,
            "E0202",
            None,
        ),
        (
            "no-clone",
            r#"struct NoClone { s: String }
fn main() { let a = [NoClone { s: "x".to_string() }]; println(a.accumulate_eager(|acc, x| acc).len()); }"#,
            "E0200",
            Some("T: Clone"),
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
