//! B-2026-12-30-6: Python `sep.join(String)` must not be rewritten to
//! Rust `path.join(sep, text)` (silently changes output); help-only
//! diagnostic naming the typed char collect. Vec arguments keep the
//! `items.join(sep)` repair, and a receiver of proven path provenance
//! (`env.temp_dir()`, a name bound to it, a `PathBuf` declaration)
//! keeps the Path join — see `path_mend_rows_2026_12_04`. Text behind
//! a `mut ref` is still text, and an unproven argument is never
//! swapped into the receiver.

mod mend_support;

use mend_support::{assert_refusal_without, assert_repair, assert_unchanged};

#[test]
fn separator_join_text_is_refused_without_path_rewrite() {
    assert_refusal_without(
        "sep-join-string",
        "fn main() { let out = \"ab\".to_string(); println(\",\".join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    assert_refusal_without(
        "sep-join-variable-sep",
        "fn main() { let sep = \",\".to_string(); let out = \"ab\".to_string(); println(sep.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    assert_refusal_without(
        "sep-join-ref-sep",
        "fn takes(sep: ref String, out: ref String) { println(sep.join(out)); } fn main() { }\n",
        &[("E0236", "Vec[char]")],
        &["Path::join"],
    );
    assert_refusal_without(
        "sep-join-empty-sep",
        "fn main() { let out = \"ab\".to_string(); println(\"\".join(out)); }\n",
        &[("E0236", "Vec[char]")],
        &["Path::join"],
    );
    // Text behind a `mut ref` is still text: no receiver swap.
    assert_refusal_without(
        "sep-join-mut-ref-text",
        "fn takes(sep: ref String, text: mut ref String) { println(sep.join(text)); } fn main() { }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    // An argument that is no proven collection is never swapped into
    // the receiver.
    assert_refusal_without(
        "sep-join-non-collection",
        "fn takes(sep: ref String, n: i64) { println(sep.join(n)); } fn main() { }\n",
        &[("E0236", "Python joins")],
        &["Path::join"],
    );
    // Path provenance does not survive storing a separator in the
    // name, nor a shadowing binding.
    assert_refusal_without(
        "sep-join-reassigned-path",
        "import std.path;\nfn main() { let mut p = path.join(\"a\", \"b\"); p = \",\".to_string(); let out = \"ab\".to_string(); println(p.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    assert_refusal_without(
        "sep-join-shadowed-path",
        "import std.path;\nfn main() { let sep = path.join(\"a\", \"b\"); let sep = \",\".to_string(); let out = \"ab\".to_string(); println(sep.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    // Provenance is not restored by an assignment in one branch: the
    // other arm may have stored the separator.
    assert_refusal_without(
        "sep-join-branch-reassigned-path",
        "import std.path;\nfn main() { let mut p = path.join(\"a\", \"b\"); if true { p = \",\".to_string(); } else { p = path.join(\"c\", \"d\"); } let out = \"ab\".to_string(); println(p.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    // A `mut` argument may store a separator in the proven name.
    assert_refusal_without(
        "sep-join-mut-arg-path",
        "import std.path;\nfn clobber(s: mut ref String) { s.clear(); s.push_str(\",\"); }\nfn main() { let mut p = path.join(\"a\", \"b\"); clobber(mut p); let out = \"ab\".to_string(); println(p.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    // Mutating the proven name itself ends its provenance.
    assert_refusal_without(
        "sep-join-cleared-path",
        "import std.path;\nfn main() { let mut p = path.join(\"a\", \"b\"); p.clear(); p.push_str(\",\"); let out = \"ab\".to_string(); println(p.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    // A local spelled `env` is not the std module.
    assert_refusal_without(
        "sep-join-local-env",
        "struct Fake { x: i64 }\nimpl Fake { fn temp_dir(ref self) -> String { \",\".to_string() } }\nfn main() { let env = Fake { x: 1 }; let out = \"ab\".to_string(); println(env.temp_dir().join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    // A mutable alias writes through another name: creating it ends
    // the proven name's provenance.
    assert_refusal_without(
        "sep-join-alias-path",
        "import std.path;\nfn main() { let mut p = path.join(\"a\", \"b\"); let r = mut ref p; r.clear(); r.push_str(\",\"); let out = \"ab\".to_string(); println(p.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
    // A closure capturing the proven name mutably ends it too.
    assert_refusal_without(
        "sep-join-closure-path",
        "import std.path;\nfn main() { let mut p = path.join(\"a\", \"b\"); let mut f = || { p.clear(); p.push_str(\",\"); }; f(); let out = \"ab\".to_string(); println(p.join(out)); }\n",
        &[("E0236", "collect the")],
        &["Path::join"],
    );
}

#[test]
fn vec_and_path_controls_unchanged() {
    // Python sep.join(Vec) still repairs to items.join(sep).
    assert_repair(
        "sep-join-vec",
        "fn main() { let items = [\"a\", \"b\"]; println(\",\".join(items)); }\n",
        &[("E0236", "Python joins")],
        "fn main() { let items = [\"a\", \"b\"]; println(items.join(\",\")); }\n",
        Some("a,b\n"),
    );
    // Typed char collect control runs.
    assert_unchanged(
        "chars-join-control",
        "fn main() { let out = \"ab\".to_string(); let chars: Vec[char] = out.chars().collect(); println(chars.join(\",\")); }\n",
        Some("a,b\n"),
    );
}
