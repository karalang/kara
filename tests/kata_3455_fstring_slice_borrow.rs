//! B-2026-12-05-3: an f-string whose part is a range view kept the view's
//! borrow to the end of the scope, so `let cut = f"{three[1..3]}"; let
//! moved = three;` was refused E_SLICE_BORROW_CONFLICT though the f-string
//! formats a new `String`. Kata 3455's harness and bench write
//! `f"{s[a..b]}"`.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn write(name: &str, src: &str) -> String {
    let path = std::env::temp_dir().join(format!("karac-{name}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
fn formatting_a_range_view_ends_its_borrow() {
    let path = write(
        "kata-3455-fstring-slice",
        "fn main() {
    let three = \"abc\";
    let cut = f\"{three[1..3]}\";
    let moved = three;
    let v = [1, 2, 3].to_vec();
    let part = f\"{v[0..2]}\";
    let taken = v;
    println(f\"{cut} {moved} {part} {taken}\");
}
",
    );
    let run = karac(&["__mir-run", &path]);
    assert!(
        run.status.success(),
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "bc abc [1, 2] [1, 2, 3]\n"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn formatting_a_bound_view_keeps_its_borrow() {
    // The view itself is still live after the hole, so moving its source
    // stays refused: only a view created in the hole ends there.
    let path = write(
        "kata-3455-bound-view",
        "fn main() {
    let three = \"abc\";
    let view = three[1..3];
    let cut = f\"{view}\";
    let moved = three;
    println(f\"{cut} {moved} {view}\");
}
",
    );
    let check = karac(&["check", &path]);
    let out = String::from_utf8_lossy(&check.stdout).to_string()
        + &String::from_utf8_lossy(&check.stderr);
    assert!(!check.status.success(), "{out}");
    assert!(out.contains("cannot move `three`"), "{out}");
    let _ = std::fs::remove_file(&path);
}
