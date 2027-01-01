//! B-2026-12-31-1: guide integer-to-character and integer-to-text intent
//! without turning a type mismatch into a silent semantic change.
mod mend_support;

use mend_support::{assert_refusal, assert_unchanged};

#[test]
fn integer_push_is_help_only() {
    for (tag, source) in [
        (
            "signed-digit",
            "fn main() { let mut out = String.new(); let d: i64 = 7; out.push(d); }",
        ),
        (
            "unsigned-digit",
            "fn main() { let mut out = String.new(); let d: u64 = 4294967297; out.push(d); }",
        ),
        (
            "negative-digit",
            "fn main() { let mut out = String.new(); let d = -1; out.push(d); }",
        ),
    ] {
        assert_refusal(
            tag,
            source,
            &[
                ("E0200", "known decimal digit (0..=9)"),
                ("E0200", "char.from_digit(d as u32, 10)"),
                ("E0200", "push_str(d.to_string())"),
            ],
        );
    }
}

#[test]
fn suggested_spellings_are_executable() {
    assert_unchanged(
        "digit-and-text-intents",
        "fn main() { let mut out = String.new(); let d = 7; if let Some(c) = char.from_digit(d as u32, 10) { out.push(c); } out.push_str((-12).to_string()); println(out); }",
        Some("7-12\n"),
    );
}

#[test]
fn unrelated_push_receivers_and_arguments_are_unchanged() {
    assert_unchanged(
        "user-defined-and-vector-push",
        "struct Bag { n: i64 } impl Bag { fn push(mut ref self, n: i64) { self.n += n; } } fn main() { let mut b = Bag { n: 1 }; b.push(2); let mut v = [4]; v.push(5); println(b.n); println(v); }",
        Some("3\n[4, 5]\n"),
    );
    assert_unchanged(
        "char-push",
        "fn append(out: mut ref String, c: ref char) { out.push(c); } fn main() { let mut out = String.new(); out.push('a'); let c = 'é'; append(mut out, c); println(out); }",
        Some("aé\n"),
    );
    assert_refusal(
        "wrapped-char",
        "fn main() { let mut out = String.new(); let c = Some('x'); out.push(c); }",
        &[("E0200", "unwrap it first")],
    );
    assert_refusal(
        "push-wrong-arity",
        "fn main() { let mut out = String.new(); out.push(1, 2); }",
        &[("E0202", "'push' expects 1 argument")],
    );
}
