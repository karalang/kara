//! Kata 1496 (B-2026-12-04-51): its pairs arm takes each step as `let (dx, dy) =
//! match step { 'N' => (0, 1), 'S' => (0, -1), .. }`, then `let x =
//! xs[last] + dx; xs.push(x)` into a `Vec[i32]`. The tuples' literals keep
//! the default `i64` (design.md §8 Literals), so the push is refused, but
//! with only "write an explicit 'as i32'" and no edit, while `let (dx, dy) =
//! (0, 1)` is offered `0i32`. A tuple pattern bound from an `if`, an `if
//! let` or a `match` now reads its positions from the first branch's tuple,
//! which the later branches are checked against, and offers that literal's
//! suffix.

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
    let path = std::env::temp_dir().join(format!("karac-k1496-{tag}-{}.kara", std::process::id()));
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

fn walk(step: &str) -> String {
    format!(
        "fn main() {{\n    let mut xs: Vec[i32] = [0].to_vec();\n    let mut ys: Vec[i32] = [0].to_vec();\n    \
         for c in \"NEESW\".chars() {{\n        {step}\n        \
         let x = xs[xs.len() - 1] + dx;\n        let y = ys[ys.len() - 1] + dy;\n        \
         xs.push(x);\n        ys.push(y);\n    }}\n    println(f\"{{xs}} {{ys}}\");\n}}\n"
    )
}

const WALKED: &str = "[0, 0, 1, 2, 2, 1] [0, 1, 1, 1, 0, 0]\n";

#[test]
fn a_tuple_bound_from_a_match_offers_the_first_arms_suffixes() {
    let src = walk(
        "let (dx, dy) = match c {\n            'N' => (0, 1),\n            'S' => (0, -1),\n            \
         'E' => (1, 0),\n            _ => (-1, 0),\n        };",
    );
    let (diag, fixed, clean, out) = fix_and_run("match", &src);
    assert!(
        diag.contains("`dx` is an 'i64' because the literal it is bound to took the default"),
        "{diag}"
    );
    assert!(diag.contains("`dy` is an 'i64'"), "{diag}");
    assert!(fixed.contains("'N' => (0i32, 1i32),"), "{fixed}");
    assert!(fixed.contains("'S' => (0, -1),"), "{fixed}");
    assert!(clean, "{fixed}");
    assert_eq!(out, WALKED);
}

#[test]
fn a_tuple_bound_from_an_if_offers_the_then_branchs_suffix() {
    let src = walk(
        "let (dx, dy) = if c == 'N' {\n            (0, 1)\n        } else if c == 'E' {\n            \
         (1, 0)\n        } else if c == 'S' {\n            (0, -1)\n        } else {\n            (-1, 0)\n        };",
    );
    let (diag, fixed, clean, out) = fix_and_run("if", &src);
    assert!(diag.contains("`dx` is an 'i64'"), "{diag}");
    assert!(fixed.contains("            (0i32, 1i32)\n"), "{fixed}");
    assert!(clean, "{fixed}");
    assert_eq!(out, WALKED);
}

#[test]
fn a_tuple_bound_from_an_if_let_offers_the_then_branchs_suffix() {
    let src = "fn main() {\n    let mut xs: Vec[i32] = [5].to_vec();\n    let step: Option[i32] = Some(2);\n    \
               let (dx, _dy) = if let Some(s) = step {\n        (3, s)\n    } else {\n        (0, 0)\n    };\n    \
               let x = xs[0] + dx;\n    xs.push(x);\n    println(f\"{xs}\");\n}\n";
    let (diag, fixed, clean, out) = fix_and_run("iflet", src);
    assert!(diag.contains("`dx` is an 'i64'"), "{diag}");
    assert!(fixed.contains("        (3i32, s)\n"), "{fixed}");
    assert!(clean, "{fixed}");
    assert_eq!(out, "[5, 8]\n");
}

#[test]
fn a_first_branch_that_is_no_literal_offers_no_suffix() {
    // The first arm's position is a variable already `i64`, so a suffix on a
    // later arm would only clash with it: no edit, as before.
    let src = "fn main() {\n    let mut xs: Vec[i32] = [0].to_vec();\n    let far: i64 = 4;\n    \
               let c = 'N';\n    let (dx, _dy) = match c {\n        'N' => (far, 1),\n        _ => (1, 0),\n    };\n    \
               let x = xs[0] + dx;\n    xs.push(x);\n    println(f\"{xs}\");\n}\n";
    let (diag, fixed, clean, _) = fix_and_run("var", src);
    assert!(diag.contains("would narrow or change sign"), "{diag}");
    assert!(!diag.contains("`dx` is an 'i64' because"), "{diag}");
    assert_eq!(fixed, src);
    assert!(!clean);
}
