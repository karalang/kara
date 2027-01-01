//! B-2026-12-25-9 (partial): eager pairwise preserves order and inputs.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"#[derive(Clone)]
struct Key { n: i64, tag: String }
fn main() {
    let a: Vec[i64] = [1, 3, 5, 8];
    for p in a.pairwise_eager().iter() { println(f"{p.0} {p.1}"); }
    let empty: Vec[i64] = [];
    println(empty.pairwise_eager().len());
    let one: Vec[i64] = [7];
    println(one.pairwise_eager().len());
    let two: Vec[i64] = [7, 9];
    for p in two.pairwise_eager().iter() { println(f"{p.0} {p.1}"); }
    let l = a.as_slice();
    println(l.pairwise_eager().len());
    println(a.len());
    let x = [Key { n: 1, tag: "first".to_string() }, Key { n: 2, tag: "second".to_string() }];
    let mut z = x.pairwise_eager();
    z[0].0.tag = "changed".to_string();
    println(f"{z[0].0.n} {z[0].0.tag} {x[0].tag} {z[0].1.n} {z[0].1.tag} {x[1].tag}");
}
"#;
const WANT: &str = "1 3\n3 5\n5 8\n0\n0\n7 9\n3\n4\n1 changed first 2 second second\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("karac-pairwise-eager-{tag}-{}", std::process::id()));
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
fn pairwise_preserves_order_and_inputs_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn pairwise_native_matches_interpreter() {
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
fn pairwise_rejects_missing_bounds_and_arity() {
    for (tag, source, code, bound) in [
        (
            "arity",
            r#"fn main() { let a = [1]; println(a.pairwise_eager(a).len()); }"#,
            "E0202",
            None,
        ),
        (
            "no-clone",
            r#"struct NoClone { s: String }
fn main() { let a = [NoClone { s: "x".to_string() }]; println(a.pairwise_eager().len()); }"#,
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
