//! An unknown `karac explain` name within did-you-mean distance of
//! a concept, concept id, lint, or diagnostic class names that
//! page; a far name keeps the plain error listing the set.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn a_mistyped_concept_names_the_candidate() {
    let (ok, out) = karac(&["explain", "closure"]);
    assert!(!ok);
    assert!(
        out.contains("unknown concept 'closure'; did you mean 'closures'?"),
        "{out}"
    );
}

#[test]
fn a_mistyped_lint_name_names_the_candidate() {
    let (ok, out) = karac(&["explain", "redundant_clon"]);
    assert!(!ok);
    assert!(
        out.contains("unknown concept 'redundant_clon'; did you mean 'redundant_clone'?"),
        "{out}"
    );
}

#[test]
fn a_mistyped_class_names_the_candidate() {
    let (ok, out) = karac(&["explain", "--class=TYPE_MISMACH"]);
    assert!(!ok);
    assert!(
        out.contains("unknown diagnostic class 'TYPE_MISMACH'; did you mean 'TYPE_MISMATCH'?"),
        "{out}"
    );
}

#[test]
fn a_far_concept_keeps_the_plain_error() {
    let (ok, out) = karac(&["explain", "zebra"]);
    assert!(!ok);
    assert!(out.contains("unknown concept 'zebra'."), "{out}");
    assert!(!out.contains("did you mean"), "{out}");
}
