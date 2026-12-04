//! A `VecDeque`'s element is the place `dq[i]` (collections.md §
//! `VecDeque[T]`), so Rust's `back_mut`, `front_mut` and `get_mut` are
//! refused, as a `Vec`'s `last_mut` is, with the index rewrite `karac fix`
//! writes: guarded by a length test in a `match` or `if let`, and in place
//! for `*dq.back_mut().unwrap() = x` (B-2026-12-05-8, kata 3420).

use std::path::Path;
use std::process::{Command, Stdio};

fn karac(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Every check's diagnostics, the text `karac fix` leaves, whether that
/// text checks clean, and what it prints under the MIR interpreter.
fn mend(dir: &Path, src: &str) -> (String, String, bool, String) {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, format!("{src}\n")).unwrap();
    let mut first = String::new();
    for _ in 0..8 {
        first += &karac(dir, &["check", "cell.kara"]).2;
        let before = std::fs::read_to_string(&file).unwrap();
        karac(dir, &["fix", "cell.kara"]);
        if std::fs::read_to_string(&file).unwrap() == before {
            break;
        }
    }
    let text = std::fs::read_to_string(&file).unwrap();
    let (clean, _, _) = karac(dir, &["check", "cell.kara"]);
    let (_, out, _) = karac(dir, &["__mir-run", "cell.kara"]);
    let _ = std::fs::remove_dir_all(dir);
    (first, text, clean, out)
}

#[test]
fn deque_accessors_become_index_places() {
    let src = r#"fn main() {
    let mut dq: VecDeque[(i64, i64)] = VecDeque.new();
    dq.push_back((5, 2));
    dq.push_back((1, 1));
    if let Some(b) = dq.back_mut() {
        b.1 += 5;
    }
    match dq.front_mut() {
        Some((a, _)) => {
            a += 10;
        }
        _ => {}
    }
    let i = 1;
    if let Some(x) = dq.get_mut(i) {
        x.0 = 9;
    }
    if let Some(x) = dq.get_mut(7) {
        x.0 = 100;
    }
    *dq.back_mut().unwrap() = (6, 4);
    println(f"{dq[0].0} {dq[0].1} {dq[1].0} {dq[1].1}");
}"#;
    let dir = std::env::temp_dir().join(format!("karac-deque-place-{}", std::process::id()));
    let (first, text, clean, out) = mend(&dir, src);
    assert!(
        first.contains("no method 'back_mut' on type 'VecDeque': write through an index instead")
            && first.contains("no method 'get_mut' on type 'VecDeque'"),
        "{first}"
    );
    assert!(clean, "still refused after fix:\n{text}");
    assert!(
        text.contains("if dq.len() > 0 {\n        dq[dq.len() - 1].1 += 5;")
            && text.contains("dq[0].0 += 10")
            && text.contains("if i >= 0 and i < dq.len() {\n        dq[i].0 = 9;")
            && text.contains("if 7 < dq.len() {")
            && !text.contains("_mut"),
        "{text}"
    );
    assert_eq!(out, "15 2 6 4\n", "{text}");
}

#[test]
fn deque_index_place_reads_and_writes_in_place() {
    let src = r#"fn main() {
    let mut dq: VecDeque[(i64, i64)] = VecDeque.new();
    dq.push_back((1, 2));
    dq.push_front((3, 4));
    dq[1].1 -= 1;
    let n = dq.len();
    dq[n - 1].0 = 7;
    dq[0] = (dq[0].0 * 2, 0);
    println(f"{dq[0].0} {dq[0].1} {dq[1].0} {dq[1].1}");
}"#;
    let dir = std::env::temp_dir().join(format!("karac-deque-index-{}", std::process::id()));
    let (first, text, clean, out) = mend(&dir, src);
    assert!(clean && !first.contains("error"), "{first}\n{text}");
    assert_eq!(out, "6 0 7 1\n", "{text}");
}
