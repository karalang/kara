//! B-2026-12-31-3: name a single-scalar char spelling, without choosing
//! the author's intent or editing a genuine comparison.
mod mend_support;
use mend_support::{assert_refusal, assert_refusal_without, assert_unchanged};

#[test]
fn one_scalar_string_has_char_help() {
    for (tag, source, hint) in [
        (
            "digit",
            r#"fn main() { let c = '7'; println(c == "7"); }"#,
            "'7'",
        ),
        (
            "reversed",
            r#"fn main() { let c = 'x'; println("x" != c); }"#,
            "'x'",
        ),
        (
            "ordered",
            r#"fn main() { let c = 'a'; println(c < "b"); }"#,
            "'b'",
        ),
        (
            "unicode",
            r#"fn main() { let c = 'é'; println(c == "é"); }"#,
            "char literal",
        ),
        (
            "emoji",
            r#"fn main() { let c = '🙂'; println(c == "🙂"); }"#,
            "char literal",
        ),
        (
            "ref",
            r#"fn f(c: ref char) { println(c == "x"); } fn main() {}"#,
            "'x'",
        ),
        (
            "quote",
            r#"fn main() { let c = 'a'; println(c == "'"); }"#,
            "char literal",
        ),
        (
            "slash",
            r#"fn main() { let c = 'a'; println(c == "\\"); }"#,
            "char literal",
        ),
        (
            "newline",
            r#"fn main() { let c = 'a'; println(c == "\n"); }"#,
            "char literal",
        ),
    ] {
        assert_refusal(tag, source, &[("E0208", "char literal"), ("E0208", hint)]);
    }
}

#[test]
fn only_literal_of_one_scalar_gets_hint() {
    for (tag, source) in [
        ("empty", r#"fn main() { println('a' == ""); }"#),
        ("many", r#"fn main() { println('a' == "ab"); }"#),
        ("combining", r#"fn main() { println('a' == "é"); }"#),
        (
            "variable",
            r#"fn main() { let s = "a"; println('a' == s); }"#,
        ),
        ("integer", r#"fn main() { println(1 == "a"); }"#),
    ] {
        assert_refusal_without(
            tag,
            source,
            &[("E0208", "cannot compare")],
            &["char literal"],
        );
    }
}

#[test]
fn explicit_chars_and_legal_user_comparison_stay_valid() {
    assert_unchanged(
        "chars",
        r#"fn main() { println('a' == 'a'); println('🙂' == '🙂'); println('\n' == '\n'); println('\\' == '\\'); println('\'' == '\''); println('\u{e9}' == 'é'); }"#,
        Some("true\ntrue\ntrue\ntrue\ntrue\ntrue\n"),
    );
    assert_unchanged("user-eq", "struct Meters { v: i64 } impl PartialEq[i64] for Meters { fn eq(self, o: ref i64) -> bool { self.v == *o } } fn main() { println(Meters { v: 3 } == 3); }", Some("true\n"));
}
