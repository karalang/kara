//! B-2026-12-24-2 residual: an annotated empty list literal takes the
//! `VecDeque[T]` annotation (`let d: VecDeque[i64] = [];`) exactly as
//! the non-empty spelling does, instead of E0200 `Vec[<error>]`.
//! A genuinely mismatched element still refuses.

mod mend_support;

use mend_support::{assert_refusal, assert_unchanged};

#[test]
fn empty_literal_adopts_vecdeque_annotation() {
    assert_unchanged(
        "vecdeque-empty-i64",
        "fn main() { let mut d: VecDeque[i64] = []; d.push_back(1); d.push_front(0); println(d.pop_front()); println(d.pop_back()); println(d.pop_front()); }\n",
        Some("Some(0)\nSome(1)\nNone\n"),
    );
    // Narrow scalar element width comes from the annotation too.
    assert_unchanged(
        "vecdeque-empty-u8",
        "fn main() { let mut d: VecDeque[u8] = []; d.push_back(255); println(d.pop_front()); }\n",
        Some("Some(255)\n"),
    );
    // Non-scalar element (already worked via element pushdown; pinned
    // so the two halves stay consistent).
    assert_unchanged(
        "vecdeque-empty-string",
        "fn main() { let mut d: VecDeque[String] = []; d.push_back(\"a\".to_string()); println(d.pop_front()); }\n",
        Some("Some(a)\n"),
    );
    // Non-empty control unchanged.
    assert_unchanged(
        "vecdeque-nonempty-control",
        "fn main() { let mut d: VecDeque[i64] = [1, 2, 3]; println(d.pop_front()); println(d.pop_back()); }\n",
        Some("Some(1)\nSome(3)\n"),
    );
}

#[test]
fn mismatched_element_still_refuses() {
    assert_refusal(
        "vecdeque-string-into-i64",
        "fn main() { let d: VecDeque[i64] = [\"a\"]; println(d.len()); }\n",
        &[("E0200", "VecDeque[i64]")],
    );
}
