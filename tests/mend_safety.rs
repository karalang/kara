//! Pins Mend's safety contract for stable, finite repairs and refusals.
//! Open semantic bugs belong in their own fix PRs, not in ignored fixtures.

mod mend_support;

use mend_support::{
    assert_check_warning, assert_refusal, assert_refusal_without, assert_repair, assert_unchanged,
};

#[test]
fn parser_repair_keeps_trivia_and_literal_contents() {
    assert_repair(
        "logical-operators",
        "fn main() { let a = true; let b = false; if a /* keep && */ && !b || b { println(\"&&\"); } }\n",
        &[
            ("E0001", "the `&&` operator"),
            ("E0001", "the `!` operator"),
            ("E0001", "the `||` operator"),
        ],
        "fn main() { let a = true; let b = false; if a /* keep && */ and not b or b { println(\"&&\"); } }\n",
        Some("&&\n"),
    );
}

#[test]
fn integer_truthiness_repair_preserves_precedence() {
    assert_repair(
        "integer-as-bool",
        "fn main() {\n    let n = 3;\n    if n as bool {\n        println(1);\n    }\n    let z = 0;\n    let b = z as bool == false;\n    println(b);\n}\n",
        &[("E_INT_AS_BOOL", "bool")],
        "fn main() {\n    let n = 3;\n    if n != 0 {\n        println(1);\n    }\n    let z = 0;\n    let b = (z != 0) == false;\n    println(b);\n}\n",
        Some("1\ntrue\n"),
    );
}

#[test]
fn ordinary_binding_case_repair_keeps_the_binding() {
    // The ordinary binding case is distinct from an ambiguous unit-variant
    // pattern. Its case-normalization and use must keep working.
    assert_repair(
        "ordinary-binding-case",
        "fn main() { let None = 7; println(None); }\n",
        &[("E0127", "binding names must be Value-class")],
        "fn main() { let none = 7; println(none); }\n",
        Some("7\n"),
    );
}

#[test]
fn ill_typed_variant_match_is_refused_without_edits() {
    assert_refusal(
        "variant-over-scalar",
        "fn main() { let x = 7; match x { None => { println(\"missing\"); }, _ => {} } }\n",
        &[("E0273", "is an enum-variant pattern")],
    );
}

#[test]
fn impossible_tuple_index_and_wrong_method_arity_are_refused() {
    assert_refusal(
        "out-of-range-tuple-index",
        "fn main() { let e: (i64, i64) = (1, 2); println(e[99]); }\n",
        &[("E0275", "does not support indexing with []")],
    );
    assert_refusal(
        "wrong-method-arity",
        "fn main() { let v: Vec[i64] = [1, 2]; println(v.len(1)); }\n",
        &[("E0202", "Vec.len() takes no arguments")],
    );
}

#[test]
fn genuine_methods_and_indexing_are_unchanged() {
    assert_unchanged(
        "defined-method",
        "struct Bag { n: i64 }\nimpl Bag { fn append(mut ref self, n: i64) { self.n += n; } }\nfn main() { let mut b = Bag { n: 7 }; b.append(5); println(b.n); }\n",
        Some("12\n"),
    );
    assert_unchanged(
        "valid-index",
        "fn main() { let v: Vec[i64] = [4, 5]; let mut m: Map[i64, i64] = Map.new(); m.insert(1, 8); println(v[/* keep */1]); println(m[1]); }\n",
        Some("5\n8\n"),
    );
}

#[test]
fn valid_exhaustive_enum_pattern_still_warns() {
    assert_check_warning(
        "exhaustive-option-pattern",
        "fn main() { let o: Option[i64] = Some(1); if let Some(_) | None = o { println(1); } }\n",
        &[("irrefutable_let_pattern", "irrefutable `if let` pattern")],
        Some("1\n"),
    );
}

// This explicit LLVM-gated target is also discovered by
// scripts/dark-llvm-tests.py. The existing Codegen E2E target list must
// include --test mend_safety; the ordinary shards exercise the interpreter.
#[cfg(feature = "llvm")]
#[test]
fn native_boundary_constant_is_repaired_without_narrowing() {
    assert_repair(
        "native-i64-boundary",
        "fn main() { let m = i64::MAX; println(m - 9223372036854775806); }\n",
        &[("E0001", "Kāra writes a path with `.`")],
        "fn main() { let m = i64.MAX; println(m - 9223372036854775806); }\n",
        Some("1\n"),
    );
}

