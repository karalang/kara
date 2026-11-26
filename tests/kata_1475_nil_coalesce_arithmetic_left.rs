//! Found writing kata 1475 (Final Prices With a Special Discount in a
//! Shop).
//!
//! B-2026-12-04-10: `prices[i] - after.last() ?? 0`. `??` binds loosest of all
//! (design.md § `?` and `??`), so this is `(prices[i] - after.last()) ??
//! 0`: it failed "expected 'i32', found 'Option[ref i32]'" and then "'??'
//! requires an `Option` or a `Result` on the left, found 'i32'" whose help
//! was to drop the fallback, the wrong edit. B-2026-11-20-147 gave a
//! comparison the precedence message and fix; an arithmetic operator now
//! gets them too, and `karac fix` writes `prices[i] - (after.last() ?? 0)`.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

fn karac(cmd: &str, src: &str) -> (String, String) {
    let n = N.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "karac-coalesce-arith-left-{}-{n}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args([cmd, path.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let after = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    (
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr),
        after,
    )
}

fn run(src: &str) -> String {
    karac::mir::lower::run_source(src)
        .expect("MIR interpreter")
        .output
}

const WRITTEN: &str = "fn main() {
    let prices: Vec[i32] = [8, 4, 6].to_vec();
    let after: Vec[i32] = [2].to_vec();
    let none: Vec[i32] = Vec.new();
    let o: Option[i64] = None;
    let paid = prices[0] - after.last() ?? 0;
    let full = prices[1] - none.last() ?? 0;
    println(f\"{paid} {full} {10 * o ?? 3} {7 + o ?? 1} {9 / o ?? 2} {9 % o ?? 4}\");
}
";

const FIXED: &str = "fn main() {
    let prices: Vec[i32] = [8, 4, 6].to_vec();
    let after: Vec[i32] = [2].to_vec();
    let none: Vec[i32] = Vec.new();
    let o: Option[i64] = None;
    let paid = prices[0] - (after.last() ?? 0);
    let full = prices[1] - (none.last() ?? 0);
    println(f\"{paid} {full} {10 * (o ?? 3)} {7 + (o ?? 1)} {9 / (o ?? 2)} {9 % (o ?? 4)}\");
}
";

#[test]
fn arithmetic_before_nil_coalesce_names_precedence() {
    let (out, _) = karac("check", WRITTEN);
    assert!(
        out.contains(":6:16: `??` binds more loosely than `-`: `a - b ?? c` is `(a - b) ?? c`, which takes the wrapper itself as a number; write `a - (b ?? c)` to use the value it holds"),
        "{out}"
    );
    for sym in ["*", "+", "/", "%"] {
        assert!(
            out.contains(&format!("`??` binds more loosely than `{sym}`")),
            "{sym}: {out}"
        );
    }
    assert!(!out.contains("expected 'i32', found"), "{out}");
    assert!(!out.contains("drop the '??"), "{out}");
    assert!(out.contains("6 error(s) found"), "{out}");
}

#[test]
fn arithmetic_before_nil_coalesce_fix_parenthesizes() {
    let (_, after) = karac("fix", WRITTEN);
    assert_eq!(after, FIXED);
    let (out, _) = karac("check", FIXED);
    assert!(!out.contains("error"), "{out}");
    assert_eq!(run(FIXED), "6 4 30 8 4 1\n");
}

/// A wrapper on the left of the operator is not this slip: `o - 1 ?? 0`
/// keeps its own message.
#[test]
fn a_wrapper_on_the_operators_left_keeps_its_message() {
    let src = "fn main() {
    let o: Option[i64] = Some(4);
    let x = o - 1 ?? 0;
    println(f\"{x}\");
}
";
    let (out, _) = karac("check", src);
    assert!(!out.contains("binds more loosely than `-`"), "{out}");
}
