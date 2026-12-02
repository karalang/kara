//! B-2026-12-02-1: `SortedSet` had no `floor`, `ceiling`, `lower` or `higher`,
//! though `SortedMap` has all four, so kata 1818's set arm,
//! `values.floor(b)` and `values.ceiling(b)` over a `SortedSet[i64]` of
//! nums1, was refused "no method 'floor' on type 'SortedSet'". Each now
//! lends the element it finds, as `min` and `max` do, on every backend.

use std::process::{Command, Output, Stdio};

fn karac(tag: &str, verb: &str, src: &str) -> Output {
    let path = std::env::temp_dir().join(format!(
        "karac-kata-1818-{tag}-{verb}-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).expect("write");
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(verb)
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let _ = std::fs::remove_file(&path);
    out
}

fn backends() -> &'static [&'static str] {
    if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    }
}

/// `src` checks clean and prints `want` on every backend.
fn runs(tag: &str, src: &str, want: &str) {
    let check = karac(tag, "check", src);
    assert!(
        check.status.success(),
        "{tag}: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    for b in backends() {
        let out = karac(tag, b, src);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            want,
            "{tag} on {b}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_sorted_set_has_floor_ceiling_lower_and_higher() {
    let src = "fn main() {
    let s = SortedSet.from([3, 8, 12]);
    for x in [0, 3, 5, 8, 12, 20] {
        println(f\"{x}: {s.floor(x)} {s.ceiling(x)} {s.lower(x)} {s.higher(x)}\");
    }
    let empty: SortedSet[i64] = SortedSet.new();
    println(f\"{empty.floor(1)} {empty.ceiling(1)} {empty.lower(1)} {empty.higher(1)}\");
}
";
    runs(
        "ints",
        src,
        "0: None Some(3) None Some(3)
3: Some(3) Some(3) None Some(8)
5: Some(3) Some(8) Some(3) Some(8)
8: Some(8) Some(8) Some(3) Some(12)
12: Some(12) Some(12) Some(8) None
20: Some(12) None Some(12) None
None None None None
",
    );
}

/// The element found is a view of the set's own: `*x` reads it, and a
/// `String` element is lent, not copied.
#[test]
fn a_sorted_set_floor_lends_the_element() {
    let src = "fn main() {
    let values: SortedSet[i64] = [1, 50, 100].iter().collect();
    let mut best = 1000;
    for b in [49, 2, 51] {
        if let Some(x) = values.floor(b) {
            best = best.min(b - *x);
        }
        if let Some(x) = values.ceiling(b) {
            best = best.min(*x - b);
        }
    }
    let words = SortedSet.from([\"apple\".to_string(), \"melon\".to_string()]);
    let w: ref String = words.ceiling(\"banana\".to_string()).unwrap();
    println(f\"{best} {w} {words.lower(\"apple\".to_string())} {words.higher(\"apple\".to_string()).unwrap().len()}\");
}
";
    runs("view", src, "1 melon None 5\n");
}
