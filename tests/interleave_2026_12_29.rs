//! B-2026-12-25-9 (partial): eager interleave preserves order, aliases and owned values.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"#[derive(Clone)]
struct Key { n: i64, tag: String }
fn main() {
    let a: Vec[i64] = [1, 3, 5];
    let b: Vec[i64] = [2, 4];
    for n in a.interleave_eager(b).iter() { println(n); }
    for n in b.interleave_eager(a).iter() { println(n); }
    let empty: Vec[i64] = [];
    println(empty.interleave_eager(empty).len());
    for n in empty.interleave_eager(b).iter() { println(n); }
    for n in b.interleave_eager(empty).iter() { println(n); }
    for n in b.interleave_eager(b).iter() { println(n); }
    let l = a.as_slice();
    for n in l.interleave_eager(b).iter() { println(n); }
    println(f"{a.len()} {b.len()}");
    let x = [Key { n: 1, tag: "original".to_string() }];
    let y = [Key { n: 2, tag: "right".to_string() }];
    let mut z = x.interleave_eager(y);
    z[0].tag = "changed".to_string();
    println(f"{z[0].n} {z[0].tag} {x[0].tag} {z[1].n} {z[1].tag} {y[0].tag}");
}
"#;
const WANT: &str = "1\n2\n3\n4\n5\n2\n1\n4\n3\n5\n0\n2\n4\n2\n4\n2\n2\n4\n4\n1\n2\n3\n4\n5\n3 2\n1 changed original 2 right right\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-interleave-eager-{tag}-{}",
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
fn interleave_preserves_order_and_inputs_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn interleave_native_matches_interpreter() {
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
fn interleave_rejects_missing_bounds_and_arity() {
    for (tag, source, code, bound) in [
        (
            "arity",
            r#"fn main() { let a = [1]; println(a.interleave_eager().len()); }"#,
            "E0202",
            None,
        ),
        (
            "no-clone",
            r#"struct NoClone { s: String }
fn main() { let a = [NoClone { s: "x".to_string() }]; println(a.interleave_eager(a).len()); }"#,
            "E0200",
            Some("T: Clone"),
        ),
        (
            "element-type",
            r#"fn main() { let a = [1]; let b = ["x".to_string()]; println(a.interleave_eager(b).len()); }"#,
            "E0200",
            None,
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
