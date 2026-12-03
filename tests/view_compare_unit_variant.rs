//! B-2026-12-02-237: `items.last() == Some(None)` over a `Vec[Option[i32]]`
//! was refused E0208 (`Option[ref Option[i32]]` against
//! `Option[Option[i32]]`) since `Some(None)` keeps its level
//! (B-2026-11-19-65), while `v.last() == Some(2)` checks. Ruling: the
//! B-2026-11-08-22 literal rule extends to unit variants, so inside a
//! constructor compared against a view, an expression built only from
//! literals and unit variants takes the viewed type, nested ones included.
//! Kata 1660's differential hit it.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn karac(args: &[&str], src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-view-unit-variant-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// `karac check` accepts `src`, and the interpreter (and, with the backend,
/// the compiled program) prints `want`.
fn accepted_and_prints(src: &str, want: &str) {
    let check = karac(&["check"], src);
    assert!(
        check.status.success(),
        "check: {}{}\n{src}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let out = karac(&[cmd], src);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        if *cmd != "__mir-run"
            && common::link_or_skip(if out.status.success() {
                Ok(())
            } else {
                Err(err.clone())
            })
            .is_none()
        {
            continue;
        }
        assert!(out.status.success(), "{cmd}: {err}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{cmd}\n{src}");
    }
}

#[test]
fn last_compared_to_some_none_checks_b_2026_12_02_237() {
    accepted_and_prints(
        "fn main() {
    let mut items: Vec[Option[i32]] = Vec.new();
    items.push(Some(1));
    items.push(None);
    items.push(None);
    while items.last() == Some(None) {
        items.pop();
    }
    println(items.len());
    println(items.last() == Some(Some(1)));
    println(items.first() != Some(None));
}
",
        "1\ntrue\ntrue\n",
    );
}

#[test]
fn nested_unit_variants_take_the_viewed_type() {
    accepted_and_prints(
        "fn main() {
    let v: Vec[Option[Option[i32]]] = [Some(None), None, Some(Some(3))];
    println(v.first() == Some(Some(None)));
    println(v.get(1) == Some(None));
    println(v.last() == Some(Some(Some(3))));
    let r: Vec[Result[Option[i64], i64]] = [Ok(None), Err(2)];
    println(r.first() == Some(Ok(None)));
    println(r.last() == Some(Ok(None)));
}
",
        "true\ntrue\ntrue\ntrue\nfalse\n",
    );
}

#[test]
fn a_user_enum_unit_variant_takes_the_viewed_type() {
    accepted_and_prints(
        "#[derive(PartialEq, Copy, Clone)]
enum Cell { Empty, Wall }
fn main() {
    let row: Vec[Cell] = [Cell.Wall, Cell.Empty];
    println(row.last() == Some(Cell.Empty));
    println(row.first() == Some(Cell.Empty));
}
",
        "true\nfalse\n",
    );
}
