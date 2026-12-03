//! B-2026-12-03-16, from the move-diagnostic audit: a tuple, `Option` or
//! `Result` whose parts all clone was told "has no `.clone()` — that exists
//! only on `String`, RC types and the built-in heap collections" at a use
//! after move (E0500), with no fix, though `.clone()` on it checks and runs
//! on every backend. `clonable_expr_spans` now holds every type `.clone()`
//! resolves on, so the move site gets `.clone()`, for E0500 and for E0514 (a
//! `Drop` type moved in a loop) alike. A part that does not clone gets no
//! `.clone()`: a closure gets no fix at all, a `Drop` type with no `Clone`
//! only the derive it already got bare, and the hint no longer claims a type
//! that clones has no `.clone()`.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-move-site-clone-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .unwrap()
}

fn text(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

/// `src` is refused with `code`; one `karac fix` writes `.clone()` where
/// `want` says, and the fixed program checks and prints `out` on the
/// interpreter and, with the backend, compiled.
fn clone_fixes(src: &str, code: &str, want: &str, out: &str) {
    let f = file(src);
    let before = karac(&["check", "--output=json"], &f);
    assert!(text(&before).contains(code), "{}", text(&before));
    karac(&["fix"], &f);
    let fixed = std::fs::read_to_string(&f).unwrap();
    assert!(fixed.contains(want), "{fixed}");
    let check = karac(&["check"], &f);
    assert!(check.status.success(), "{fixed}\n{}", text(&check));
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let o = karac(&[cmd], &f);
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        if *cmd != "__mir-run"
            && common::link_or_skip(if o.status.success() {
                Ok(())
            } else {
                Err(err.clone())
            })
            .is_none()
        {
            continue;
        }
        assert!(o.status.success(), "{cmd}: {err}");
        assert_eq!(String::from_utf8_lossy(&o.stdout), out, "{cmd}\n{fixed}");
    }
}

#[test]
fn a_tuple_of_a_vec_takes_clone_at_the_move_b_2026_12_03_16() {
    clone_fixes(
        "fn main() {
    let t: (Vec[i64], i64) = ([1], 0);
    let mut r = t;
    r.0.push(2);
    println(f\"{r.0.len()} {t.0.len()}\");
}
",
        "E0500",
        "let mut r = t.clone();",
        "2 1\n",
    );
}

#[test]
fn an_option_and_a_result_of_heap_values_take_clone() {
    clone_fixes(
        "fn keep(o: own Option[Vec[String]]) -> i64 { o.map(|v| v.len() as i64) ?? 0 }
fn main() {
    let o: Option[Vec[String]] = Some([\"a\".to_string()]);
    println(keep(o));
    println(f\"{o}\");
}
",
        "E0500",
        "keep(o.clone())",
        "1\nSome([a])\n",
    );
    clone_fixes(
        "fn main() {
    let r: Result[(String, Vec[i64]), String] = Ok((\"k\".to_string(), [1, 2]));
    let s = r;
    println(f\"{s} {r}\");
}
",
        "E0500",
        "let s = r.clone();",
        "Ok((k, [1, 2])) Ok((k, [1, 2]))\n",
    );
}

#[test]
fn a_drop_type_that_clones_takes_clone_in_a_loop_e0514() {
    clone_fixes(
        "#[derive(Clone)]
struct R { id: i64 }
impl Drop for R { fn drop(mut ref self) { println(f\"d{self.id}\") } }
fn run(p: own R) -> i64 {
    let mut i = 0;
    let mut acc = 0;
    while i < 2 {
        let mut out = R { id: 90 + i };
        if i == 0 { out = p; }
        acc = acc + out.id;
        i = i + 1;
    }
    acc
}
fn main() { println(run(R { id: 1 })); }
",
        "E0514",
        "out = p.clone();",
        "d90\nd1\nd91\nd1\n92\n",
    );
}

/// The diagnostics record for `code` on `src`, and the human rendering.
fn record(src: &str, code: &str) -> (serde_json::Value, String) {
    let f = file(src);
    let json = text(&karac(&["check", "--output=json"], &f));
    let rec = json
        .lines()
        .filter(|l| l.starts_with('{'))
        .flat_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["diagnostics"].as_array().cloned().unwrap_or_default()
        })
        .find(|d| d["code"] == code)
        .unwrap_or_else(|| panic!("no {code}:\n{json}"));
    (rec, text(&karac(&["check"], &f)))
}

#[test]
fn a_part_that_does_not_clone_gets_no_fix() {
    // A closure part: nothing to derive, nothing to clone.
    let (rec, human) = record(
        "fn make(k: i64) -> Fn(i64) -> i64 { |x| x + k }
fn main() {
    let t: (Fn(i64) -> i64, Vec[i64]) = (make(1), [2]);
    let s = t;
    println(f\"{(s.0)(1)} {t.1.len()}\");
}
",
        "E0500",
    );
    assert!(
        rec.get("replacement").is_none_or(|r| r.is_null())
            && rec.get("fix_diff").is_none_or(|r| r.is_null()),
        "{rec}"
    );
    assert!(!human.contains(".clone()`)"), "{human}");
    assert!(human.contains("does not implement `Clone`"), "{human}");
}

#[test]
fn an_option_of_a_drop_type_with_no_clone_takes_the_derive_not_a_clone() {
    // `Option[D]` with `D: Drop` and no `Clone` gets no `.clone()` at the
    // move site; its one edit is the derive on `D`, the same advice a bare
    // `D` moved and reused gets.
    let (rec, human) = record(
        "struct D { id: i64 }
impl Drop for D { fn drop(mut ref self) { println(f\"d{self.id}\") } }
fn take(o: own Option[D]) {}
fn main() {
    let o: Option[D] = Some(D { id: 1 });
    take(o);
    println(o.is_some());
}
",
        "E0500",
    );
    let edit = rec["replacement"]["text"].as_str().unwrap_or_default();
    assert!(edit.starts_with("#[derive(Clone)]"), "{rec}");
    assert!(human.contains("add `#[derive(Clone)]` to 'D'"), "{human}");
}
