//! B-2026-12-30-6: Python `sep.join(String)` must not be rewritten to
//! Rust `path.join(sep, text)` (silently changes output); help-only
//! diagnostic naming the typed char collect. Vec arguments keep the
//! `items.join(sep)` repair, and path variables keep Path guidance.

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
