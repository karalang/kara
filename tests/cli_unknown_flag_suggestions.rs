//! An unknown long flag within did-you-mean distance of a known
//! one names it, on every subcommand; an unknown query kind does
//! the same. Far names keep the plain error.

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
fn a_mistyped_flag_names_the_candidate() {
    let (ok, out) = karac(&["check", "--outpu=json", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown flag '--outpu=json'; did you mean '--output'?"),
        "{out}"
    );
}

#[test]
fn a_mistyped_flag_on_a_subcommand_names_the_candidate() {
    let (ok, out) = karac(&["fmt", "--chek", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown flag '--chek'; did you mean '--check'? for `karac fmt`"),
        "{out}"
    );
}

#[test]
fn a_far_flag_keeps_the_plain_error() {
    let (ok, out) = karac(&["check", "--zebra", "nope.kara"]);
    assert!(!ok);
    assert!(out.contains("unknown flag '--zebra'"), "{out}");
    assert!(!out.contains("did you mean"), "{out}");
}

#[test]
fn a_mistyped_query_kind_names_the_candidate() {
    let (ok, out) = karac(&["query", "ownershp", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown query kind 'ownershp'; did you mean 'ownership'?"),
        "{out}"
    );
}
