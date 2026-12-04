//! B-2026-12-03-77: an E0516 whose borrow is a named argument the call's
//! result keeps (`let f = make(a);`, `make(n: N)` returning a closure over
//! `n`, then `a.next = None`) gave the generic advice, whose `.clone()`
//! applied where it pointed (`make(a.clone())`) only traded it for a
//! second E0516 on a temporary, and `karac fix` had nothing. The message
//! now names the callee's parameter and `own`, and the fix binds a copy
//! first: `let n = a.clone(); let f = make(n);`.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const SRC: &str = "shared struct N { id: i64, mut next: Option[N] }

fn make(n: N) -> Fn(i64) -> i64 {
    |k| n.id * 10 + k
}

fn main() {
    let a = N { id: 1, next: None };
    let f = make(a);
    a.next = None;
    println(f(2));
}
";

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-held-arg-copy-{}-{}",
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
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
    )
}

#[test]
fn a_held_argument_names_the_parameter_and_own() {
    let (ok, out) = karac(&["check"], &file(SRC));
    assert!(!ok, "{out}");
    assert!(out.contains("E0516"), "{out}");
    assert!(out.contains("`make` borrows its parameter `n`"), "{out}");
    assert!(out.contains("`n: own N`"), "{out}");
    assert!(out.contains("let n = a.clone();"), "{out}");
}

#[test]
fn the_fix_binds_a_copy_first_and_runs() {
    let f = file(SRC);
    karac(&["fix"], &f);
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(
        text.contains("let n = a.clone();\n    let f = make(n);"),
        "{text}"
    );
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{text}\n{out}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, "12\n");
}

/// A parameter written `ref N` is not offered `own`.
#[test]
fn a_ref_parameter_is_not_offered_own() {
    let src = SRC.replace("fn make(n: N)", "fn make(n: ref N)");
    let (_, out) = karac(&["check"], &file(&src));
    assert!(!out.contains("own ref"), "{out}");
}
