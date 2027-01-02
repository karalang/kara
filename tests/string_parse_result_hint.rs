//! B-2026-12-25-13: untargeted parse explains the two typed contexts
//! and Result-returning numeric parse, without an unsafe forced unwrap.
mod mend_support;
use mend_support::{assert_refusal, assert_unchanged};

#[test]
fn untyped_parse_names_target_and_result() {
    for (tag, source) in [
        ("bare", r#"fn main() { let s = "42"; println(s.parse()); }"#),
        (
            "owned",
            r#"fn main() { let s = "42".to_string(); let n = s.parse(); println(n); }"#,
        ),
        (
            "reference",
            r#"fn f(s: ref String) { println(s.parse()); } fn main() {}"#,
        ),
    ] {
        assert_refusal(
            tag,
            source,
            &[
                ("E0236", "Option[T]"),
                ("E0236", "Result[T, ParseError]"),
                ("E0236", "name the type"),
                ("E0236", "i64.parse(s)"),
                ("E0236", "returns a `Result`"),
            ],
        );
    }
}

#[test]
fn typed_and_explicit_parse_controls() {
    assert_unchanged(
        "parse-control",
        r#"fn main() { let a: Option[i64] = "42".parse(); println(a.unwrap()); let b: Result[i64, ParseError] = "7".parse(); println(b.unwrap()); println(i64.parse("9").unwrap()); println(i64.parse("no").is_err()); }"#,
        Some("42\n7\n9\ntrue\n"),
    );
    assert_unchanged(
        "parse-propagation",
        r#"fn f(s: ref String) -> Result[i64, ParseError] { let n = i64.parse(s)?; Ok(n) } fn main() { let s = "4".to_string(); println(f(s).unwrap()); }"#,
        Some("4\n"),
    );
}
