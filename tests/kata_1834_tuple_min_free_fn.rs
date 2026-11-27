//! B-2026-11-27-4: `a.min(b)` on a tuple was refused E0236, "no method
//! 'min' on type '(i64, i64)'", with no hint and no fix. Rust's tuples have
//! `Ord::min` as a method; Kāra's `min` and `max` are methods on numbers,
//! and a tuple takes the free `min(a, b)`. Check now names it, and `karac
//! fix` rewrites the call with the receiver and the argument as written.
//! Kata 1834's segment arm.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

#[test]
fn kata_1834_tuple_min_and_max_are_fixed_to_the_free_functions() {
    let src = "fn main() {
    let tree: Vec[(i64, i64)] = [(3, 1), (2, 5), (2, 4)];
    let mut best = tree[0];
    for i in 1..tree.len() {
        best = best.min(tree[i]);
    }
    let top = tree[0].max(tree[1]);
    println(f\"{best} {top}\");
}
";
    let path = std::env::temp_dir().join(format!(
        "karac-kata-1834-tuple-min-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let err = String::from_utf8_lossy(&check.stderr).into_owned();
    karac(&["fix", file]);
    let text = std::fs::read_to_string(&path).unwrap();
    let after = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(!check.status.success(), "{err}");
    assert!(err.contains("takes the free `min(a, b)`"), "{err}");
    assert!(err.contains("takes the free `max(a, b)`"), "{err}");
    assert!(text.contains("best = min(best, tree[i]);"), "{text}");
    assert!(text.contains("let top = max(tree[0], tree[1]);"), "{text}");
    assert!(
        after.status.success(),
        "{}",
        String::from_utf8_lossy(&after.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "(2, 4) (3, 1)\n");
}

#[test]
fn kata_1834_other_tuple_methods_keep_the_plain_error() {
    let src = "fn main() {
    let p = (1, 2);
    println(f\"{p.len()}\");
}
";
    let path = std::env::temp_dir().join(format!(
        "karac-kata-1834-tuple-len-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let check = karac(&["check", path.to_str().unwrap()]);
    let _ = std::fs::remove_file(&path);
    let err = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(!check.status.success(), "{err}");
    assert!(
        err.contains("no method 'len' on type '(i64, i64)'"),
        "{err}"
    );
    assert!(!err.contains("free `"), "{err}");
}
