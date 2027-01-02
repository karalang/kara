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
fn empty_literal_in_other_contexts() {
    // Return position takes the declared return type.
    assert_unchanged(
        "vecdeque-empty-return",
        "fn make() -> VecDeque[i64] { [] } fn main() { let mut d = make(); d.push_back(7); println(d.pop_front()); }\n",
        Some("Some(7)\n"),
    );
    // Nested annotation: element is itself a VecDeque.
    assert_unchanged(
        "vecdeque-empty-nested",
        "fn main() { let mut d: VecDeque[VecDeque[i64]] = []; let mut inner: VecDeque[i64] = []; inner.push_back(1); d.push_back(inner); println(d.len()); }\n",
        Some("1\n"),
    );
    // Reassignment to empty keeps the established type.
    assert_unchanged(
        "vecdeque-empty-reassign",
        "fn main() { let mut d: VecDeque[i64] = [1]; d = []; println(d.len()); }\n",
        Some("0\n"),
    );
}

#[test]
fn empty_literal_adopts_generic_vecdeque() {
    // Generic element: the annotation names a type parameter, so the
    // expectation is not concrete — an empty literal still takes it.
    assert_unchanged(
        "vecdeque-empty-generic",
        "fn make[T](x: own T) -> VecDeque[T] { let mut d: VecDeque[T] = []; d.push_back(x); d } fn main() { let mut d = make(7); println(d.pop_front()); let mut s = make(\"a\".to_string()); println(s.pop_front()); }\n",
        Some("Some(7)\nSome(a)\n"),
    );
    // Generic return position with no element ever pushed.
    assert_unchanged(
        "vecdeque-empty-generic-return",
        "fn make[T]() -> VecDeque[T] { [] } fn main() { let mut d: VecDeque[i64] = make(); d.push_back(7); println(d.pop_front()); }\n",
        Some("Some(7)\n"),
    );
    // Nested generic element and reassignment to empty.
    assert_unchanged(
        "vecdeque-empty-generic-nested",
        "fn make[T](x: own T) -> VecDeque[Vec[T]] { let mut d: VecDeque[Vec[T]] = []; d.push_back([x]); d = []; d } fn main() { let d = make(7); println(d.len()); }\n",
        Some("0\n"),
    );
}

#[test]
fn mismatched_element_still_refuses() {
    // A non-empty literal whose element itself errors must not be
    // silently adopted as empty.
    assert_refusal(
        "vecdeque-error-element",
        "fn main() { let d: VecDeque[i64] = [missing_name]; println(d.len()); }\n",
        &[("E0100", "missing_name")],
    );
    assert_refusal(
        "vecdeque-string-into-i64",
        "fn main() { let d: VecDeque[i64] = [\"a\"]; println(d.len()); }\n",
        &[("E0200", "VecDeque[i64]")],
    );
}
