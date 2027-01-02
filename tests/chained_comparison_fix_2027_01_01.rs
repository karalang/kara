//! B-2026-12-31-2 (remaining half): a chained comparison named the
//! `a < b and b < c` rewrite but `karac fix` offered no machine edit.
//! The rewrite is exact when the middle operand can be read twice with
//! no effect (a name or a plain literal); a middle that could run code
//! stays help-only.

#[path = "mend_support/mod.rs"]
mod mend_support;

use mend_support::{assert_refusal, assert_repair, assert_unchanged};

#[test]
fn chained_comparison_with_named_middle_is_repaired() {
    assert_repair(
        "chain-named-middle",
        "fn main() {\n    let x = 5;\n    if 1 < x < 10 {\n        println(\"in\");\n    }\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    let x = 5;\n    if 1 < x and x < 10 {\n        println(\"in\");\n    }\n}\n",
        Some("in\n"),
    );
    // No spaces around the operators: the word operator gains them.
    assert_repair(
        "chain-no-spaces",
        "fn main() {\n    let x = 5;\n    println(1<x<10);\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    let x = 5;\n    println(1<x and x < 10);\n}\n",
        Some("true\n"),
    );
    // Equality chains take the same rewrite, as in Python.
    assert_repair(
        "chain-equality",
        "fn main() {\n    let x = 5;\n    println(5 == x == 5);\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    let x = 5;\n    println(5 == x and x == 5);\n}\n",
        Some("true\n"),
    );
}

#[test]
fn raw_identifier_middle_keeps_raw_spelling() {
    assert_repair(
        "chain-raw-middle",
        "fn main() {\n    let r#type = 5;\n    println(1 < r#type < 10);\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    let r#type = 5;\n    println(1 < r#type and r#type < 10);\n}\n",
        Some("true\n"),
    );
}

#[test]
fn triple_chain_and_literal_middles_are_repaired() {
    // Each link is rewritten once; the literal middle of the second
    // link is duplicated as a literal.
    assert_repair(
        "chain-triple",
        "fn main() {\n    let x = 5;\n    println(0 < x < 10 < 20);\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    let x = 5;\n    println(0 < x and x < 10 and 10 < 20);\n}\n",
        Some("true\n"),
    );
    assert_repair(
        "chain-char-middle",
        "fn main() {\n    println('a' < 'm' < 'z');\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    println('a' < 'm' and 'm' < 'z');\n}\n",
        Some("true\n"),
    );
}

#[test]
fn effectful_middle_stays_help_only() {
    // Duplicating a call would evaluate it twice, so no edit is offered.
    assert_refusal(
        "chain-call-middle",
        "fn middle() -> i64 {\n    5\n}\nfn main() {\n    println(1 < middle() < 10);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
    // Non-plain literal spellings are not resynthesized from values.
    assert_refusal(
        "chain-hex-middle",
        "fn main() {\n    println(1 < 0x5 < 10);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
    assert_refusal(
        "chain-suffixed-middle",
        "fn main() {\n    println(1 < 5i64 < 10);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
    // An index read is not duplicated either.
    assert_refusal(
        "chain-index-middle",
        "fn main() {\n    let xs = [5];\n    println(1 < xs[0] < 10);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
}

#[test]
fn mixed_chain_is_refused_whole_not_partially_edited() {
    // The rewrite is atomic per chain: one middle that cannot be
    // duplicated refuses the whole chain, even when another link's
    // middle is a plain literal or name that would qualify alone.
    // Effectful link first, literal link second.
    assert_refusal(
        "chain-mixed-call-first",
        "fn middle() -> i64 {\n    5\n}\nfn main() {\n    println(1 < middle() < 10 < 20);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
    // Pure link first, effectful link second: the edit already
    // offered for the first link must be retracted.
    assert_refusal(
        "chain-mixed-call-second",
        "fn middle() -> i64 {\n    5\n}\nfn main() {\n    let x = 5;\n    println(1 < x < middle() < 20);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
    // Index middles behave the same in both directions.
    assert_refusal(
        "chain-mixed-index-first",
        "fn main() {\n    let xs = [5];\n    println(1 < xs[0] < 10 < 20);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
    assert_refusal(
        "chain-mixed-index-second",
        "fn main() {\n    let x = 5;\n    let xs = [5];\n    println(1 < x < xs[0] < 20);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
}

#[test]
fn leading_not_chain_stays_help_only() {
    // Kāra binds `not` tighter than comparison, Python looser, so
    // rewriting a leading-`not` chain would silently pick one
    // reading of an ambiguous spelling.
    assert_refusal(
        "chain-leading-not",
        "fn main() {\n    println(not true == true == false);\n}\n",
        &[("E0001", "comparisons do not chain")],
    );
    // The parenthesized spelling is unambiguous and still repairs.
    assert_repair(
        "chain-parenthesized-not",
        "fn main() {\n    println((not true) == true == false);\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    println((not true) == true and true == false);\n}\n",
        Some("false\n"),
    );
    // A parenthesized raw-identifier middle keeps its spelling.
    assert_repair(
        "chain-parenthesized-raw-middle",
        "fn main() {\n    let r#type = 5;\n    println(1 < (r#type) < 10);\n}\n",
        &[("E0001", "comparisons do not chain")],
        "fn main() {\n    let r#type = 5;\n    println(1 < (r#type) and r#type < 10);\n}\n",
        Some("true\n"),
    );
}

#[test]
fn unchained_controls_are_unchanged() {
    assert_unchanged(
        "chain-and-control",
        "fn main() {\n    let x = 5;\n    println(1 < x and x < 10);\n}\n",
        Some("true\n"),
    );
    // A parenthesized comparison is a deliberate operand, not a chain.
    assert_unchanged(
        "chain-parenthesized-control",
        "fn main() {\n    let x = 5;\n    println((1 < x) == true);\n}\n",
        Some("true\n"),
    );
}
