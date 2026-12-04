//! B-2026-12-04-25: a closure parameter written `own T` in a slot whose
//! parameter borrows (`Fn(T)`: a bare argument type borrows, design.md
//! § Function types and kinds) is a mode mismatch, refused with E0200 at
//! the annotation. It was accepted and silently read as the slot's
//! borrow, so the `own` the author wrote was not what the closure did.

use std::process::Command;

/// `karac <cmd> a.kara` on `src`: (success, stdout, stderr).
fn karac(tag: &str, cmd: &str, src: &str) -> (bool, String, String) {
    let dir = std::env::temp_dir().join(format!("karac-own-slot-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.kara"), src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args([cmd, "a.kara"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn refused(tag: &str, src: &str) -> String {
    let (ok, out, err) = karac(tag, "check", src);
    let text = format!("{out}{err}");
    assert!(!ok, "{tag}: accepted\n{text}");
    assert!(text.contains("E0200"), "{tag}: {text}");
    assert!(
        text.contains("is `own String`") && text.contains("the slot borrows its argument"),
        "{tag}: {text}"
    );
    text
}

#[test]
fn an_own_parameter_in_a_borrowed_let_slot_is_refused() {
    refused(
        "let",
        "fn main() {
    let f: Fn(String) -> i64 = |s: own String| {
        let t = s;
        t.len()
    };
    let x = \"abc\".to_string();
    let a = f(x);
    println(f\"{a} {x}\");
}
",
    );
}

#[test]
fn an_own_parameter_passed_to_a_borrowing_fn_parameter_is_refused() {
    refused(
        "arg",
        "fn apply(f: Fn(String) -> i64, s: String) -> i64 { f(s) }
fn main() {
    let x = \"abc\".to_string();
    println(f\"{apply(|s: own String| s.len(), x)}\");
}
",
    );
}

#[test]
fn own_with_own_and_bare_with_bare_are_accepted() {
    let (ok, out, err) = karac(
        "pairs",
        "run",
        "fn apply(f: Fn(own String) -> i64, s: own String) -> i64 { f(s) }
fn main() {
    let f: Fn(own String) -> i64 = |s: own String| {
        let t = s;
        t.len()
    };
    let g: Fn(String) -> i64 = |s: String| s.len();
    let h: Fn(String) -> i64 = |s| s.len();
    let x = \"abc\".to_string();
    let b = g(x);
    let c = h(x);
    let a = f(x);
    let d = apply(|s: own String| s.len() + 1, \"xy\".to_string());
    let v = [\"p\".to_string(), \"qq\".to_string()];
    let w: Vec[String] = v.into_iter().map(|s: own String| s + \"!\").collect();
    println(f\"{a} {b} {c} {d} {w[1]}\");
}
",
    );
    assert!(ok, "{err}");
    assert_eq!(out, "3 3 3 3 qq!\n");
}
