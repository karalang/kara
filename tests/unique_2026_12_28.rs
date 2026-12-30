//! B-2026-12-25-9 (partial): eager stable Vec.unique, not the iterator adapter.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"#[derive(Clone)]
struct Key { k: i64, tag: String }
impl PartialEq for Key { fn eq(ref self, other: ref Key) -> bool { self.k == other.k } }
fn main() {
    let v: Vec[i64] = [3, 1, 3, 2, 1];
    let u = v.unique();
    println(f"{u.len()} {u[0]} {u[1]} {u[2]} {v.len()} {v[4]}");
    let empty: Vec[i64] = [];
    println(empty.unique().len());
    let same = [2, 2, 2];
    let only = same.unique();
    println(f"{only.len()} {only[0]}");
    let words: Vec[String] = ["ab".to_string(), "cd".to_string(), "ab".to_string(), "".to_string()];
    let mut distinct = words.unique();
    println(f"{distinct.len()} {distinct[0]} {distinct[1]} {distinct[2].len()}");
    distinct[0] = "changed".to_string();
    println(f"{words[0]} {distinct[0]}");
    let keys = [Key { k: 1, tag: "first" }, Key { k: 2, tag: "other" }, Key { k: 1, tag: "third" }];
    let chosen = keys.unique();
    println(f"{chosen.len()} {chosen[0].tag} {chosen[1].tag} {keys[2].tag}");
}
"#;
const WANT: &str = "3 3 1 2 5 1\n0\n1 2\n3 ab cd 0\nab changed\n2 first other third\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-vec-unique-{tag}-{}", std::process::id()));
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
fn unique_preserves_first_and_source_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn unique_native_matches_interpreter() {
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
fn unique_rejects_missing_bounds_and_arity() {
    for (tag, source) in [
        (
            "no-eq",
            r#"#[derive(Clone)]
struct NoEq { n: i64 }
fn main() { let v = [NoEq { n: 1 }]; println(v.unique().len()); }"#,
        ),
        (
            "no-clone",
            r#"struct NoClone { n: String }
impl PartialEq for NoClone { fn eq(ref self, other: ref NoClone) -> bool { self.n == other.n } }
fn main() { let v = [NoClone { n: "x" }]; println(v.unique().len()); }"#,
        ),
        (
            "arity",
            r#"fn main() { let v = [1, 2]; println(v.unique(1).len()); }"#,
        ),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && !err.contains("E0516"),
            "{tag}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
