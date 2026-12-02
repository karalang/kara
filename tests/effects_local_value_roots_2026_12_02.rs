//! Effects on a function's own channels and child pipes are not its
//! effects (design.md § Value-rooted resources): a public function that
//! spawns a child and reads its stdout declares `sends(ProcessTable)
//! suspends`, and one that makes a channel and uses it declares
//! `suspends`. An effect on a pipe or channel it was passed is rooted at
//! the parameter, and the advice writes it there (`receives(p)`).

use std::process::Command;

/// `karac check` on `src`: whether it passed, and what it printed.
fn check(name: &str, src: &str) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!(
        "karac-local-value-roots-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn local_child_pipe_is_not_the_functions_effect() {
    let (ok, out) = check(
        "pipe",
        "import std.process.{Command, Stdio};
pub fn local_read() -> String with sends(ProcessTable) suspends {
    let child = Command.new(\"echo\").arg(\"hi\").stdout(Stdio.piped()).spawn().unwrap();
    let mut s = String.new();
    child.stdout().unwrap().read_to_string(mut s).unwrap();
    child.wait().unwrap();
    s
}
fn main() { print(local_read()); }
",
    );
    assert!(ok, "a pipe of its own child needs no pipe effect: {out}");
}

#[test]
fn local_buffered_pipe_is_not_the_functions_effect() {
    let (ok, out) = check(
        "bufpipe",
        "import std.io.BufReader;
import std.process.{Command, Stdio};
pub fn first_line() -> String with sends(ProcessTable) suspends {
    let child = Command.new(\"echo\").arg(\"hi\").stdout(Stdio.piped()).spawn().unwrap();
    let r = BufReader.new(child.stdout().unwrap());
    let mut s = String.new();
    r.read_line(mut s).unwrap();
    child.wait().unwrap();
    s
}
fn main() { print(first_line()); }
",
    );
    assert!(
        ok,
        "a buffer over its own child's pipe needs no pipe effect: {out}"
    );
}

#[test]
fn parameter_pipe_is_declared_on_the_parameter() {
    let (ok, out) = check(
        "param-pipe",
        "import std.process.ChildStdout;
pub fn slurp(p: ref ChildStdout) -> String with receives(p) suspends {
    let mut s = String.new();
    p.read_to_string(mut s).unwrap();
    s
}
pub fn bare(p: ref ChildStdout) -> String {
    let mut s = String.new();
    p.read_to_string(mut s).unwrap();
    s
}
fn main() {}
",
    );
    assert!(!ok, "`bare` declares nothing: {out}");
    assert!(
        out.contains("Add: with receives(p) suspends to"),
        "the advice roots the pipe at `p`: {out}"
    );
    assert!(!out.contains("'slurp'"), "`receives(p)` declares it: {out}");
}

#[test]
fn local_channel_through_a_helper_is_not_the_functions_effect() {
    let (ok, out) = check(
        "chan",
        "import std.sync.{Receiver, Sender};
fn produce(tx: ref Sender[i64], n: i64) {
    for i in 0..n { tx.send(i).unwrap(); }
}
pub fn total() -> i64 with suspends {
    let (tx, rx): (Sender[i64], Receiver[i64]) = channel(8);
    produce(tx, 3);
    let mut t = 0;
    for _ in 0..3 { t += rx.recv().unwrap(); }
    t
}
fn main() { println(f\"{total()}\"); }
",
    );
    assert!(ok, "its own channel is not its effect: {out}");
}

#[test]
fn parameter_channel_through_a_helper_is_rooted_at_the_parameter() {
    let (ok, out) = check(
        "param-chan",
        "import std.sync.Sender;
fn produce(tx: ref Sender[i64]) { tx.send(1).unwrap(); }
pub fn declared(tx: ref Sender[i64]) with sends(tx) suspends { produce(tx); }
pub fn bare(out: ref Sender[i64]) with suspends { produce(out); }
fn main() {}
",
    );
    assert!(!ok, "`bare` sends on its parameter: {out}");
    assert!(
        out.contains("public function 'bare' performs sends(Channel)"),
        "{out}"
    );
    assert!(!out.contains("'declared'"), "{out}");
}

/// A handle a parameter passes is still the parameter's after it is stored
/// in a local: the function's own value only holds it.
#[test]
fn parameter_channel_stored_in_a_local_is_still_charged() {
    let (ok, out) = check(
        "stored",
        "import std.sync.Sender;
pub fn relay(tx: ref Sender[i64]) with suspends {
    let mut ends: Vec[Sender[i64]] = Vec.new();
    ends.push(tx.clone());
    ends[0].send(1).unwrap();
}
fn main() {}
",
    );
    assert!(!ok, "{out}");
    assert!(out.contains("performs sends(Channel)"), "{out}");
}

/// A function type's clause names some pipe as `ChildPipe`, a prelude
/// resource, since its parameters have no names.
#[test]
fn function_type_clause_names_child_pipe() {
    let (ok, out) = check(
        "fn-type",
        "import std.process.{Command, Stdio, ChildStdout};
pub struct Reader {
    pub f: Fn(ref ChildStdout) -> String with receives(ChildPipe) suspends,
}
pub fn run(r: ref Reader) -> String with sends(ProcessTable) receives(ChildPipe) suspends {
    let child = Command.new(\"echo\").stdout(Stdio.piped()).spawn().unwrap();
    let s = (r.f)(child.stdout().unwrap());
    child.wait().unwrap();
    s
}
fn main() {
    let r = Reader { f: |p| { let mut s = String.new(); p.read_to_string(mut s).unwrap(); s } };
    print(run(r));
}
",
    );
    assert!(ok, "{out}");
}
