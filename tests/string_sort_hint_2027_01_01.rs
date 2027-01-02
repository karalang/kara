//! B-2026-12-30-7: `s.sort()` on text names `sorted()` and draws no
//! ownership cascade. Help only: renaming to `sorted()` would drop the
//! result where a mutation was expected, so `karac fix` must refuse and
//! leave the bytes (and the `ref` parameter) untouched.

#[path = "mend_support/mod.rs"]
mod mend_support;

use mend_support::{assert_refusal_without, assert_repair, assert_unchanged};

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
    // A bare text literal receiver (`Str` internally, displayed as
    // `String`) gets the same help and no ownership diagnostic.
    assert_refusal_without(
        "str-literal-sort",
        "fn main() {\n    \"ba\".sort();\n}\n",
        &[(
            "E0236",
            "no method 'sort' on type 'String': text has no in-place sort; \
             `sorted` returns a new `String`",
        )],
        &["E0517", "mut ref"],
    );
    // `sort_by` through a `ref String` parameter: same help, and the
    // unresolved call is not a write through the borrow.
    assert_refusal_without(
        "ref-string-sort-by",
        "fn f(s: ref String) {\n    s.sort_by(|a, b| a.cmp(b));\n}\nfn main() {\n    f(\"ba\");\n}\n",
        &[(
            "E0236",
            "no method 'sort_by' on type 'String': text has no in-place sort; \
             `sorted_by` returns a new `String`",
        )],
        &["E0517", "mut ref"],
    );
    // Wrong arity still gets the help-only twin diagnostic: falling
    // through to the generic did-you-mean rename would let Mend rewrite
    // `sort_by()` to the still-invalid `sorted_by()`.
    assert_refusal_without(
        "string-sort-wrong-arity",
        "fn f(s: ref String) {\n    s.sort(1);\n}\nfn main() {\n    f(\"ba\");\n}\n",
        &[(
            "E0236",
            "no method 'sort' on type 'String': text has no in-place sort; \
             `sorted` returns a new `String`",
        )],
        &["E0517", "mut ref"],
    );
    assert_refusal_without(
        "string-sort-by-wrong-arity",
        "fn f(s: ref String) {\n    s.sort_by();\n}\nfn main() {\n    f(\"ba\");\n}\n",
        &[(
            "E0236",
            "no method 'sort_by' on type 'String': text has no in-place sort; \
             `sorted_by` returns a new `String`",
        )],
        &["E0517", "mut ref"],
    );
}

#[test]
fn sorted_and_vec_sort_are_unchanged() {
    assert_unchanged(
        "string-sorted-control",
        "fn f(s: ref String) -> String {\n    s.sorted()\n}\nfn main() {\n    println(f(\"ba\"));\n}\n",
        Some("ab\n"),
    );
    // Positive `sorted_by` oracle: stable, case-folded order, and the
    // receiver is unchanged afterwards.
    assert_unchanged(
        "string-sorted-by-control",
        "fn main() {\n    let s = \"bBaA\";\n    println(s.sorted_by(|a, b| a.to_ascii_lowercase().cmp(b.to_ascii_lowercase())));\n    println(s);\n}\n",
        Some("aAbB\nbBaA\n"),
    );
    // A genuine user-defined `sort` that mutates its receiver is not
    // text and must keep working untouched.
    assert_unchanged(
        "user-sort-mutating-control",
        "struct Bag { xs: Vec[i64] }\nimpl Bag { fn sort(mut ref self) { self.xs.sort(); } }\nfn main() { let mut b = Bag { xs: [3, 1, 2] }; b.sort(); println(b.xs); }\n",
        Some("[1, 2, 3]\n"),
    );
    // Same-type extension: an inherent `impl String` is prohibited by
    // coherence (E0240), so no user program can add an inherent
    // `String.sort` that this diagnostic could shadow.
    assert_refusal_without(
        "inherent-string-sort-prohibited",
        "impl String {\n    fn sort(mut ref self) {\n        let sorted = self.sorted();\n        self.clear();\n        self.push_str(sorted);\n    }\n}\nfn main() {\n    let mut s = \"ba\".to_string();\n    s.sort();\n    println(s);\n}\n",
        &[(
            "E0240",
            "inherent impl on `String`, a type this program does not declare",
        )],
        &["E0236", "text has no in-place sort"],
    );
    // The legal extension route the E0240 help names — a trait
    // implemented for `String` — resolves as a genuine mutating
    // method: it runs untouched on a `mut` receiver...
    assert_unchanged(
        "trait-string-sort-control",
        "trait Sortable {\n    fn sort(mut ref self);\n}\nimpl Sortable for String {\n    fn sort(mut ref self) {\n        let sorted = self.sorted();\n        self.clear();\n        self.push_str(sorted);\n    }\n}\nfn main() {\n    let mut s = \"ba\".to_string();\n    s.sort();\n    println(s);\n}\n",
        Some("ab\n"),
    );
    // ...and a read-only `ref String` caller is refused as a receiver
    // write (E0517, not the no-method help), with Mend's ownership
    // repair applying because the method genuinely mutates.
    assert_repair(
        "trait-string-sort-ref-caller",
        "trait Sortable {\n    fn sort(mut ref self);\n}\nimpl Sortable for String {\n    fn sort(mut ref self) {\n        let sorted = self.sorted();\n        self.clear();\n        self.push_str(sorted);\n    }\n}\nfn f(s: ref String) {\n    s.sort();\n}\nfn main() {\n    f(\"ba\");\n}\n",
        &[(
            "E0517",
            "`s` is a `ref` parameter, so `s.sort` (a method that writes its receiver) cannot modify it",
        )],
        "trait Sortable {\n    fn sort(mut ref self);\n}\nimpl Sortable for String {\n    fn sort(mut ref self) {\n        let sorted = self.sorted();\n        self.clear();\n        self.push_str(sorted);\n    }\n}\nfn f(s: mut ref String) {\n    s.sort();\n}\nfn main() {\n    f(mut \"ba\");\n}\n",
        Some(""),
    );
    assert_unchanged(
        "vec-sort-control",
        "fn main() {\n    let mut v = [3, 1, 2];\n    v.sort();\n    println(v);\n}\n",
        Some("[1, 2, 3]\n"),
    );
}
