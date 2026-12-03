//! B-2026-12-03-78: an `if` whose one branch is an item of a fixed
//! array of unsuffixed literals (`f` in `[0; 26].iter().map(|f| ..)`, a
//! `ref` to a literal's type nothing had fixed yet) and whose other is an
//! `i64` was refused E0212 ("expected 'ref i64', found 'i64'") where no
//! expected type reached it, though a `ref` to a number and the number
//! join at the number (core-semantics §5.10). Over a `Vec[i64]`, with the
//! branches swapped, or with `let s: i64 = ..` it passed. Kata 3085.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

#[test]
fn kata_3085_an_item_of_a_literal_array_joins_an_i64_branch() {
    let src = "fn deletions(word: ref String, k: i64) -> i64 {
    let mut counts = [0; 26];
    for b in word.bytes() {
        counts[b - b'a'] += 1;
    }
    let top = counts.iter().max().unwrap();
    (1..top + 1)
        .map(|t| counts.iter().map(|f| if f < t { f } else if f > t + k { f - t - k } else { 0 }).sum())
        .min()
        .unwrap_or(0)
}

fn main() {
    println(f\"{deletions(\"aabcaba\", 0)} {deletions(\"dabdcbdcdcd\", 2)} {deletions(\"aaabaaa\", 2)}\");
}
";
    let path = std::env::temp_dir().join(format!(
        "karac-kata-3085-ref-join-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "3 2 1\n");
}
