//! B-2026-12-02-235: a closure whose body writes a capture only inside a
//! `??` operand (`|i| w.pop() ?? i`) captured it by shared reference, so
//! MIR borrowck refused the `pop` through it (E0517). The capture-mode
//! walk now looks inside both operands of `??`.

use std::process::Command;

fn run(src: &str, tag: &str) -> (String, String) {
    let dir = std::env::temp_dir().join(format!("karac-nil-coalesce-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_write_in_the_left_of_nil_coalesce_captures_mutably() {
    let src = "fn main() {\n\
               \x20   let mut w: Vec[i64] = [7, 8].to_vec();\n\
               \x20   let u: Vec[i64] = (0..3).map(|i| w.pop() ?? i).collect();\n\
               \x20   println(f\"{u} {w}\");\n}\n";
    let (out, err) = run(src, "left");
    assert_eq!(out, "[8, 7, 2] []\n", "{err}");
}

#[test]
fn a_write_in_the_right_of_nil_coalesce_captures_mutably() {
    let src = "fn main() {\n\
               \x20   let mut w: Vec[i64] = [7, 8].to_vec();\n\
               \x20   let mut f = |o: Option[i64]| o ?? (w.pop() ?? 0);\n\
               \x20   let a = f(None);\n\
               \x20   let b = f(Some(5));\n\
               \x20   let c = f(None);\n\
               \x20   println(f\"{a} {b} {c} {w}\");\n}\n";
    let (out, err) = run(src, "right");
    assert_eq!(out, "8 5 7 []\n", "{err}");
}
