//! Batch 3 ledger fixes: B-2026-12-03-57 (literal arithmetic in a
//! tuple element takes its narrower slot), B-2026-12-02-210 (an index
//! nothing has typed yet is judged once a later use types it),
//! B-2026-12-04-46 (a collect in a nested `if` binds to the sibling
//! branch's `Vec[?T]`, which an outer join fixes), and
//! B-2026-12-04-42 (the fill-literal fix survives a store through an
//! `if` join reading the fill's own element).
use std::process::Command;

fn run(src: &str, cmd: &str) -> (bool, String) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("kara-b3-{}-{cmd}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(&path)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn checks_and_runs(src: &str, expected: &str) {
    let (ok, text) = run(src, "check");
    assert!(ok, "check failed: {text}");
    let (ok, text) = run(src, "__mir-run");
    assert!(ok, "run failed: {text}");
    assert_eq!(text.trim(), expected);
}

#[test]
fn literal_arithmetic_in_a_tuple_element_takes_its_slot() {
    checks_and_runs(
        "fn main() {\n    let t: Vec[(u8, i32)] = [(2 + 3, 1 << 4)];\n    println(f\"{t}\");\n}\n",
        "[(5, 16)]",
    );
}

#[test]
fn literal_arithmetic_out_of_its_slots_range_is_refused() {
    let (ok, text) = run(
        "fn main() { let t: Vec[(u8, i32)] = [(200 + 100, 1)]; println(f\"{t}\"); }\n",
        "check",
    );
    assert!(!ok && text.contains("out of range for 'u8'"), "{text}");
}

#[test]
fn an_index_typed_by_a_later_push_checks() {
    checks_and_runs(
        "fn main() {\n    let mut ans: Vec[i64] = Vec.filled(3, 0);\n    let mut stack = Vec.new();\n    for i in 0..3 {\n        if let Some(q) = stack.pop() {\n            ans[q] = i;\n        }\n        stack.push(i);\n    }\n    println(f\"{ans}\");\n}\n",
        "[1, 2, 0]",
    );
}

#[test]
fn an_index_typed_as_text_by_a_later_push_is_refused() {
    let (ok, text) = run(
        "fn main() {\n    let mut ans: Vec[i64] = Vec.filled(3, 0);\n    let mut stack = Vec.new();\n    if let Some(q) = stack.pop() { ans[q] = 1; }\n    stack.push(\"x\");\n    println(f\"{ans}\");\n}\n",
        "check",
    );
    assert!(
        !ok && text.contains("index must be an integer or range, found 'String'"),
        "{text}"
    );
}

#[test]
fn a_collect_in_a_nested_if_takes_the_outer_branches_type() {
    checks_and_runs(
        "fn other(s: Str) -> Vec[String] { let mut v: Vec[String] = Vec.new(); v.push(s.to_string()); v }\nfn main() { let line = \"a b\"; let a = line.len() > 1; let vals = if a { if line.len() == 0 { Vec.new() } else { line.split(\" \").map(|p| p.to_string()).collect() } } else { other(line) }; println(vals.len()); }\n",
        "2",
    );
}

#[test]
fn a_collect_nothing_types_still_says_so() {
    let (ok, text) = run(
        "fn main() { let line = \"a b\"; let vals = if line.len() == 0 { Vec.new() } else { line.split(\" \").map(|p| p.to_string()).collect() }; println(vals.len()); }\n",
        "check",
    );
    assert!(!ok && text.contains("E0238"), "{text}");
}

#[test]
fn the_fill_literal_fix_survives_an_if_join_store() {
    let (ok, text) = run(
        "fn main() {\n    let nums: Vec[i32] = [1, 2, 3].to_vec();\n    let mut dp = Vec.filled(3, 0);\n    let mut res = i32.MIN;\n    let i = 1;\n    dp[i] = nums[i] + if i > 0 { dp[0].max(0) } else { 0 };\n    res = res.max(dp[i]);\n    println(f\"{res}\");\n}\n",
        "check",
    );
    assert!(!ok && text.contains("write that literal `0i32`"), "{text}");
}
