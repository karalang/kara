//! REPL: a mistyped meta-command (`:hlep`) named no candidate.

use std::io::Write;
use std::process::{Command, Stdio};

fn repl(input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("repl")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("karac repl");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write");
    let out = child.wait_with_output().expect("wait");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn mistyped_meta_command_names_the_candidate() {
    let out = repl(":hlep\n:quit\n");
    assert!(
        out.contains("unknown meta-command ':hlep'; did you mean ':help'?"),
        "out: {out}"
    );
}

#[test]
fn far_meta_command_errors_plainly() {
    let out = repl(":zqxwv\n:quit\n");
    assert!(out.contains("unknown meta-command ':zqxwv'"), "out: {out}");
    assert!(!out.contains("did you mean"), "out: {out}");
}
