//! B-2026-12-25-5: guide Python format(x, ".Nf") without an edit.
mod mend_support;
use mend_support::{assert_refusal, assert_refusal_without, assert_unchanged};

#[test]
fn numeric_precision_format_help_only() {
    for (tag, source, hint) in [
        (
            "precision",
            r#"fn main() { let x = 1.234567; println(format(x, ".5f")); }"#,
            r#"f"{x:.5}""#,
        ),
        (
            "zero",
            r#"fn main() { let x = 1.2; println(format(x, ".0f")); }"#,
            r#"f"{x:.0}""#,
        ),
        (
            "expression",
            r#"fn main() { println(format(1.2 + 3.4, ".2f")); }"#,
            r#"f"{x:.2}""#,
        ),
        (
            "raw-name",
            r#"fn main() { let r#type = 1.2; println(format(r#type, ".2f")); }"#,
            r#"f"{r#type:.2}""#,
        ),
        (
            "two-digit",
            r#"fn main() { let x = 1.2; println(format(x, ".10f")); }"#,
            r#"f"{x:.10}""#,
        ),
    ] {
        assert_refusal(
            tag,
            source,
            &[("E0100", hint), ("E0100", "omit the trailing")],
        );
    }
}

#[test]
fn other_format_forms_keep_generic_diagnostic() {
    for (tag, source) in [
        ("hex", r#"fn main() { println(format(3, "x")); }"#),
        ("malformed", r#"fn main() { println(format(1.2, ".f")); }"#),
        (
            "other-width",
            r#"fn main() { println(format(1.2, "8.2f")); }"#,
        ),
        (
            "dynamic",
            r#"fn main() { let s = ".2f"; println(format(1.2, s)); }"#,
        ),
        ("large", r#"fn main() { println(format(1.2, ".999f")); }"#),
        ("wrong-arity", r#"fn main() { println(format(1.2)); }"#),
    ] {
        assert_refusal_without(
            tag,
            source,
            &[("E0100", "Kāra has no `format` function")],
            &["omit the trailing"],
        );
    }
}

#[test]
fn explicit_spelling_and_user_format_unchanged() {
    assert_unchanged(
        "precision-control",
        r#"fn main() { let x = 1.234567; println(f"{x:.5}"); let r#type = 1.2; println(f"{r#type:.2}"); }"#,
        Some("1.23457\n1.20\n"),
    );
    assert_unchanged(
        "user-format",
        r#"fn format(x: i64, spec: Str) -> i64 { x + spec.len() } fn main() { println(format(7, "a")); }"#,
        Some("8\n"),
    );
}