#[test]
fn python_bare_for_tuple_is_refused_but_parenthesized_patterns_work() {
    assert_refusal(
        "bare-for-tuple",
        "fn main() { for i, x in [(0, 9), (1, 10)] { println(f\"{i}:{x}\"); } }",
        &[("E0001", "unpacks a tuple inside parentheses")],
    );
    assert_unchanged(
        "parenthesized-for-tuple",
        "fn main() { for (i, x) in [(0, 9), (1, 10)] { println(f\"{i}:{x}\"); } }",
        Some("0:9\n1:10\n"),
    );
    assert_unchanged(
        "ordinary-for",
        "fn main() { for x in [1, 2] { println(x); } }",
        Some("1\n2\n"),
    );
}

#[test]
fn python_reverse_keyword_sort_is_help_only() {
    assert_refusal(
        "python-reverse-sort",
        "fn main() { let mut v = [3, 1, 2]; v.sort(reverse=True); }",
        &[("E0001", "v.sort_desc()")],
    );
    assert_refusal(
        "python-reverse-sorted",
        "fn main() { let v = [3, 1, 2]; println(sorted(v, reverse=true)); }",
        &[("E0001", "v.sorted_by")],
    );
    assert_unchanged(
        "canonical-descending-ascending",
        "fn main() { let mut v = [3, 1, 2]; println(v.sorted_by(|a, b| b.cmp(a))); v.sort_desc(); println(v); v.sort(); println(v); }",
        Some("[3, 2, 1]\n[3, 2, 1]\n[1, 2, 3]\n"),
    );
    assert_unchanged(
        "genuine-reverse-label",
        "fn sorted(n: i64, reverse: bool) -> i64 { if reverse { -n } else { n } }\nstruct Bag { n: i64 }\nimpl Bag { fn sort(ref self, reverse: bool) -> i64 { if reverse { -self.n } else { self.n } } }\nfn main() { let b = Bag { n: 7 }; println(sorted(3, reverse: true)); println(b.sort(reverse: false)); }",
        Some("-3\n7\n"),
    );
}

#[test]
fn python_empty_character_is_help_only() {
    assert_refusal(
        "empty-character",
        "fn main() { let t = ''; println(t); }",
        &[("E0001", "empty character literal")],
    );
    assert_refusal(
        "empty-character-join",
        "fn main() { let s = \"ab\".to_string(); println(''.join(s)); }",
        &[("E0001", "empty character literal")],
    );
    assert_unchanged(
        "valid-character-and-empty-join",
        "fn main() { println('''); println('é'); println('\\''); let letters: Vec[char] = ['a', 'b']; println(letters.join(\"\")); }",
        Some("'\né\n'\nab\n"),
    );
}

#[test]
fn python_sorted_key_lambda_is_help_only() {
    for (tag, source) in [
        (
            "key-lambda",
            r#"fn main() { let v = [1, 3, 2]; println(sorted(v, key=lambda x: -x)); }"#,
        ),
        (
            "key-lambda-nested",
            r#"fn main() { println(sorted([1, 3, 2], /* keep */ key=lambda x: (x, -x))); }"#,
        ),
    ] {
        assert_refusal(
            tag,
            source,
            &[("E0001", "precompute keys if evaluation order matters")],
        );
    }
    assert_unchanged(
        "canonical-key-comparator",
        "fn main() { let v = [1, 3, 2]; println(v.sorted_by(|a, b| b.cmp(a))); }",
        Some("[3, 2, 1]\n"),
    );
    assert_unchanged(
        "canonical-key-label",
        "fn sorted(n: i64, key: i64) -> i64 { n + key } fn main() { println(sorted(3, key: 4)); }",
        Some("7\n"),
    );
}

#[test]
fn value_postfix_increment_is_help_only() {
    for (tag, source) in [
        (
            "indexed-increment",
            "fn main() { let mut v = [1]; v[0]++; println(v[0]); }",
        ),
        (
            "value-increment",
            "fn main() { let mut x = 1; println(x++); }",
        ),
        (
            "value-decrement",
            "fn main() { let mut x = 1; println(x--); }",
        ),
    ] {
        assert_refusal(tag, source, &[("E0001", "in a separate statement")]);
    }
    assert_unchanged(
        "canonical-index-step-and-sub-negation",
        "fn main() { let mut v = [1]; v[0] += 1; println(v[0]); println(4--1); println(4 - -1); }",
        Some("2\n5\n5\n"),
    );
}

