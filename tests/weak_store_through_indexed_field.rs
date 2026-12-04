//! B-2026-12-03-69: a store into a `weak` field reached through an index
//! into a shared value's `Vec` field, `a.kids[0].back = a`, was refused
//! with "expected 'Option[N]', found 'N'", though the same store through a
//! local, through `if let`, or into a plain struct in a `Vec` checked. The
//! inner field read `a.kids` cleared the assignment-place flag before the
//! enclosing `.back` read it, so the slot was typed as a read (the upgrade
//! to `Option[N]`) instead of the `weak N` place the downgrade coerces
//! into (design.md § Cycles and `weak`, core-semantics §6.5).

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const TREE: &str =
    "shared struct N { id: i64, mut back: weak N, mut kids: Vec[N], mut nx: Option[N] }

fn parent_id(n: N) -> i64 {
    match n.back {
        Some(p) => p.id,
        None => -1,
    }
}

fn main() {
    let a = N { id: 1, back: None, kids: Vec.new(), nx: None };
    let b = N { id: 2, back: None, kids: Vec.new(), nx: None };
    let c = N { id: 3, back: None, kids: Vec.new(), nx: None };
    a.kids.push(b);
    a.kids.push(c);
    a.kids[0].back = a;
    let i = 1;
    a.kids[i].back = Some(a.clone());
    println(f\"{parent_id(a.kids[0])} {parent_id(a.kids[1])}\");
    a.kids[1].back = None;
    println(f\"{parent_id(a.kids[1])}\");
}
";

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-weak-indexed-store-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &std::path::Path) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    )
}

#[test]
fn a_weak_field_store_through_an_indexed_vec_field_downgrades() {
    let f = file(TREE);
    let (ok, o, e) = karac(&["check"], &f);
    assert!(ok, "{o}{e}");
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run", "__mir-llvm-asan"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let (ok, o, e) = karac(&[cmd], &f);
        if *cmd != "__mir-run"
            && common::link_or_skip(if ok { Ok(()) } else { Err(e.clone()) }).is_none()
        {
            continue;
        }
        assert!(ok, "{cmd}: {e}");
        assert_eq!(o, "1 1\n-1\n", "{cmd}");
    }
}

/// The index is still a read: `a.kids[a.nx.id]`-style index expressions
/// are not assignment places, and a strong store into a non-weak field
/// through the same path keeps its own type check.
#[test]
fn a_strong_field_store_through_an_indexed_vec_field_still_checks_its_type() {
    let f = file(
        "shared struct N { id: i64, mut back: weak N, mut kids: Vec[N], mut nx: Option[N] }
fn main() {
    let a = N { id: 1, back: None, kids: Vec.new(), nx: None };
    let b = N { id: 2, back: None, kids: Vec.new(), nx: None };
    a.kids.push(b);
    a.kids[0].nx = a;
}
",
    );
    let (ok, o, e) = karac(&["check"], &f);
    assert!(!ok, "{o}{e}");
    assert!((o.clone() + &e).contains("Option[N]"), "{o}{e}");
}
