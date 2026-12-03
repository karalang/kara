//! B-2026-12-03-28: a list literal whose tuple or `Some(..)` element holds
//! a bare `collect()` took no type from its sibling: `[(1, v), (2,
//! (1..4).collect())]` stopped at lowering with E0516 (UnsolvedParam("C")),
//! and with the open element first `check` refused it with E0238. A bare
//! `collect()` now waits for its type as an empty `[]` does, the plain
//! `[v, (1..4).collect()]` of kata 2099 included. Kata 2673's harness.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

#[test]
fn kata_2673_a_collect_in_a_tuple_or_some_takes_its_siblings_type() {
    let src = "fn main() {
    let v = [1, 2].to_vec();
    let fixed = [(1, v.clone()), (2, (1..4).collect())];
    let opts = [Some(v.clone()), Some((1..4).collect())];
    let first = [(2, (1..4).collect()), (1, [1].to_vec())];
    println(f\"{fixed} {opts} {first}\");
}
";
    let path = std::env::temp_dir().join(format!(
        "karac-kata-2673-tuple-collect-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "[(1, [1, 2]), (2, [1, 2, 3])] [Some([1, 2]), Some([1, 2, 3])] [(2, [1, 2, 3]), (1, [1])]\n",
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}
