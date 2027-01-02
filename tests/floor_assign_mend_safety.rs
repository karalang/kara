//! B-2026-12-25-4: Python `//=` must not be silently mended into
//! an expression statement followed by a comment.
mod mend_support;
use mend_support::{assert_refusal, assert_repair, assert_unchanged};

#[test]
fn floor_assignment_is_refused_not_noop() {
    for (tag, source) in [
        (
            "positive",
            "fn main(){let mut n=10; n //= 10\n println(n);}",
        ),
        (
            "negative",
            "fn main(){let mut n=-10; n //= 3\n println(n);}",
        ),
        (
            "index",
            "fn main(){let mut n=[10]; n[0] //= 10\n println(n[0]);}",
        ),
        ("tab", "fn main(){let mut n=10; n\t//= 10\n println(n);}"),
    ] {
        assert_refusal(
            tag,
            source,
            &[
                ("E0001", "floor-division assignment"),
                ("E0001", "truncating division differ"),
            ],
        );
    }
}

#[test]
fn comments_and_ordinary_semicolon_fix_unchanged() {
    assert_unchanged(
        "explicit-assignment",
        "fn main(){let mut n=10; n = n / 10; //= ordinary comment\n println(n);}",
        Some("1\n"),
    );
    assert_unchanged(
        "tail-comment",
        "fn f() -> i64 { 7 //= ordinary comment\n } fn main() { println(f()); }",
        Some("7\n"),
    );
    assert_repair(
        "missing-semicolon",
        "fn main(){let n=10; println(n)\n println(n);}",
        &[("E0001", "expected `;`")],
        "fn main(){let n=10; println(n);\n println(n);}",
        Some("10\n10\n"),
    );
}
