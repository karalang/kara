//! B-2026-12-30-7: `s.sort()` on text names `sorted()` and draws no
//! ownership cascade. Help only: renaming to `sorted()` would drop the
//! result where a mutation was expected, so `karac fix` must refuse and
//! leave the bytes (and the `ref` parameter) untouched.

#[path = "mend_support/mod.rs"]
mod mend_support;

use mend_support::{assert_refusal_without, assert_unchanged};

#[test]
fn string_sort_names_sorted_without_ownership_cascade() {
    assert_refusal_without(
        "ref-string-sort",
        "fn f(s: ref String) {\n    s.sort();\n}\nfn main() {\n    let s = \"ba\";\n    f(s);\n}\n",
        &[(
            "E0236",
            "no method 'sort' on type 'String': text has no in-place sort; \
             `sorted` returns a new `String`",
        )],
        &["E0517", "mut ref"],
    );
    assert_refusal_without(
        "owned-string-sort-by",
        "fn main() {\n    let mut s = \"ba\".to_string();\n    s.sort_by(|a, b| a.cmp(b));\n    println(s);\n}\n",
        &[(
            "E0236",
            "no method 'sort_by' on type 'String': text has no in-place sort; \
             `sorted_by` returns a new `String`",
        )],
        &["E0517"],
    );
}

#[test]
fn sorted_and_vec_sort_are_unchanged() {
    assert_unchanged(
        "string-sorted-control",
        "fn f(s: ref String) -> String {\n    s.sorted()\n}\nfn main() {\n    println(f(\"ba\"));\n}\n",
        Some("ab\n"),
    );
    assert_unchanged(
        "vec-sort-control",
        "fn main() {\n    let mut v = [3, 1, 2];\n    v.sort();\n    println(v);\n}\n",
        Some("[1, 2, 3]\n"),
    );
}
