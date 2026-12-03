//! B-2026-12-03-15: `a.min(b)` on a `char`, a `bool` or a string was
//! refused E0236, "no method 'min' on type 'char'", with no hint and no
//! fix, where the same call on a tuple names the free `min(a, b)` and
//! `karac fix` rewrites it (B-2026-11-27-4). Rust's `Ord::min` is a method
//! on every ordered type; Kāra's `min` and `max` are methods on numbers,
//! and any other value that compares takes the free function. Kata 2697's
//! ★, rec and iter arms wrote `letters[i].min(letters[j])` on `char`s.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn scratch(tag: &str, src: &str) -> std::path::PathBuf {
    let path =
        std::env::temp_dir().join(format!("karac-kata-2697-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path
}

#[test]
fn kata_2697_char_bool_and_string_min_max_are_fixed_to_the_free_functions() {
    let src = "fn main() {
    let letters = ['e', 'g', 'c'];
    let low = letters[0].min(letters[2]);
    let high = letters[0].max(letters[1]);
    let s = \"x\".to_string();
    let t = \"y\".to_string();
    let p = true;
    let u = \"q\";
    println(f\"{low} {high} {s.min(t)} {p.max(false)} {u.min(\"r\")}\");
}
";
    let path = scratch("comparable", src);
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let err = String::from_utf8_lossy(&check.stderr).into_owned();
    karac(&["fix", file]);
    let text = std::fs::read_to_string(&path).unwrap();
    let after = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    assert!(!check.status.success(), "{err}");
    assert!(
        err.contains("no method 'min' on type 'char': `min` and `max` are methods on numbers, and a `char`, which compares, takes the free `min(a, b)`"),
        "{err}"
    );
    assert!(
        err.contains("and a `bool`, which compares, takes the free `max(a, b)`"),
        "{err}"
    );
    assert!(
        err.contains("and a string, which compares, takes the free `min(a, b)`"),
        "{err}"
    );
    assert!(
        text.contains("let low = min(letters[0], letters[2]);"),
        "{text}"
    );
    assert!(
        text.contains("let high = max(letters[0], letters[1]);"),
        "{text}"
    );
    assert!(
        text.contains("{min(s, t)} {max(p, false)} {min(u, \"r\")}"),
        "{text}"
    );
    assert!(
        after.status.success(),
        "{}",
        String::from_utf8_lossy(&after.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "c g x true q\n");
}

#[test]
fn kata_2697_a_min_of_another_type_is_named_but_not_rewritten() {
    let src = "fn main() {
    let c = 'a';
    println(f\"{c.min(5)}\");
}
";
    let path = scratch("mismatch", src);
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    karac(&["fix", file]);
    let text = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let err = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(!check.status.success(), "{err}");
    assert!(err.contains("takes the free `min(a, b)`"), "{err}");
    assert_eq!(text, src);
}

#[test]
fn kata_2697_other_char_methods_keep_their_errors() {
    let src = "fn main() {
    let c = 'a';
    println(f\"{c.clamp('b', 'c')}\");
}
";
    let path = scratch("clamp", src);
    let check = karac(&["check", path.to_str().unwrap()]);
    let _ = std::fs::remove_file(&path);
    let err = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(!check.status.success(), "{err}");
    assert!(err.contains("no method 'clamp' on type 'char'"), "{err}");
    assert!(!err.contains("free `"), "{err}");
}
