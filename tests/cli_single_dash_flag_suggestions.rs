//! CLI: a long flag typed with one dash (`-output=json`) errored
//! with no hint at the double-dash spelling it meant.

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
fn single_dash_long_flag_names_the_double_dash_spelling() {
    let (ok, out) = karac(&["check", "-output=json", "foo.kara"]);
    assert!(!ok, "out: {out}");
    assert!(
        out.contains("unknown flag '-output=json'; did you mean '--output'?"),
        "out: {out}"
    );
}

#[test]
fn single_dash_flag_on_doc_and_lint() {
    let (ok, out) = karac(&["doc", "-std"]);
    assert!(!ok, "out: {out}");
    assert!(out.contains("did you mean '--std'?"), "out: {out}");
    let (ok, out) = karac(&["lint", "-list"]);
    assert!(!ok, "out: {out}");
    assert!(out.contains("did you mean '--list'?"), "out: {out}");
}

#[test]
fn mistyped_lint_flag_names_the_candidate() {
    let (ok, out) = karac(&["lint", "--lst"]);
    assert!(!ok, "out: {out}");
    assert!(out.contains("did you mean '--list'?"), "out: {out}");
}

#[test]
fn single_dash_flag_the_subcommand_does_not_take_is_not_suggested() {
    let (ok, out) = karac(&["fmt", "-output=json"]);
    assert!(!ok, "out: {out}");
    assert!(!out.contains("did you mean"), "out: {out}");
}

#[test]
fn fmt_single_dash_check_names_the_double_dash_spelling() {
    let (ok, out) = karac(&["fmt", "-check"]);
    assert!(!ok, "out: {out}");
    assert!(out.contains("did you mean '--check'?"), "out: {out}");
}

#[test]
fn fmt_dash_prefixed_path_is_not_a_flag_typo() {
    // Only the unambiguous single-dash spellings of accepted flags
    // (-check/-write/-help) are typos; a dash-prefixed filename is a
    // path and formats successfully.
    let dir = std::env::temp_dir().join(format!("karac-fmt-dash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("-notes.kara"), "fn main() {\n    println(1);\n}\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["fmt", "--check", "-notes.kara"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "out: {text}");
    assert!(!text.contains("did you mean"), "out: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}
