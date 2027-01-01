//! B-2026-12-31-2 (partial): bare `abs(x)` named the method spelling
//! `x.abs()` but `karac fix` offered no machine edit. The pure numeric
//! method-as-function spellings are a one-to-one rewrite, so they now
//! carry the edit; mutating/ambiguous names stay help-only.

#[path = "mend_support/mod.rs"]
mod mend_support;

use mend_support::{assert_refusal, assert_repair, assert_unchanged};

#[test]
fn bare_abs_is_repaired_to_method_call() {
    assert_repair(
        "bare-abs-i64",
        "fn main() {\n    let x: i64 = -7;\n    println(abs(x));\n}\n",
        &[("E0100", "`x.abs()`")],
        "fn main() {\n    let x: i64 = -7;\n    println(x.abs());\n}\n",
        Some("7\n"),
    );
    // A non-trivial receiver is parenthesized, not spliced.
    assert_repair(
        "bare-abs-expression",
        "fn main() {\n    let x: i64 = 3;\n    println(abs(x - 10));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    let x: i64 = 3;\n    println((x - 10).abs());\n}\n",
        Some("7\n"),
    );
    // Float receiver and another unary spelling.
    assert_repair(
        "bare-sqrt-f64",
        "fn main() {\n    let x: f64 = 16.0;\n    println(sqrt(x));\n}\n",
        &[("E0100", "`x.sqrt()`")],
        "fn main() {\n    let x: f64 = 16.0;\n    println(x.sqrt());\n}\n",
        Some("4.0\n"),
    );
}

#[test]
fn bare_pow_moves_receiver() {
    assert_repair(
        "bare-pow",
        "fn main() {\n    let x: i64 = 3;\n    println(pow(x, 2));\n}\n",
        &[("E0100", "`x.pow(...)`")],
        "fn main() {\n    let x: i64 = 3;\n    println(x.pow(2));\n}\n",
        Some("9\n"),
    );
}

#[test]
fn wrong_arity_and_mutating_names_stay_help_only() {
    // abs with two arguments is not the method spelling; no edit.
    assert_refusal(
        "bare-abs-two-args",
        "fn main() {\n    let x: i64 = -7;\n    println(abs(x, 1));\n}\n",
        &[("E0100", "is a method")],
    );
    // sort mutates its receiver; rewriting could drop the result the
    // author expected, so it stays a diagnostic without an edit.
    assert_refusal(
        "bare-sort-help-only",
        "fn main() {\n    let mut xs: Vec[i64] = [2, 1];\n    sort(xs);\n    println(xs);\n}\n",
        &[("E0100", "is a method")],
    );
}

#[test]
fn method_spelling_control_is_unchanged() {
    assert_unchanged(
        "abs-method-control",
        "fn main() {\n    let x: i64 = -7;\n    println(x.abs());\n}\n",
        Some("7\n"),
    );
}
