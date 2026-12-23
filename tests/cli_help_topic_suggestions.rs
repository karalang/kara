//! CLI: `karac help <topic>` silently printed the general help for
//! any topic, typo included. A known command now prints its scoped
//! help, and an unknown topic errors naming the likely command.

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
fn help_with_a_known_topic_prints_scoped_help() {
    let (ok, out) = karac(&["help", "check"]);
    assert!(ok, "out: {out}");
    assert!(out.contains("karac check - Type-check"), "out: {out}");
    assert!(!out.contains("COMMANDS:"), "out: {out}");
}

#[test]
fn help_with_a_mistyped_topic_names_the_candidate() {
    let (ok, out) = karac(&["help", "chek"]);
    assert!(!ok, "out: {out}");
    assert!(
        out.contains("unknown help topic 'chek'; did you mean 'check'?"),
        "out: {out}"
    );
}

#[test]
fn help_with_a_far_topic_errors_plainly() {
    let (ok, out) = karac(&["help", "zqxwv"]);
    assert!(!ok, "out: {out}");
    assert!(out.contains("unknown help topic 'zqxwv'"), "out: {out}");
    assert!(!out.contains("did you mean"), "out: {out}");
}

#[test]
fn bare_help_still_prints_general_help() {
    let (ok, out) = karac(&["help"]);
    assert!(ok, "out: {out}");
    assert!(out.contains("COMMANDS:"), "out: {out}");
}

#[test]
fn help_doc_and_lint_print_scoped_help() {
    for (topic, heading) in [
        ("doc", "karac doc -"),
        ("lint", "karac lint -"),
        ("help", "karac help -"),
        ("version", "karac version -"),
    ] {
        let (ok, out) = karac(&["help", topic]);
        assert!(ok, "out: {out}");
        assert!(out.contains(heading), "out: {out}");
        assert!(!out.contains("COMMANDS:"), "out: {out}");
    }
}
