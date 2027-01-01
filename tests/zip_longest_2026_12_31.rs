//! B-2026-12-25-9 (partial): eager zip_longest pads the shorter side with None.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn show(p: (Option[i64], Option[String])) {
    let a = match p.0 { Some(v) => f"{v}", None => "-".to_string() };
    let b = match p.1 { Some(v) => v.clone(), None => "-".to_string() };
    println(f"{a} {b}");
}
fn main() {
    let a: Vec[i64] = [1, 2, 3];
    let b: Vec[String] = ["x".to_string()];
    for p in a.zip_longest_eager(b).iter() { show(p.clone()); }
    for p in b.zip_longest_eager(a).iter() {
        let x = match p.0 { Some(v) => v.clone(), None => "-".to_string() };
        let y = match p.1 { Some(v) => f"{v}", None => "-".to_string() };
        println(f"{x} {y}");
    }
    let empty: Vec[i64] = [];
    println(empty.zip_longest_eager(empty).len());
    println(f"{a.len()} {b.len()}");
    let l = a.as_slice();
    println(l.zip_longest_eager(b).len());
}
"#;
const WANT: &str = "1 x\n2 -\n3 -\nx 1\n- 2\n- 3\n0\n3 1\n3\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-zip-longest-{tag}-{}", std::process::id()));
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
fn zip_longest_pads_shorter_side_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn zip_longest_native_matches_interpreter() {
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
fn zip_longest_rejects_missing_bounds_and_arity() {
    for (tag, source, code, bound) in [
        ("arity", r#"fn main() { let a = [1]; println(a.zip_longest_eager().len()); }"#, "E0202", None),
        ("u-no-clone", "struct NoClone { s: String }\nfn main() { let a = [1]; let b = [NoClone { s: \"x\".to_string() }]; println(a.zip_longest_eager(b).len()); }", "E0200", Some("U: Clone")),
        ("no-clone", "struct NoClone { s: String }\nfn main() { let a = [NoClone { s: \"x\".to_string() }]; println(a.zip_longest_eager(a).len()); }", "E0200", Some("T: Clone")),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(code) && !err.contains("E0516") && bound.is_none_or(|b| err.contains(b)), "{tag}: {err}");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
