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

#[test]
fn a_flag_the_subcommand_does_not_take_is_not_suggested() {
    // `--output` is a real flag, but `fmt` takes only --check/--write,
    // so suggesting it there would send the user to a second error.
    let (ok, out) = karac(&["fmt", "--outpu=json", "nope.kara"]);
    assert!(!ok);
    assert!(out.contains("unknown flag '--outpu=json'"), "{out}");
    assert!(!out.contains("did you mean"), "{out}");
}

#[test]
fn a_mistyped_command_names_the_candidate() {
    let (ok, out) = karac(&["chek"]);
    assert!(!ok);
    assert!(
        out.contains("unknown command 'chek'; did you mean 'check'?"),
        "{out}"
    );
}

#[test]
fn a_mistyped_output_mode_names_the_candidate() {
    let (ok, out) = karac(&["check", "--output=jsn", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown output mode 'jsn'; did you mean 'json'?"),
        "{out}"
    );
}

#[test]
fn a_mistyped_platform_names_the_candidate() {
    let (ok, out) = karac(&["check", "--platform=linx", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown platform 'linx'; did you mean 'linux'?"),
        "{out}"
    );
}

#[test]
fn a_recognized_error_flag_is_not_suggested() {
    // `--legacy` is recognized only to error (removed executor), so
    // suggesting it for a typo would send the user to a second error.
    let (ok, out) = karac(&["run", "--legac", "nope.kara"]);
    assert!(!ok);
    assert!(out.contains("unknown flag '--legac'"), "{out}");
    assert!(!out.contains("did you mean '--legacy'"), "{out}");
}

#[test]
fn a_mistyped_crate_type_names_the_candidate() {
    let (ok, out) = karac(&["build", "--crate-type=staticlb", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown --crate-type value 'staticlb'; did you mean 'staticlib'?"),
        "{out}"
    );
}
