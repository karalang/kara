//! B-2026-12-02-220: a bare `collect()` handed straight to a set's `insert` or
//! `contains` was inferred alone, so nothing named its target, and the MIR
//! builder refused it with "the method call `.collect` with no resolved
//! callee is not lowered yet". `Vec.push`, `VecDeque.push_back` and
//! `Map.insert` took the target from their slot. Kata 1850's differential
//! met it gathering each arrangement of some digits into a `Set[String]`.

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

fn run(tag: &str, src: &str) -> (std::process::Output, std::process::Output) {
    let path = std::env::temp_dir().join(format!("karac-k1850-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    (check, run)
}

#[test]
fn a_collect_into_a_set_insert_takes_the_element_type() {
    let (check, out) = run(
        "insert",
        "fn add(all: mut ref Set[String], d: Vec[char]) {
    all.insert(d.iter().collect());
}

fn main() {
    let mut all: Set[String] = Set.new();
    add(mut all, \"ab\".chars().collect());
    add(mut all, \"ba\".chars().collect());
    add(mut all, \"ab\".chars().collect());
    let mut sorted: SortedSet[String] = SortedSet.new();
    sorted.insert(\"ba\".chars().rev().collect());
    let mut rows: Set[Vec[char]] = Set.new();
    rows.insert(\"xy\".chars().collect());
    println(f\"{all.len()} {sorted.len()} {rows.len()}\");
}
",
    );
    assert!(check.status.success(), "{}", text(&check));
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "2 1 1\n");
}

#[test]
fn a_collect_into_a_set_contains_takes_the_element_type() {
    let (check, out) = run(
        "contains",
        "fn main() {
    let mut s: Set[String] = Set.new();
    s.insert(\"ab\".to_string());
    let d: Vec[char] = \"ab\".chars().collect();
    let e: Vec[char] = \"ba\".chars().collect();
    let mut t: SortedSet[String] = SortedSet.new();
    t.insert(\"ba\".to_string());
    println(f\"{s.contains(d.iter().collect())} {s.contains(e.iter().collect())} {t.contains(e.iter().collect())}\");
}
",
    );
    assert!(check.status.success(), "{}", text(&check));
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true false true\n");
}
