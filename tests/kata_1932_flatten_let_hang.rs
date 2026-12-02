//! Kata 1932's Rust solution walked `trees.iter().flatten()` over a
//! `Vec[Option[TreeNode]]` and bound each item with `let node = t;`.
//! `flatten` over items that are not iterators is refused, and the refusal
//! left the item typed as a projection on the concrete receiver
//! (`ref Vec[i64].Item`). Opening a `let`'s unsolved parameters took that
//! receiver's rendering for a parameter name; opened, it rendered as a new
//! name each time, and `karac check` never returned. Only a parameter's own
//! name counts as unbound now, so check stops at the `flatten` refusal and
//! its fix, with no "cannot infer" for the receiver after it
//! (B-2026-12-02-222).

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `karac check` on `src`, killed and failed if it runs past a minute.
fn check_within_a_minute(tag: &str, src: &str) -> String {
    let path = std::env::temp_dir().join(format!("karac-k1932-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["check", path.to_str().unwrap()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("karac");
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = std::fs::remove_file(&path);
            panic!("`karac check` ran past a minute on {tag}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_file(&path);
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn kata_1932_a_let_of_a_refused_flatten_item_does_not_hang_check() {
    let out = check_within_a_minute(
        "vec",
        "fn main() {
    let rows: Vec[Vec[i64]] = [[1, 2].to_vec()].to_vec();
    for t in rows.iter().flatten() {
        let x = t;
    }
}
",
    );
    assert!(
        out.contains("`flatten` needs items that are themselves iterators"),
        "{out}"
    );
    assert!(!out.contains("cannot infer type parameter 'ref"), "{out}");
}

#[test]
fn kata_1932_a_let_of_a_refused_flatten_over_options_does_not_hang_check() {
    let out = check_within_a_minute(
        "option",
        "shared struct Node {
    mut val: i32,
    mut left: Option[Node],
}
fn count(trees: Vec[Option[Node]]) -> i64 {
    let mut n = 0;
    for t in trees.iter().flatten() {
        let node = t;
        if let Some(l) = ref node.left {
            n += 1;
        }
    }
    n
}
fn main() {}
",
    );
    assert!(
        out.contains("write `.filter_map(|v| v.as_ref())` in place of `.flatten()`"),
        "{out}"
    );
}