// B-2026-12-25-3. An iterator hop must not turn Python's value-count
// spelling into an invalid argument to the zero-arg Iterator.count.
#[test]
fn sequence_count_value_is_help_only() {
    for (tag, source) in [
        ("vec", "fn main(){let v=[1,2,2];println(v.count(2));}"),
        (
            "array",
            "fn main(){let v:Array[i64,3]=[1,2,2];println(v.count(2));}",
        ),
        (
            "slice",
            "fn main(){let v=[1,2,2];let s=v.as_slice();println(s.count(2));}",
        ),
        (
            "deque",
            "fn main(){let v:VecDeque[i64]=[1,2,2];println(v.count(2));}",
        ),
        ("temporary", "fn main(){println([1,2,2].count(2));}"),
        (
            "trivia",
            "fn main(){let v=[1,2,2];println(v.count( /* keep */ 2));}",
        ),
        (
            "effectful",
            "fn needle()->i64 {println(7);2} fn main(){let v=[1,2,2];println(v.count(needle()));}",
        ),
    ] {
        assert_refusal(
            tag,
            source,
            &[
                ("E0236", "count()` takes no arguments"),
                ("E0236", "bind the value once"),
                ("E0236", "filter(|item| item == value).count()"),
            ],
        );
    }
    assert_refusal_without(
        "count-two-args",
        "fn main(){let v=[1,2,2];println(v.count(1,2));}",
        &[("E0236", "count()` takes no arguments")],
        &["to count occurrences"],
    );
    // A genuinely missing iterator hop still repairs, with its original
    // arity and ownership choice. Valid text/user methods are unaffected.
    assert_repair(
        "count-no-args",
        "fn main(){let v=[1,2,2];println(v.count());}",
        &[("E0236", "`.iter()`")],
        "fn main(){let v=[1,2,2];println(v.iter().count());}",
        Some("3\n"),
    );
    assert_repair(
        "temporary-count-no-args",
        "fn main(){println([1,2,2].count());}",
        &[("E0236", "`.into_iter()`")],
        "fn main(){println([1,2,2].into_iter().count());}",
        Some("3\n"),
    );
    assert_unchanged(
        "sequence-count-filter-control",
        "fn main(){let v=[1,2,2];let value=2;println(v.iter().filter(|item|item==value).count());}",
        Some("2\n"),
    );
    assert_unchanged(
        "string-count-control",
        "fn main(){let v=\"aba\".to_string();println(v.count(\"a\"));}",
        Some("2\n"),
    );
    assert_unchanged(
        "user-count-control",
        "struct Own{a:i64} impl Own{fn count(ref self,n:i64)->i64{self.a+n}} fn main(){let v=Own{a:1};println(v.count(2));}",
        Some("3\n"),
    );
}

#[test]
fn deque_append_names_both_intentions_and_never_accepts_vec_fallback() {
    // Even the Vec argument used to check cleanly, only to fail LLVM
    // lowering; none of these are part of VecDeque's public surface.
    for (tag, source) in [
        ("scalar", "fn main(){let mut d:VecDeque[i64]=[];d.append(2);println(d.len());}"),
        ("vec", "fn main(){let mut d:VecDeque[i64]=[];d.append([1,2]);println(d.len());}"),
        ("deque", "fn main(){let mut d:VecDeque[i64]=[];let v:VecDeque[i64]=[1,2];d.append(v);println(d.len());}"),
        ("missing", "fn main(){let mut d:VecDeque[i64]=[];d.append();}"),
        ("extra", "fn main(){let mut d:VecDeque[i64]=[];d.append(1,2);}"),
        ("mut-ref", "fn f(d:mut ref VecDeque[i64]){d.append(2);} fn main(){}"),
    ] {
        assert_refusal_without(
            tag,
            source,
            &[
                ("E0236", "no method 'append' on type 'VecDeque'"),
                ("E0236", "push_back(value)"),
                ("E0236", "extend(items)"),
            ],
            &["Vec.append expects"],
        );
    }
    assert_unchanged(
        "deque-canonical-insertions",
        "fn main(){let mut d:VecDeque[i64]=[];d.push_back(2);d.extend([3,4]);println(d.pop_front());println(d.pop_front());println(d.pop_front());}",
        Some("Some(2)\nSome(3)\nSome(4)\n"),
    );
    assert_unchanged(
        "shadowed-deque-append",
        "#[allow(prelude_shadow)] struct VecDeque{value:i64} impl VecDeque{fn append(ref self,n:i64)->i64{self.value+n}} fn main(){let d=VecDeque{value:5};println(d.append(3));}",
        Some("8\n"),
    );
}
