//! Kata 1483 (B-2026-12-04-49): `let mut stack = [0].to_vec();`, its nodes
//! popped by `while let Some(v) = stack.pop()` and pushed as `(tin[v], v)`
//! into a `Vec[(i32, i32)]`, was refused as a bare narrowing of `v` with no
//! reason and no edit, while `Vec.filled(1, 0)` gets "write that literal
//! `0i32`". A list turned `.to_vec()` holds the same literals, so the
//! first of them takes the suffix.

use std::process::{Command, Stdio};

fn karac(tag: &str, src: &str, fix: bool) -> (bool, String, String) {
    let path = std::env::temp_dir().join(format!("karac-k1483-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let run = |cmd: &str| {
        Command::new(env!("CARGO_BIN_EXE_karac"))
            .args([cmd, path.to_str().unwrap()])
            .stdin(Stdio::null())
            .output()
            .expect("karac")
    };
    let out = run("check");
    let diag =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let mut fixed = String::new();
    if fix {
        run("fix");
        fixed = std::fs::read_to_string(&path).unwrap();
    }
    let _ = std::fs::remove_file(&path);
    (out.status.success(), diag, fixed)
}

fn check_ok(tag: &str, src: &str) {
    let (ok, diag, _) = karac(tag, src, false);
    assert!(ok, "{diag}");
}

const STACK: &str = "fn main() {\n    let mut level: Vec[(i32, i32)] = Vec.new();\n    \
                     let mut stack = [0].to_vec();\n    let mut seen = Vec.filled(3, false);\n    \
                     while let Some(v) = stack.pop() {\n        seen[v] = true;\n        \
                     level.push((1i32, v));\n    }\n    println(f\"{level.len()}\");\n}\n";

#[test]
fn a_value_popped_from_a_to_vec_list_offers_the_first_literal_suffix() {
    let (ok, diag, fixed) = karac("stack", STACK, true);
    assert!(!ok, "{diag}");
    assert!(
        diag.contains("the elements of `stack` are 'i64' because the literals it is written with took the default"),
        "{diag}"
    );
    assert!(
        diag.contains("write the first of them with the suffix `i32`"),
        "{diag}"
    );
    assert!(
        fixed.contains("let mut stack = [0i32].to_vec();"),
        "{fixed}"
    );
    check_ok("stack_fixed", &fixed);
}

#[test]
fn a_to_vec_list_passed_where_a_narrower_vec_is_wanted_offers_the_suffix() {
    let src = "fn take(v: Vec[i32]) -> i64 {\n    v.len()\n}\n\nfn main() {\n    \
               let example = [1, 2].to_vec();\n    println(f\"{take(example)}\");\n}\n";
    let (ok, diag, fixed) = karac("take", src, true);
    assert!(!ok, "{diag}");
    assert!(
        diag.contains("because the literals it is written with took the default, since nothing before this use fixed their type"),
        "{diag}"
    );
    assert!(
        diag.contains("write the first of them with the suffix `i32`, which types them all"),
        "{diag}"
    );
    assert!(
        fixed.contains("let example = [1i32, 2].to_vec();"),
        "{fixed}"
    );
    check_ok("take_fixed", &fixed);
}

#[test]
fn a_to_vec_list_with_a_literal_out_of_range_gets_no_suffix() {
    let src = "fn take(v: Vec[i32]) -> i64 {\n    v.len()\n}\n\nfn main() {\n    \
               let example = [-3000000000, 2].to_vec();\n    println(f\"{take(example)}\");\n}\n";
    let (ok, diag, _) = karac("range", src, false);
    assert!(!ok, "{diag}");
    assert!(!diag.contains("with the suffix `i32`"), "{diag}");
}

#[test]
fn a_fill_keeps_its_one_literal_advice() {
    let src = "fn take(v: Vec[i32]) -> i64 {\n    v.len()\n}\n\nfn main() {\n    \
               let mut fill = Vec.filled(3, 7);\n    fill[0] += 1;\n    let n = fill[0] * 2;\n    \
               println(f\"{n} {take(fill)}\");\n}\n";
    let (_, diag, _) = karac("fill", src, false);
    if !diag.contains("All checks passed") {
        assert!(!diag.contains("literals it is written with"), "{diag}");
    }
}
