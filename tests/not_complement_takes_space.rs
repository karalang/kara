//! B-2026-12-02-207, kata 2926: `karac fix` turned a Rust-style `!j` on an
//! integer into `~ j`. The parser's pass writes `not j` (with the space a
//! word operator needs) and the typechecker's follow-up fix replaced only the
//! three bytes of `not`, so the space stayed. The fix now runs to the
//! operand, and the result is `~j`, as `karac fmt` prints it. A
//! hand-written `not j` takes the same fix.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-not-complement-space-{}-{}",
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

/// `karac fix` until nothing changes (at most four rounds), then the text.
fn fixed(f: &std::path::Path) -> String {
    let mut text = std::fs::read_to_string(f).unwrap();
    for _ in 0..4 {
        karac(&["fix"], f);
        let now = std::fs::read_to_string(f).unwrap();
        if now == text {
            break;
        }
        text = now;
    }
    text
}

#[test]
fn hand_written_not_on_an_integer_fixes_to_tight_complement_b_2026_12_02_207() {
    let f = file("fn main() {\n    let j: i64 = 6;\n    println(not   j);\n}\n");
    let text = fixed(&f);
    assert!(text.contains("println(~j);"), "{text}");
    assert_eq!(karac(&["__mir-run"], &f).1, "-7\n");
}

#[test]
fn fenwick_bang_walk_fixes_to_tight_complement() {
    // LeetCode's Rust Fenwick template, as kata 2926 carried it. Here the
    // one-pass look-ahead writes `~` at once (it did before the fix too);
    // this guards that the two paths still agree on `~j`.
    let f = file(
        "fn main() {\n    let mut j: i64 = 12;\n    let mut steps = 0;\n    \
         while j > 0 {\n        j -= j & (!j + 1);\n        steps += 1;\n    }\n    \
         println(steps);\n}\n",
    );
    let text = fixed(&f);
    assert!(text.contains("j -= j & (~j + 1);"), "{text}");
    assert!(!text.contains("~ j"), "{text}");
    assert_eq!(karac(&["__mir-run"], &f).1, "2\n");
}
