//! B-2026-12-03-73, kata 3015: a Rust solution's `as usize` becomes
//! `as i64` under `karac fix`, and then `i.abs_diff(x) + 1 + j.abs_diff(y)`
//! is a `u64` (Kāra's `abs_diff` on `i64`, where Rust's on `usize` was a
//! `usize`), so `(j - i).min(..)` was refused with no machine fix. Each
//! `abs_diff` on the wanted signed type, in a sum or product of them and
//! literals, is now rewritten to `(a - b).abs()`: the same distance as an
//! `i64`, which panics where `as i64` would wrap. An operand of another
//! unsigned type leaves the mismatch with no fix.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-abs-diff-distance-{}-{}",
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

/// `karac fix` until nothing changes; the fixed text checks clean and
/// prints `out` on the interpreter and, with the backend, compiled.
fn mend(src: &str, out: &str) -> String {
    let f = file(src);
    let mut text = src.to_string();
    for _ in 0..6 {
        karac(&["fix"], &f);
        let now = std::fs::read_to_string(&f).unwrap();
        if now == text {
            break;
        }
        text = now;
    }
    let (clean, o, e) = karac(&["check"], &f);
    assert!(clean, "still refused after the fix:\n{text}\n{o}{e}");
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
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
        assert_eq!(o, out, "{cmd}\n{text}");
    }
    text
}

#[test]
fn a_carried_usize_distance_takes_abs_b_2026_12_03_73() {
    let text = mend(
        "fn count(n: i32, x: i32, y: i32) -> Vec[i32] {
    let n = n as usize;
    let (x, y) = ((x.min(y) - 1) as usize, (x.max(y) - 1) as usize);
    let mut ans = vec![0; n];
    for i in 0..n {
        for j in i + 1..n {
            let d = (j - i).min(i.abs_diff(x) + 1 + j.abs_diff(y));
            ans[d - 1] += 2;
        }
    }
    ans
}
fn main() {
    println(f\"{count(5, 2, 4)}\");
}
",
        "[10, 8, 2, 0, 0]\n",
    );
    assert!(
        text.contains("let d = (j - i).min((i - x).abs() + 1 + (j - y).abs());"),
        "{text}"
    );
}

#[test]
fn an_abs_diff_into_an_i64_let_and_a_min_takes_abs() {
    let text = mend(
        "fn main() {
    let a: i64 = 3;
    let b: i64 = 10;
    let d: i64 = a.abs_diff(b + 1) * 2;
    let p = (a, b);
    let e = a.min(p.0.abs_diff(p.1));
    println(f\"{d} {e}\");
}
",
        "16 3\n",
    );
    assert!(
        text.contains("let d: i64 = (a - (b + 1)).abs() * 2;"),
        "{text}"
    );
    assert!(text.contains("let e = a.min((p.0 - p.1).abs());"), "{text}");
}

#[test]
fn another_unsigned_operand_gets_no_abs_rewrite() {
    let f = file(
        "fn main() {
    let a: i64 = 3;
    let b: i64 = 10;
    let u: u64 = 4;
    let d: i64 = a.abs_diff(b) + u;
    println(f\"{d}\");
}
",
    );
    let (clean, o, e) = karac(&["check", "--output=json"], &f);
    assert!(!clean, "{o}{e}");
    assert!(o.contains("E0200"), "{o}{e}");
    assert!(!o.contains(".abs()"), "{o}");
    karac(&["fix"], &f);
    assert!(
        std::fs::read_to_string(&f)
            .unwrap()
            .contains("a.abs_diff(b) + u"),
        "the fix rewrote a sum with a `u64` operand"
    );
}
