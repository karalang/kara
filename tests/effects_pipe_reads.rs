//! A child's output pipe reads (`ChildStdout` / `ChildStderr` `read`,
//! `read_to_end`, `read_to_string`) suspend their task while they wait
//! (`docs/library/io.md` § Processes), as a socket's reads do
//! (B-2026-11-27-75), and receive on the pipe, rooted at it: a public caller
//! that declares nothing is asked for `receives(p) suspends` on the pipe it
//! was passed (B-2026-12-02-265).

use std::process::Command;

#[test]
fn undeclared_pipe_read_asks_for_suspends() {
    let dir = std::env::temp_dir().join(format!("karac-pipe-reads-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(
        &path,
        "pub fn slurp(out: ref ChildStdout) -> i64 {
             let mut s = String.new();
             match out.read_to_string(s) {
                 Ok(n) => n,
                 Err(_) => -1,
             }
         }
         fn main() {}",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "check must refuse: {err}");
    assert!(
        err.contains("Add: with receives(out) suspends to"),
        "expected `Add: with receives(out) suspends to` in: {err}"
    );
}

/// A `BufReader` over a child's stdout and a `BufWriter` over its stdin
/// suspend as the pipe's own calls do, not `reads(FileSystem) blocks` as a
/// buffer over a file (B-2026-11-27-76).
#[test]
fn buffered_pipe_calls_ask_for_suspends_not_a_file() {
    let dir = std::env::temp_dir().join(format!(
        "karac-buffered-pipe-effects-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(
        &path,
        "import std.io.{BufReader, BufWriter};
import std.process.{ChildStdin, ChildStdout};
pub fn first(out: own ChildStdout) -> String {
    let r = BufReader.new(out);
    let mut s = String.new();
    match r.read_line(mut s) {
        Ok(_) => s,
        Err(_) => String.new(),
    }
}
pub fn feed(inp: own ChildStdin) -> bool {
    let w = BufWriter.new(inp);
    w.write_all([1u8].as_slice()).is_ok()
}
fn main() {}
",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "check must refuse: {err}");
    for (f, pipe) in [("first", "receives(out)"), ("feed", "sends(inp)")] {
        assert!(
            err.contains(&format!(
                "public function '{f}' performs effects [{}, suspends] but has no effect declaration. Add: with {pipe} suspends to",
                pipe.replace("(out)", "(ChildPipe)").replace("(inp)", "(ChildPipe)")
            )),
            "{f}: {err}"
        );
    }
    assert!(!err.contains("FileSystem"), "{err}");
}
