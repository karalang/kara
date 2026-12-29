//! B-2026-12-25-12 (partial): `Vec.splice(at, items)`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"struct Item { label: String }
fn main() {
    let mut v: Vec[i64] = [1, 4];
    v.splice(1, [2, 3]);
    println(f"{v}");
    v.splice(0, [0]);
    v.splice(5, [5]);
    v.splice(3, Vec.new());
    println(f"{v}");
    let mut w: Vec[String] = ["a".to_string()];
    w.splice(1, ["b".to_string(), "c".to_string()]);
    println(f"{w}");
    let mut owned = [Item { label: "left" }, Item { label: "right" }];
    let items = [Item { label: "middle" }];
    owned.splice(1, items);
    println(owned[0].label);
    println(owned[1].label);
    println(owned[2].label);
    let mut empty: Vec[Item] = [];
    empty.splice(0, [Item { label: "first" }]);
    empty.splice(0, Vec.new());
    println(empty[0].label);
}
"#;
const WANT: &str = "[1, 2, 3, 4]\n[0, 1, 2, 3, 4, 5]\n[a, b, c]\nleft\nmiddle\nright\nfirst\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-splice-{tag}-{}", std::process::id()));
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

fn check_bounds(out: Output, lane: &str) {
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{lane}: accepted invalid index");
    assert!(msg.contains("out of bounds"), "{lane}: {msg}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("after"),
        "{lane}: reached after splice"
    );
}

#[test]
fn splice_interpreter() {
    let file = program("interp", PROGRAM);
    check_output(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn splice_consumes_source() {
    let file = program(
        "moved",
        "fn main() { let mut v: Vec[String] = []; let items: Vec[String] = [\"a\".to_string()]; v.splice(0, items); println(items.len()); }",
    );
    let out = run("check", &file);
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "accepted moved source");
    assert!(msg.contains("E0500") && msg.contains("items"), "{msg}");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

fn invalid_source(at: i64) -> String {
    format!(
        "fn main() {{ let mut v: Vec[i64] = [1, 2]; v.splice({at}, [3]); println(\"after\"); }}"
    )
}

#[test]
fn splice_interpreter_bounds() {
    for at in [-1, 3] {
        let file = program(&format!("interp-bounds-{at}"), &invalid_source(at));
        check_bounds(run("__mir-run", &file), "interpreter");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[cfg(feature = "llvm")]
fn build(file: &Path) -> PathBuf {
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
    exe
}

#[cfg(feature = "llvm")]
#[test]
fn splice_compiled() {
    let file = program("compiled", PROGRAM);
    for lane in ["__mir-llvm-run", "run"] {
        check_output(run(lane, &file), lane);
    }
    check_output(Command::new(build(&file)).output().expect("AOT exe"), "AOT");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn splice_compiled_bounds() {
    for at in [-1, 3] {
        let file = program(&format!("compiled-bounds-{at}"), &invalid_source(at));
        for lane in ["__mir-llvm-run", "run"] {
            check_bounds(run(lane, &file), lane);
        }
        check_bounds(Command::new(build(&file)).output().expect("AOT exe"), "AOT");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
