//! Kata 2538 (Difference Between Maximum and Minimum Price Sum).
//!
//! A `fold` whose annotated accumulator `|adj: Vec[Vec[i64]], e|` is
//! rebound `let mut adj = adj;`, written and handed back: the tail's D5
//! give-away carries the `own` edit, and the lent-tail explanation replaced
//! it with `.clone()`. `karac fix` then applied both (the body's writes take
//! `own` too), leaving a copy of the whole accumulator on every step, a
//! quadratic fold. The tail now keeps its `own` edit (B-2026-12-02-221).

use std::path::PathBuf;
use std::process::Command;

fn program(name: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-k2538-{name}-{}", std::process::id()));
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

const FOLD: &str = "fn main() {
    let edges = [[0, 1], [1, 2], [1, 3]];
    let n = 4;
    let adj = edges.iter().fold(Vec.filled(n, Vec.new()), |adj: Vec[Vec[i64]], e| {
        let mut adj = adj;
        adj[e[0]].push(e[1]);
        adj[e[1]].push(e[0]);
        adj
    });
    println(f\"{adj[1].len()} {adj[0][0]} {adj[3][0]}\");
}
";

#[test]
fn a_fold_accumulator_written_and_handed_back_takes_own_not_clone() {
    let f = program("fold", FOLD);
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "check accepted it: {out}");
    let (ok, out) = karac(&["fix"], &f);
    assert!(ok, "{out}");
    let fixed = std::fs::read_to_string(&f).unwrap();
    assert!(fixed.contains("|adj: own Vec[Vec[i64]], e|"), "{fixed}");
    assert!(!fixed.contains(".clone()"), "{fixed}");
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{out}\n{fixed}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, "3 1 1\n");
}

#[test]
fn an_unannotated_lent_item_handed_back_keeps_its_clone() {
    let f = program(
        "filter-map",
        "fn main() {
    let v: Vec[Option[String]] = [Some(\"a\".to_string()), None].to_vec();
    let got: Vec[String] = v.iter().filter_map(|child| child).collect();
    println(got.len());
}
",
    );
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "check accepted it: {out}");
    assert!(
        out.contains("the closure hands back the item it was lent"),
        "{out}"
    );
}
