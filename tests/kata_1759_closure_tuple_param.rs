//! Kata 1759 (B-2026-12-04-52): `let add = |(a, b)| a + b; add((1, 2))` was refused
//! "tuple pattern used but type is `?T0`", a closure's parameter whose type
//! only its first call fixes (design.md § Closures) meeting a tuple pattern
//! in the `let`/parameter binder, which, unlike a `match` arm, never made
//! the open type a tuple. The same message was a cascade beside the real
//! error in kata 1759's `bytes.windows(2).fold((1, 1), |(count, run), pair|
//! ..)`, printed before the `.into_iter()` advice. A tuple pattern over an
//! open type now makes it a tuple of fresh types, and a method called on a
//! name bound in such a pattern is offered the whole pattern's annotation
//! where it was offered `|s: String|`.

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

/// What `karac check` says about `src`, whether it passed, and what
/// `karac __mir-run` prints.
fn check_and_run(tag: &str, src: &str) -> (String, bool, String) {
    let path = std::env::temp_dir().join(format!("karac-k1759-{tag}-{}.kara", std::process::id()));
    let file = path.to_str().unwrap();
    std::fs::write(&path, src).unwrap();
    let check = karac(&["check", file]);
    let out = String::from_utf8_lossy(&karac(&["__mir-run", file]).stdout).into_owned();
    let _ = std::fs::remove_file(&path);
    (text(&check), check.status.success(), out)
}

#[test]
fn a_closure_tuple_parameter_takes_its_type_from_the_call() {
    let src = "fn main() {\n    let add = |(a, b)| a + b;\n    println(f\"{add((1, 2))}\");\n    \
               let f = |((a, b), c)| a * b + c;\n    println(f\"{f(((3, 4), 5))}\");\n}\n";
    let (diag, clean, out) = check_and_run("call", src);
    assert!(clean, "{diag}");
    assert_eq!(out, "3\n17\n");
}

#[test]
fn a_method_on_a_name_bound_in_a_closure_tuple_parameter_offers_the_whole_annotation() {
    // The body is checked before the call types the parameter, so `s.len()`
    // needs an annotation, and it goes on the whole pattern.
    let src =
        "fn main() {\n    let g = |(s, n)| s.len() + n;\n    let word = \"abc\".to_string();\n    \
               println(f\"{g((word, 4))}\");\n}\n";
    let path = std::env::temp_dir().join(format!("karac-k1759-fix-{}.kara", std::process::id()));
    let file = path.to_str().unwrap();
    std::fs::write(&path, src).unwrap();
    let diag = text(&karac(&["check", file]));
    let _ = karac(&["fix", file]);
    let fixed = std::fs::read_to_string(&path).unwrap();
    let out = String::from_utf8_lossy(&karac(&["__mir-run", file]).stdout).into_owned();
    let _ = std::fs::remove_file(&path);
    assert!(
        diag.contains(
            "`s` is bound in a tuple pattern, so annotate the whole parameter: `: (String, i64)`"
        ),
        "{diag}"
    );
    assert!(
        fixed.contains("let g = |(s, n): (String, i64)| s.len() + n;"),
        "{fixed}"
    );
    assert_eq!(out, "7\n");
}

#[test]
fn a_closure_tuple_parameter_called_with_the_wrong_shape_is_refused_at_the_call() {
    let src =
        "fn main() {\n    let add = |(a, b)| a + b;\n    println(f\"{add((1, 2, 3))}\");\n}\n";
    let (diag, clean, _) = check_and_run("arity", src);
    assert!(!clean);
    assert!(
        !diag.contains("tuple pattern used but type is `?T"),
        "{diag}"
    );
    assert!(diag.contains("found '(i64, i64, i64)'"), "{diag}");
}

#[test]
fn a_tuple_pattern_over_a_number_is_still_refused() {
    let src = "fn main() {\n    let x = 5;\n    let (a, b) = x;\n    println(f\"{a} {b}\");\n}\n";
    let (diag, clean, _) = check_and_run("number", src);
    assert!(!clean);
    assert!(
        diag.contains("tuple pattern used but type is `i64`"),
        "{diag}"
    );
}

#[test]
fn a_fold_over_windows_without_into_iter_gives_the_advice_alone() {
    let src = "fn count(s: String) -> i64 {\n    let bytes = s.bytes();\n    \
               let (count, _) = bytes.windows(2).fold((1, 1), |(count, run), pair| {\n        \
               let run = if pair[0] == pair[1] { run + 1 } else { 1 };\n        ((count + run) % 7, run)\n    });\n    \
               count\n}\n\nfn main() {\n    println(f\"{count(\"aab\")}\");\n}\n";
    let (diag, clean, _) = check_and_run("windows", src);
    assert!(!clean);
    assert!(
        diag.contains("write `bytes.windows(2).into_iter().fold(...)`"),
        "{diag}"
    );
    assert!(!diag.contains("tuple pattern used"), "{diag}");
    assert!(diag.contains("1 error(s) found"), "{diag}");
}
