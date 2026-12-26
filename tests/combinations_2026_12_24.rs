//! B-2026-12-24-14: `Vec.combinations_eager(k)` / `Vec.permutations_eager()`.

use std::path::PathBuf;
use std::process::{Command, Stdio};

const PROGRAM: &str = r#"fn main() {
    let v: Vec[i64] = [1, 2, 3];
    println(f"{v.combinations_eager(2)}");
    println(f"{v.combinations_eager(0)} {v.combinations_eager(4)} {v.combinations_eager(-1)}");
    println(f"{v.permutations_eager()}");
    let e: Vec[i64] = Vec.new();
    println(f"{e.permutations_eager()} {e.combinations_eager(0)}");
    println(f"{v} {v.combinations_eager(3)}");
    let d: Vec[i64] = [1, 1, 2];
    println(f"{d.combinations_eager(2)}");
    println(f"{d.permutations_eager()}");
    let a: Array[i64, 3] = [4, 5, 6];
    let s: Slice[i64] = a[0..2];
    println(f"{a.combinations_eager(2)} {s.permutations_eager()}");
    let words: Vec[String] = ["a".to_string(), "b".to_string()];
    let mut combinations = words.combinations_eager(1);
    let mut first = combinations.remove(0);
    let mut word = first.remove(0);
    word.push_str("!");
    println(f"{word} {words[0]} {combinations[0][0]}");
    let mut permutations = words.permutations_eager();
    let mut permutation = permutations.remove(0);
    let mut first_word = permutation.remove(0);
    first_word.push_str("?");
    println(f"{first_word} {words[0]} {permutations[0][1]}");
}
"#;
const WANT: &str = "[[1, 2], [1, 3], [2, 3]]\n[[]] [] []\n[[1, 2, 3], [1, 3, 2], [2, 1, 3], [2, 3, 1], [3, 1, 2], [3, 2, 1]]\n[[]] [[]]\n[1, 2, 3] [[1, 2, 3]]\n[[1, 1], [1, 2], [1, 2]]\n[[1, 1, 2], [1, 2, 1], [1, 1, 2], [1, 2, 1], [2, 1, 1], [2, 1, 1]]\n[[4, 5], [4, 6], [5, 6]] [[4, 5], [5, 4]]\na! a b\na? a a\n";

fn program(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-combinations-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("main.kara");
    std::fs::write(&path, PROGRAM).expect("write");
    path
}

fn check(out: std::process::Output, tag: &str) {
    assert!(
        out.status.success(),
        "{tag}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{tag}");
}

#[test]
fn vec_combinations_and_permutations() {
    let path = program("interp");
    check(
        Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg("__mir-run")
            .arg(&path)
            .stdin(Stdio::null())
            .output()
            .expect("karac"),
        "interp",
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn vec_combinations_and_permutations_compiled() {
    let path = program("compiled");
    for lane in ["__mir-llvm-run", "run"] {
        check(
            Command::new(env!("CARGO_BIN_EXE_karac"))
                .arg(lane)
                .arg(&path)
                .stdin(Stdio::null())
                .output()
                .expect("karac"),
            lane,
        );
    }
    let dir = path.parent().unwrap();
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
    check(Command::new(exe).output().expect("AOT exe"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}
