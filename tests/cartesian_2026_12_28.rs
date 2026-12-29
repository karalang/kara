//! B-2026-12-25-9 (partial): eager left-major cartesian product with independent owned elements.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"#[derive(Clone)]
struct Key { n: i64, tag: String }
fn main() {
    let a: Vec[i64] = [1, 2];
    let b: Vec[String] = ["x".to_string(), "y".to_string(), "x".to_string()];
    let mut pairs = a.cartesian_product_eager(b);
    println(f"{pairs.len()} {a.len()} {b.len()}");
    for p in pairs.iter() { println(f"{p.0} {p.1}"); }
    pairs[0].1 = "changed".to_string();
    println(f"{b[0]} {pairs[0].1} {pairs[2].1}");
    let none: Vec[i64] = [];
    println(none.cartesian_product_eager(b).len());
    println(a.cartesian_product_eager(none).len());
    println(none.cartesian_product_eager(none).len());
    let duplicate = [4, 4];
    println(duplicate.cartesian_product_eager(duplicate).len());
    let sl = a.as_slice();
    println(sl.cartesian_product_eager(b).len());
    let keys = [Key { n: 7, tag: "first".to_string() }];
    let kp = keys.cartesian_product_eager(b);
    println(f"{kp[0].0.n} {kp[0].0.tag} {kp[0].1} {keys[0].tag}");
}
"#;
const WANT: &str =
    "6 2 3\n1 x\n1 y\n1 x\n2 x\n2 y\n2 x\nx changed x\n0\n0\n0\n4\n6\n7 first x first\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-cartesian-eager-{tag}-{}",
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
fn cartesian_preserves_order_and_inputs_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn cartesian_native_matches_interpreter() {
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
fn cartesian_rejects_missing_bounds_and_arity() {
    for (tag, source, code) in [
        (
            "reject-arity",
            r#"fn main() { let a = [1]; println(a.cartesian_product_eager().len()); }
"#,
            "E0202",
        ),
        (
            "reject-no-clone-left",
            r#"struct NoClone { s: String }
fn main() { let a = [NoClone { s: "n".to_string() }]; let b = [1]; println(a.cartesian_product_eager(b).len()); }
"#,
            "E0200",
        ),
        (
            "reject-no-clone-right",
            r#"struct NoClone { s: String }
fn main() { let a = [1]; let b = [NoClone { s: "n".to_string() }]; println(a.cartesian_product_eager(b).len()); }
"#,
            "E0200",
        ),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        let bound = match tag {
            "reject-no-clone-left" => Some("T: Clone"),
            "reject-no-clone-right" => Some("U: Clone"),
            _ => None,
        };
        assert!(
            !out.status.success()
                && err.contains(code)
                && !err.contains("E0516")
                && bound.is_none_or(|bound| err.contains(bound)),
            "{tag}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
