//! B-2026-12-02-236: `ref v[a..b]` (and `ref s[a..b]`) typed as a `ref`
//! to the range's view, and then every lane refused it with E0516 "this
//! unary operator is not lowered yet": lowering borrowed only places,
//! and a range index makes a view value, not a place. The view is now
//! made into a temporary of the scope and that is borrowed.

use std::process::Command;

fn run(src: &str, tag: &str) -> (String, String) {
    let dir = std::env::temp_dir().join(format!("karac-ref-range-{tag}-{}", std::process::id()));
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
fn ref_of_a_vec_range_borrows_the_view() {
    let src = "fn main() {\n\
               \x20   let letters: Vec[i64] = [1, 2, 3, 4].to_vec();\n\
               \x20   let mut total = 0;\n\
               \x20   for i in 0..3 {\n\
               \x20       let piece = ref letters[i..i + 2];\n\
               \x20       total += piece.iter().sum() * piece.len();\n\
               \x20   }\n\
               \x20   println(f\"{total} {letters}\");\n}\n";
    let (out, err) = run(src, "vec");
    assert_eq!(out, "30 [1, 2, 3, 4]\n", "{err}");
}

#[test]
fn ref_of_a_string_range_borrows_the_view() {
    let src = "fn main() {\n\
               \x20   let s: String = \"hello\".to_string();\n\
               \x20   let piece = ref s[1..3];\n\
               \x20   let w: Vec[String] = [\"ab\".to_string()].to_vec();\n\
               \x20   let q = ref w[0][0..1];\n\
               \x20   println(f\"{piece} {q}\");\n}\n";
    let (out, err) = run(src, "str");
    assert_eq!(out, "el a\n", "{err}");
}
