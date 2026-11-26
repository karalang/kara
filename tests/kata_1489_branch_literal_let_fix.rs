//! Kata 1489 (B-2026-12-04-50): its Rust arm's closure was written `-> i32`, which
//! `karac fix` deletes, so `let mut weight = 0; weight += edges[i][2]` keeps
//! `weight` an `i64` (design.md §8 Literals) and `if count == n - 1 { weight
//! } else { i32.MAX }` was refused as "type mismatch in branches" with no
//! edit, while the same `weight` passed to an `i32` parameter is offered
//! `weight: i32` (B-2026-11-08-20). The branches of an `if`, an `if let` and
//! a `match` now offer it too.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

/// The diagnostics of `src`, then the source `karac fix` leaves, then
/// whether that checks clean, then what it prints.
fn fix_and_run(tag: &str, src: &str) -> (String, String, bool, String) {
    let path = std::env::temp_dir().join(format!("karac-k1489-{tag}-{}.kara", std::process::id()));
    let file = path.to_str().unwrap();
    std::fs::write(&path, src).unwrap();
    let diag = text(&karac(&["check", file]));
    let _ = karac(&["fix", file]);
    let fixed = std::fs::read_to_string(&path).unwrap();
    let clean = karac(&["check", file]).status.success();
    let out = String::from_utf8_lossy(&karac(&["__mir-run", file]).stdout).into_owned();
    let _ = std::fs::remove_file(&path);
    (diag, fixed, clean, out)
}

const SUM: &str = "    let w: Vec[i32] = [3, 4].to_vec();\n    let mut total = 0;\n    \
                   for x in w.iter() {\n        total += x;\n    }\n";

#[test]
fn an_if_beside_a_widened_literal_binding_offers_its_annotation() {
    let src = format!(
        "fn main() {{\n{SUM}    let best = if total > 5 {{ total }} else {{ i32.MAX }};\n    \
         println(f\"{{best}}\");\n}}\n"
    );
    let (diag, fixed, clean, out) = fix_and_run("if", &src);
    assert!(
        diag.contains("type mismatch in branches: expected 'i64', found 'i32'"),
        "{diag}"
    );
    assert!(diag.contains("declare it `total: i32`"), "{diag}");
    assert!(fixed.contains("let mut total: i32 = 0;"), "{fixed}");
    assert!(clean, "{fixed}");
    assert_eq!(out, "7\n");
}

#[test]
fn a_match_beside_a_widened_literal_binding_offers_its_annotation() {
    let src = format!(
        "fn main() {{\n{SUM}    let best = match total > 9 {{\n        true => total,\n        \
         false => i32.MAX,\n    }};\n    println(f\"{{best}}\");\n}}\n"
    );
    let (diag, fixed, clean, out) = fix_and_run("match", &src);
    assert!(diag.contains("declare it `total: i32`"), "{diag}");
    assert!(fixed.contains("let mut total: i32 = 0;"), "{fixed}");
    assert!(clean, "{fixed}");
    assert_eq!(out, "2147483647\n");
}

#[test]
fn an_if_let_beside_a_widened_literal_binding_offers_its_annotation() {
    let src = format!(
        "fn main() {{\n{SUM}    let cap: Option[i32] = None;\n    \
         let best = if let Some(c) = cap {{ c }} else {{ total }};\n    println(f\"{{best}}\");\n}}\n"
    );
    let (diag, fixed, clean, out) = fix_and_run("iflet", &src);
    assert!(diag.contains("declare it `total: i32`"), "{diag}");
    assert!(fixed.contains("let mut total: i32 = 0;"), "{fixed}");
    assert!(clean, "{fixed}");
    assert_eq!(out, "7\n");
}

#[test]
fn the_kata_1489_closure_with_its_return_type_deleted_is_fixed_to_its_answer() {
    let src = "fn main() {\n    let edges: Vec[Vec[i32]] = [[0, 1, 4], [1, 2, 3]].to_vec();\n    \
               let mst = |skip: i64| -> i32 {\n        let mut weight = 0;\n        \
               let mut count = 0;\n        for i in 0..edges.len() {\n            \
               if i != skip {\n                weight += edges[i][2];\n                \
               count += 1;\n            }\n        }\n        \
               if count == 2 { weight } else { i32.MAX }\n    };\n    \
               println(f\"{mst(-1)} {mst(0)}\");\n}\n";
    let path =
        std::env::temp_dir().join(format!("karac-k1489-closure-{}.kara", std::process::id()));
    let file = path.to_str().unwrap();
    std::fs::write(&path, src).unwrap();
    for _ in 0..3 {
        let _ = karac(&["fix", file]);
    }
    let fixed = std::fs::read_to_string(&path).unwrap();
    let check = karac(&["check", file]);
    let out = String::from_utf8_lossy(&karac(&["__mir-run", file]).stdout).into_owned();
    let _ = std::fs::remove_file(&path);
    assert!(check.status.success(), "{}\n{fixed}", text(&check));
    assert!(fixed.contains("let mut weight: i32 = 0;"), "{fixed}");
    assert!(!fixed.contains("-> i32 {"), "{fixed}");
    assert_eq!(out, "7 2147483647\n");
}

#[test]
fn branches_of_two_fixed_widths_get_no_annotation() {
    let src =
        "fn main() {\n    let a: i64 = 5;\n    let b = if a > 2 { a } else { i32.MAX };\n    \
               println(f\"{b}\");\n}\n";
    let (diag, _, clean, _) = fix_and_run("fixed", src);
    assert!(!clean, "{diag}");
    assert!(diag.contains("type mismatch in branches"), "{diag}");
    assert!(!diag.contains("declare it"), "{diag}");
}
