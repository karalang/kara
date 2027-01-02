//! B-2026-12-30-8: Python's `[0] * (n + 1)` repetition got an `extend`
//! hint (append, the wrong operation) instead of naming `Vec.filled`.
//! Help-only: no machine rewrite, since general multi-element repetition
//! and clone/count semantics are the author's call.

mod mend_support;

use mend_support::{assert_refusal_without, assert_unchanged};

#[test]
fn vec_times_count_names_filled_not_extend() {
    assert_refusal_without(
        "vec-repeat-single",
        "fn main() { let n = 3; let dp = [0] * (n + 1); println(dp); }\n",
        &[("E0208", "Vec.filled(n, value)")],
        &["a.extend(b)"],
    );
    // A bound Vec variable under `* count` is the same repetition shape.
    assert_refusal_without(
        "vec-repeat-bound",
        "fn main() { let xs = [1, 2]; let ys = xs * 3; println(ys); }\n",
        &[("E0208", "Vec.filled(n, value)")],
        &["a.extend(b)"],
    );
}

#[test]
fn other_repetition_shapes() {
    // Count on the left is the same Python shape.
    assert_refusal_without(
        "vec-repeat-count-left",
        "fn main() { let xs = [0]; let ys = 3 * xs; println(ys); }\n",
        &[("E0208", "Vec.filled(n, value)")],
        &["a.extend(b)"],
    );
    // Multi-element literal repetition: still filled guidance, no edit.
    assert_refusal_without(
        "vec-repeat-multi",
        "fn main() { let ys = [1, 2] * 3; println(ys); }\n",
        &[("E0208", "Vec.filled(n, value)")],
        &["a.extend(b)"],
    );
    // Vec * Vec is not repetition; no filled guidance.
    assert_refusal_without(
        "vec-times-vec",
        "fn main() { let a = [1]; let b = [2]; let c = a * b; println(c); }\n",
        &[("E0208", "")],
        &["Vec.filled"],
    );
}

#[test]
fn vec_plus_keeps_extend_hint_and_filled_control_runs() {
    // `Vec + Vec` is append-shaped, so the extend guidance stays.
    assert_refusal_without(
        "vec-plus-append",
        "fn main() { let a = [1]; let b = [2]; let c = a + b; println(c); }\n",
        &[("E0208", "a.extend(b)")],
        &["Vec.filled"],
    );
    assert_unchanged(
        "vec-filled-control",
        "fn main() { let n = 3; let dp = Vec.filled(n + 1, 0); println(dp); }\n",
        Some("[0, 0, 0, 0]\n"),
    );
}
