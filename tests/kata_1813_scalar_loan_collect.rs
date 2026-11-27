//! B-2026-12-02-5: a `Vec[Str]` collected from a `map` whose closure writes a
//! counter, `(0..n).map(|_| words[next(mut seed) % 3]).collect()`, was
//! taken to hold the closure's `mut` borrow of `seed`, so the next
//! `next(mut seed)` was refused "cannot mutably borrow `seed` while `v`
//! still holds a borrow of it". A borrow of an `i64` reaches a result only
//! as a reference to an `i64` or inside a closure, and a `Vec[Str]` has
//! room for neither. Kata 1813's harness met it.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn run(tag: &str, src: &str) -> (std::process::Output, std::process::Output) {
    let path = std::env::temp_dir().join(format!("karac-k1813-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    (check, run)
}

const NEXT: &str = "fn next(seed: mut ref i64) -> i64 {
    *seed += 1;
    *seed
}
";

#[test]
fn a_collected_vec_of_views_holds_no_borrow_of_a_counter_the_closure_wrote() {
    let (check, run) = run(
        "seed",
        &format!(
            "{NEXT}
fn main() {{
    let words: Array[Str, 2] = [\"a\", \"b\"];
    let mut seed = 1;
    let v: Vec[Str] = (0..3).map(|_| words[next(mut seed) % 2]).collect();
    let k = next(mut seed);
    println(f\"{{v}} {{k}}\");
}}
"
        ),
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "[a, b, a] 5\n",
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn a_counter_the_closure_wrote_is_readable_after_the_collect() {
    let (check, run) = run(
        "count",
        "fn main() {
    let words: Array[Str, 2] = [\"a\", \"b\"];
    let mut count = 0;
    let v: Vec[Str] = (0..3).map(|i| {
        count += 1;
        words[i % 2]
    }).collect();
    count += 1;
    println(f\"{v} {count}\");
}
",
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "[a, b, a] 4\n",
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn an_adaptor_that_still_holds_the_closure_still_borrows_the_counter() {
    let (check, _) = run(
        "held",
        &format!(
            "{NEXT}
fn main() {{
    let mut seed = 1;
    let it = (0..3).map(|_| next(mut seed));
    let k = next(mut seed);
    let v: Vec[i64] = it.collect();
    println(f\"{{v}} {{k}}\");
}}
"
        ),
    );
    assert!(
        !check.status.success(),
        "the held adaptor's borrow was dropped"
    );
    let text = String::from_utf8_lossy(&check.stderr);
    assert!(text.contains("cannot mutably borrow `seed`"), "{text}");
}

#[test]
fn a_collected_vec_of_references_to_the_counter_keeps_its_borrow() {
    let (check, _) = run(
        "refs",
        "fn main() {
    let mut count = 0;
    let v: Vec[ref i64] = (0..2).map(|_| ref count).collect();
    count += 1;
    println(f\"{v}\");
}
",
    );
    assert!(
        !check.status.success(),
        "a Vec of references to `count` lost its borrow"
    );
}
