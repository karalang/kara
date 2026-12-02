//! B-2026-12-02-208, kata 2933: `karac fix` on Rust's `for (name, mut
//! times) in map { ..; res.push(name); }` left `let mut times =
//! times.clone();` inside `for (name, times) in map.into_iter()`, copying
//! every item for nothing. A `let mut x = item;` over a bare `for` element
//! whose loop walks an owned local that nothing names in or after the loop
//! now takes `.into_iter()` on the loop, as a move out of the element does
//! (B-2026-11-07-30), so the item is owned and no copy is made. A collection
//! used in or after the loop, or one that is a borrow, keeps the `.clone()`.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-for-elem-into-iter-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &std::path::Path) -> (bool, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr),
    )
}

/// `karac fix` until nothing changes, then the text and what it prints.
fn mend(src: &str) -> (String, String) {
    let f = file(src);
    let mut text = src.to_string();
    for _ in 0..6 {
        karac(&["fix"], &f);
        let now = std::fs::read_to_string(&f).unwrap();
        if now == text {
            break;
        }
        text = now;
    }
    let (clean, msg) = karac(&["check"], &f);
    assert!(clean, "still refused after the fix:\n{text}\n{msg}");
    (text, karac(&["__mir-run"], &f).1)
}

#[test]
fn rust_mut_pattern_over_an_owned_map_takes_into_iter_b_2026_12_02_208() {
    let (text, out) = mend(
        "fn main() {
    let mut m: Map[String, Vec[i64]] = Map.new();
    m.insert(\"a\".to_string(), [3, 1, 2]);
    let mut res: Vec[String] = Vec.new();
    for (name, mut times) in m {
        times.sort();
        if times[0] == 1 {
            res.push(name);
        }
    }
    println(f\"{res}\");
}
",
    );
    assert!(
        text.contains("for (name, times) in m.into_iter() {"),
        "{text}"
    );
    assert!(text.contains("let mut times = times;"), "{text}");
    assert!(!text.contains(".clone()"), "{text}");
    assert_eq!(out, "[a]\n");
}

#[test]
fn let_mut_of_an_owned_walk_element_takes_into_iter_alone() {
    let (text, out) = mend(
        "fn main() {
    let rows: Vec[Vec[i64]] = [[3, 1], [2]];
    for row in rows {
        let mut r = row;
        r.sort();
        println(f\"{r}\");
    }
}
",
    );
    assert!(text.contains("for row in rows.into_iter() {"), "{text}");
    assert!(!text.contains(".clone()"), "{text}");
    assert_eq!(out, "[1, 3]\n[2]\n");
}

#[test]
fn a_collection_named_in_the_loop_keeps_the_clone() {
    let (text, out) = mend(
        "fn main() {
    let rows: Vec[Vec[i64]] = [[3, 1], [2]];
    for row in rows {
        let mut r = row;
        r.sort();
        println(f\"{r} of {rows.len()}\");
    }
}
",
    );
    assert!(text.contains("let mut r = row.clone();"), "{text}");
    assert!(!text.contains("into_iter"), "{text}");
    assert_eq!(out, "[1, 3] of 2\n[2] of 2\n");
}

#[test]
fn a_borrowed_collection_keeps_the_clone() {
    let (text, out) = mend(
        "fn show(rows: Vec[Vec[i64]]) {
    for row in rows {
        let mut r = row;
        r.sort();
        println(f\"{r}\");
    }
}
fn main() {
    let rows: Vec[Vec[i64]] = [[3, 1], [2]];
    show(rows);
}
",
    );
    assert!(text.contains("let mut r = row.clone();"), "{text}");
    assert_eq!(out, "[1, 3]\n[2]\n");
}
