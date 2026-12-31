//! B-2026-12-30-5: a known unit variant (`None`, a user `Red`) in a
//! refutable pattern position must never be case-normalized into a fresh
//! binding by `karac fix` — that silently changes a match into a catch-all
//! (and, for `while let`, an infinite loop). Ordinary binding case fixes
//! and valid irrefutable-pattern warnings must be preserved.
//!
//! Note: a *valid* unit-variant let-else (`let None = opt else { … }`) is
//! still rejected E0127 today; that acceptance gap is pre-existing and out
//! of scope here — what is pinned is that `fix` refuses rather than
//! rewriting it into a binding.

mod mend_support;

use mend_support::{
    assert_check_warning, assert_refusal, assert_refusal_without, assert_repair, assert_unchanged,
};

#[test]
fn none_over_scalar_is_refused_in_every_let_form() {
    assert_refusal(
        "none-if-let-scalar",
        "fn main() { let x = 1; if let None = x { println(1); } }\n",
        &[("E0273", "is an enum-variant pattern")],
    );
    // Never executed: the unsafe repair would loop forever.
    assert_refusal(
        "none-while-let-scalar",
        "fn main() { let x = 1; while let None = x { println(1); } }\n",
        &[("E0273", "is an enum-variant pattern")],
    );
    assert_refusal(
        "none-let-else-scalar",
        "fn main() { let x = 1; let None = x else { return; }; println(1); }\n",
        &[("E0127", "binding names must be Value-class")],
    );
}

#[test]
fn known_unit_variants_in_let_else_are_refused() {
    // User-defined unit variant: the resolver knows `Red`, so the same
    // unsafe rename must be suppressed as for prelude `None`.
    assert_refusal(
        "user-variant-let-else",
        "enum Color { Red, Blue }\nfn main() { let x = 7; let Red = x else { return; }; println(1); }\n",
        &[("E0127", "binding names must be Value-class")],
    );
    // Even over a matching scrutinee type, fix must not turn the variant
    // into a binding (valid unit let-else acceptance is pre-existing).
    assert_refusal(
        "none-let-else-option",
        "fn main() { let x: Option[i64] = None; let None = x else { return; }; println(1); }\n",
        &[("E0127", "binding names must be Value-class")],
    );
    // Nested inside a tuple pattern in let-else position.
    assert_refusal(
        "user-variant-nested-let-else",
        "enum Color { Red, Blue }\nfn main() { let t = (7, 1); let (Red, n) = t else { return; }; println(n); }\n",
        &[("E0127", "binding names must be Value-class")],
    );
}

#[test]
fn valid_variant_patterns_are_unchanged() {
    assert_unchanged(
        "valid-none-if-let",
        "fn main() { let o: Option[i64] = None; if let None = o { println(1); } else { println(2); } }\n",
        Some("1\n"),
    );
    assert_unchanged(
        "valid-some-let-else",
        "fn main() { let o: Option[i64] = Some(3); let Some(n) = o else { return; }; println(n); }\n",
        Some("3\n"),
    );
    assert_unchanged(
        "valid-user-variant-match",
        "enum Color { Red, Blue }\nfn main() { let c = Color.Red; match c { Red => println(1), Blue => println(2) } }\n",
        Some("1\n"),
    );
}

#[test]
fn irrefutable_warnings_survive_for_valid_patterns() {
    assert_check_warning(
        "irrefutable-array",
        "fn main() { let a: Array[i64, 2] = [1, 2]; if let [x, y] = a { println(x + y); } }\n",
        &[("irrefutable_let_pattern", "irrefutable `if let` pattern")],
        Some("3\n"),
    );
    assert_check_warning(
        "irrefutable-bool-or",
        "fn main() { let b = true; if let true | false = b { println(1); } }\n",
        &[("irrefutable_let_pattern", "irrefutable `if let` pattern")],
        Some("1\n"),
    );
    assert_check_warning(
        "irrefutable-single-variant",
        "enum Only { One }\nfn main() { let x: Only = Only.One; if let Only.One = x { println(1); } }\n",
        &[("irrefutable_let_pattern", "irrefutable `if let` pattern")],
        Some("1\n"),
    );
    assert_check_warning(
        "irrefutable-nested-tuple-variant",
        "enum Only { One }\nfn main() { let t = (Only.One, 7); if let (Only.One, n) = t { println(n); } }\n",
        &[("irrefutable_let_pattern", "irrefutable `if let` pattern")],
        Some("7\n"),
    );
}

#[test]
fn ordinary_let_none_and_some_bindings_are_repaired() {
    // The suppression above is for refutable pattern positions only: an
    // ordinary `let` binding spelled `None`/`Some` is a plain Value-class
    // naming error (E0127) whose rename repair must keep working.
    assert_repair(
        "ordinary-let-none-binding",
        "fn main() { let None = 7; println(None); }\n",
        &[("E0127", "binding names must be Value-class")],
        "fn main() { let none = 7; println(none); }\n",
        Some("7\n"),
    );
    assert_repair(
        "ordinary-let-some-binding",
        "fn main() { let Some = 7; println(Some); }\n",
        &[("E0127", "binding names must be Value-class")],
        "fn main() { let some = 7; println(some); }\n",
        Some("7\n"),
    );
}

#[test]
fn ill_typed_nested_patterns_draw_no_irrefutable_warning() {
    // A nested variant pattern against a scalar element is ill-typed
    // (E0273); the pattern error must suppress the irrefutable-pattern
    // warning even though the single-variant enum would otherwise make
    // the nested pattern look irrefutable.
    assert_refusal_without(
        "nested-only-one-over-scalar-if-let",
        "enum Only { One }\nfn main() { let t: (i64, i64) = (7, 7); if let (Only.One, n) = t { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
    assert_refusal_without(
        "nested-only-one-over-scalar-while-let",
        "enum Only { One }\nfn main() { let t: (i64, i64) = (7, 7); while let (Only.One, n) = t { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
    assert_refusal_without(
        "nested-none-over-scalar-if-let",
        "fn main() { let t: (i64, i64) = (7, 7); if let (None, n) = t { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
    // Deeper nesting inside a constructor pattern behaves the same.
    assert_refusal_without(
        "nested-only-one-inside-some",
        "enum Only { One }\nfn main() { let o: Option[(i64, i64)] = Some((7, 7)); if let Some((Only.One, n)) = o { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
    // Without the annotation the tuple element is still an open
    // integer-literal variable at pattern-check time; it can only ever
    // take a number type, so this is the same ill-typed pattern — not an
    // irrefutable one whose Mend fix may rewrite it into a plain `let`
    // (which then case-renamed `Only.One` into a binding).
    assert_refusal_without(
        "nested-only-one-over-unannotated-tuple-if-let",
        "enum Only { One }\nfn main() { let t = (7, 7); if let (Only.One, n) = t { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
    assert_refusal_without(
        "nested-only-one-over-unannotated-tuple-while-let",
        "enum Only { One }\nfn main() { let t = (7, 7); while let (Only.One, n) = t { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
    // A constructor pattern over an unannotated literal element, and a
    // float-literal element, are the same proven mismatch.
    assert_refusal_without(
        "nested-some-over-unannotated-tuple-if-let",
        "fn main() { let t = (7, 7); if let (Some(n), m) = t { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
    assert_refusal_without(
        "nested-only-one-over-float-tuple-if-let",
        "enum Only { One }\nfn main() { let t = (7.0, 7); if let (Only.One, n) = t { println(n); } }\n",
        &[("E0273", "is an enum-variant pattern")],
        &["irrefutable_let_pattern"],
    );
}
