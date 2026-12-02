//! Kata 2536 (Increment Submatrices by One).
//!
//! A `Vec.new()` filled with list literals and returned where a
//! `Vec[Array[i64, 4]]` is wanted: each literal is a `Vec` because nothing
//! asked for an `Array` where it was pushed (design.md § Collection
//! literals). The refusal was a bare mismatch at the return; it now names
//! the binding and its fix declares the binding's type, after which each
//! pushed literal builds an `Array` (B-2026-12-02-8).
//!
//! Rust's `scan` closure that reads its lent state through a method call,
//! `|acc, row| { *acc = acc.iter().zip(..).collect(); Some(acc.clone()) }`:
//! the receiver was counted as a bare use of the state, so the Rust-scan
//! diagnostic and its rewrite were withheld and four unrelated errors
//! showed instead (B-2026-12-02-9).
//!
//! A `match` or `if` of list literals pushed into a `Vec[Array[i64, 2]]`
//! was refused: the push argument passed its slot to a bare literal only,
//! not into branches (B-2026-12-02-10).

use std::path::PathBuf;
use std::process::Command;

fn program(name: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-k2536-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &PathBuf) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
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

const PUSHED: &str = "fn make(n: i64) -> Vec[Array[i64, 4]] {
    let mut queries = Vec.new();
    for i in 0..n {
        queries.push([i, i + 1, i + 2, i + 3]);
    }
    queries
}

fn main() {
    let q = make(3);
    println(f\"{q.len()} {q[2][3]}\");
}
";

#[test]
fn a_vec_of_list_literals_returned_as_arrays_gets_its_annotation() {
    let f = program("pushed", PUSHED);
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "check accepted it: {out}");
    assert!(
        out.contains("declare it `queries: Vec[Array[i64, 4]]`"),
        "{out}"
    );
    let (ok, out) = karac(&["fix"], &f);
    assert!(ok, "{out}");
    let fixed = std::fs::read_to_string(&f).unwrap();
    assert!(
        fixed.contains("let mut queries: Vec[Array[i64, 4]] = Vec.new();"),
        "{fixed}"
    );
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{out}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, "3 5\n");
}

#[test]
fn a_vec_that_really_holds_vecs_gets_no_annotation_fix() {
    let f = program(
        "real-vec",
        "fn make() -> Vec[Array[i64, 2]] {
    let row = [1, 2].to_vec();
    let rows = [row];
    rows
}

fn main() {
    println(make().len());
}
",
    );
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "check accepted it: {out}");
    // The binding is annotatable, so the fix is offered; it moves the
    // refusal to the list, where the `Vec` value is.
    let (_, out) = karac(&["fix"], &f);
    let (ok, again) = karac(&["check"], &f);
    assert!(!ok, "{out}\n{again}");
}

const SCAN: &str = "fn main() {
    let rows = [[1, 2, 3].to_vec(), [4, 5, 6].to_vec(), [7, 8, 9].to_vec()];
    let sums: Vec[Vec[i64]] = rows.iter().scan(Vec.filled(3, 0), |acc, row| {
        *acc = acc.iter().zip(row.iter()).map(|(a, b)| a + b).collect();
        Some(acc.clone())
    }).collect();
    println(f\"{sums[2][0]} {sums[2][2]} {sums.len()}\");
}
";

#[test]
fn a_rust_scan_that_calls_methods_on_its_state_gets_the_rewrite() {
    let f = program("scan", SCAN);
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "check accepted it: {out}");
    assert!(
        out.contains("this closure writes the state `acc` through `*acc`"),
        "{out}"
    );
    let (ok, out) = karac(&["fix"], &f);
    assert!(ok, "{out}");
    let fixed = std::fs::read_to_string(&f).unwrap();
    assert!(fixed.contains("let acc"), "{fixed}");
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{out}\n{fixed}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, "12 18 3\n");
}

#[test]
fn a_rust_scan_that_pushes_onto_its_state_keeps_no_rewrite() {
    let f = program(
        "scan-push",
        "fn main() {
    let xs = [1, 2, 3];
    let seen: Vec[i64] = xs.iter().scan(Vec.new(), |acc, x| {
        acc.push(x);
        Some(acc.len())
    }).collect();
    println(seen.len());
}
",
    );
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "check accepted it: {out}");
    assert!(!out.contains("bind each new state with `let acc"), "{out}");
}

const BRANCHES: &str = "fn take(a: Array[i64, 2]) -> i64 {
    a[0] + a[1]
}

fn main() {
    let mut qs: Vec[Array[i64, 2]] = Vec.new();
    for t in 0..5 {
        qs.push(match t % 3 {
            0 => [t, 0],
            1 => [0, t],
            _ => [t, t],
        });
        qs.push(if t > 2 { [1, 2] } else { [3, 4] });
    }
    let s: i64 = qs.iter().map(|q| take(q)).sum();
    println(f\"{qs.len()} {s} {qs[4][0]} {qs[5][1]}\");
}
";

#[test]
fn list_literals_in_pushed_branches_take_the_array_element_type() {
    let f = program("branches", BRANCHES);
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{out}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, "10 39 2 4\n");
}
