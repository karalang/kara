//! Kata 2596's differential built some grids in `match` arms that were
//! `loop`s ending in `break <iterator>.collect()`. The `break` value was
//! inferred with no expected type, so `collect` had nothing to name its
//! collection and `check` stopped with E0516 (`UnsolvedParam("C")`),
//! though the same `collect` as a plain arm or a block's tail takes the
//! type the context gives. A `loop` at check position now hands that type
//! to its `break` values, and a `match` arm that is such a loop waits for
//! its siblings' type as a bare `collect` arm does (B-2026-12-02-264).

use std::path::PathBuf;
use std::process::Command;

fn program(name: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-k2596-{name}-{}", std::process::id()));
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

fn checks_and_runs(name: &str, src: &str, expected: &str) {
    let f = program(name, src);
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "check: {out}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "__mir-run: {out}");
    assert_eq!(out, expected);
}

fn refused(name: &str, src: &str, message: &str) {
    let f = program(name, src);
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "check accepted: {out}");
    assert!(out.contains(message), "check: {out}");
}

#[test]
fn a_loop_break_collects_into_the_annotated_type() {
    checks_and_runs(
        "annotated",
        "fn main() {
    let base: Vec[i64] = [1, 2, 3].to_vec();
    let grid: Vec[i64] = loop {
        break base.iter().map(|v| v + 1).collect();
    };
    println(f\"{grid}\");
}
",
        "[2, 3, 4]\n",
    );
}

#[test]
fn a_match_arm_loop_collects_into_its_siblings_type() {
    checks_and_runs(
        "arm",
        "fn main() {
    let base: Vec[i64] = [1, 2, 3].to_vec();
    for kind in 0..2 {
        let grid = match kind {
            0 => base.clone(),
            _ => loop {
                if base.len() > 0 {
                    break base.iter().map(|v| v + 1).collect();
                }
            },
        };
        println(f\"{grid}\");
    }
}
",
        "[1, 2, 3]\n[2, 3, 4]\n",
    );
}

#[test]
fn a_labeled_break_out_of_an_inner_loop_collects_too() {
    checks_and_runs(
        "labeled",
        "fn main() {
    let base: Vec[i64] = [1, 2, 3].to_vec();
    let rows: Vec[Vec[i64]] = 'outer: loop {
        for k in 0..3 {
            if k == 2 {
                break 'outer (0..k).map(|_| base.clone()).collect();
            }
        }
    };
    println(f\"{rows}\");
}
",
        "[[1, 2, 3], [1, 2, 3]]\n",
    );
}

#[test]
fn a_break_value_of_the_wrong_type_is_reported_at_the_break() {
    refused(
        "mismatch",
        "fn main() {
    let v: Vec[i64] = loop {
        break \"no\";
    };
    println(f\"{v}\");
}
",
        "3:15: expected 'Vec[i64]', found 'String'",
    );
}
