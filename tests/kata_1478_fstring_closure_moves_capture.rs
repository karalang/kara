//! Kata 1478 (B-2026-12-04-8): a closure whose only move of a capture sits
//! inside an f-string interpolation, `|k| f"{total(v, k)}"` with `total`
//! taking `v` as `own`, was not seen to move it, so `karac check` let the
//! closure into `map`, which calls it once per item; the interpreter then
//! stopped ("main.c0 takes its environment by value and is called through
//! a reference") and the compiled program crashed.

use std::process::{Command, Stdio};

fn check(tag: &str, src: &str) -> (bool, String) {
    let path = std::env::temp_dir().join(format!("karac-k1478-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["check", path.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let _ = std::fs::remove_file(&path);
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr),
    )
}

const TOTAL: &str = "fn total(v: own Vec[i32], k: i32) -> i32 {\n    k + v.len() as i32\n}\n\n\
                     fn reads(v: Vec[i32], k: i32) -> i32 {\n    k + v.len() as i32\n}\n\n";

#[test]
fn a_move_inside_an_interpolation_makes_the_closure_once_callable() {
    let (ok, diag) = check(
        "map",
        &format!(
            "{TOTAL}fn main() {{\n    let v: Vec[i32] = [1, 2, 3].to_vec();\n    \
             let out: Vec[String] = [10, 20].iter().map(|k| f\"{{total(v, k)}}\").collect();\n    \
             println(out.join(\" \"));\n}}\n"
        ),
    );
    assert!(!ok, "{diag}");
    assert!(
        diag.contains("once-callable because it consumes captured binding 'v'"),
        "{diag}"
    );
    let (ok, diag) = check(
        "twice",
        &format!(
            "{TOTAL}fn main() {{\n    let v: Vec[i32] = [1, 2, 3].to_vec();\n    \
             let f = |k: i32| f\"{{total(v, k)}}\";\n    println(f(1));\n    println(f(2));\n}}\n"
        ),
    );
    assert!(!ok, "{diag}");
    assert!(diag.contains("OnceFn"), "{diag}");
}

#[test]
fn an_interpolation_that_only_reads_a_capture_stays_accepted() {
    for (tag, closure) in [
        ("index", "|k| f\"{v[0]} {k}\""),
        ("method", "|k| f\"{v.len() + k}\""),
        ("borrowing_call", "|k| f\"{reads(v, k)}\""),
    ] {
        let (ok, diag) = check(
            tag,
            &format!(
                "{TOTAL}fn main() {{\n    let v: Vec[i32] = [1, 2, 3].to_vec();\n    \
                 let out: Vec[String] = [10, 20].iter().map({closure}).collect();\n    \
                 println(out.join(\" \"));\n    println(f\"{{total(v, 0)}}\");\n}}\n"
            ),
        );
        assert!(ok, "{tag}: {diag}");
    }
}
