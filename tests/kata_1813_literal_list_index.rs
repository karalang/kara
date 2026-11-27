//! B-2026-12-02-6: an element of an unannotated `let words = ["a", "b", "A"];`
//! is a `String`, as nothing at the `let` names `Str`, so `words[i]` put in
//! a `Str` slot, or gathered into a `Vec[Str]` by `collect`, is refused.
//! The refusals offered `.as_str()` and `.clone()` at the element, which
//! `karac fix` wrote as `words[i].clone().as_str()`, and left the `collect`
//! refused with no fix. Kata 1813's harness met it. The fix is the
//! annotation `words: Vec[Str]`, and the other fixes at an index of
//! `words` wait for the check after it.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout)
}

const SLOT: &str = "fn main() {
    println(\"start\");
    // a comment above the `let`, which the fixes waiting on it read past
    let words = [\"a\", \"b\", \"A\"];
    let mut short: Vec[Str] = Vec.new();
    short.push(\"x\");
    short[0] = words[2];
    let long: Vec[Str] = (0..3).map(|i| words[i]).collect();
    println(f\"{short} {long}\");
}
";

#[test]
fn a_literal_list_indexed_into_a_str_slot_is_annotated_by_the_fix() {
    let path = std::env::temp_dir().join(format!("karac-k1813b-slot-{}.kara", std::process::id()));
    std::fs::write(&path, SLOT).unwrap();
    let file = path.to_str().unwrap();
    let check = text(&karac(&["check", file]));
    assert!(
        check.contains("the fix annotates it `words: Vec[Str]`, which makes them `Str`"),
        "{check}"
    );
    let fix = karac(&["fix", file]);
    let fixed = std::fs::read_to_string(&path).unwrap();
    let recheck = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(fix.status.success(), "{}\n{fixed}", text(&fix));
    assert!(
        fixed.contains("let words: Vec[Str] = [\"a\", \"b\", \"A\"];"),
        "{fixed}"
    );
    assert!(
        !fixed.contains(".clone()") && !fixed.contains(".as_str()"),
        "{fixed}"
    );
    assert!(recheck.status.success(), "{}", text(&recheck));
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "start\n[A] [a, b, A]\n",
        "{}",
        text(&run)
    );
}

#[test]
fn a_literal_list_gathered_into_a_vec_of_views_is_annotated_too() {
    let path =
        std::env::temp_dir().join(format!("karac-k1813b-collect-{}.kara", std::process::id()));
    std::fs::write(
        &path,
        "fn main() {
    let words = [\"a\", \"b\"];
    let v: Vec[Str] = (0..4).map(|i| words[i % 2]).collect();
    println(f\"{v}\");
}
",
    )
    .unwrap();
    let file = path.to_str().unwrap();
    let check = text(&karac(&["check", file]));
    let fix = karac(&["fix", file]);
    let fixed = std::fs::read_to_string(&path).unwrap();
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(
        check.contains("FromIterator[String]` is not satisfied"),
        "{check}"
    );
    assert!(
        check.contains("the fix annotates it `words: Vec[Str]`"),
        "{check}"
    );
    assert!(fix.status.success(), "{}\n{fixed}", text(&fix));
    assert!(
        fixed.contains("let words: Vec[Str] = [\"a\", \"b\"];"),
        "{fixed}"
    );
    assert!(!fixed.contains(".clone()"), "{fixed}");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "[a, b, a, b]\n",
        "{}",
        text(&run)
    );
}

#[test]
fn a_list_annotated_with_strings_is_not_offered_the_annotation() {
    let path =
        std::env::temp_dir().join(format!("karac-k1813b-control-{}.kara", std::process::id()));
    std::fs::write(
        &path,
        "fn main() {
    let words: Array[String, 2] = [\"a\", \"b\"];
    let w: Str = words[1];
    println(f\"{w}\");
}
",
    )
    .unwrap();
    let check = karac(&["check", path.to_str().unwrap()]);
    let _ = std::fs::remove_file(&path);
    let out = text(&check);
    assert!(!check.status.success(), "{out}");
    assert!(!out.contains("the fix annotates it"), "{out}");
}
