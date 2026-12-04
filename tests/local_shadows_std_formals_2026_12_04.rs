//! B-2026-12-04-41: a local binding shadows a function of the same name, for
//! every name-keyed formal table of the ownership pass, not only the
//! consume/borrow choice (B-2026-10-30-2). Before, a local closure named
//! `swap`, `replace` or `take` borrowed its arguments by std's `mut ref`
//! formals, and `swap(mut m[..], 0, 2)` was E_CROSS_BORROW_CONFLICT.
//!
//! The converse stays refused: a local whose own formals alias is caught
//! by the MIR borrow checker, whatever the local is named.

use std::process::Command;

fn check(name: &str, src: &str) -> (bool, String) {
    let dir =
        std::env::temp_dir().join(format!("karac-local-shadows-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn run(name: &str, src: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "karac-local-shadows-run-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn local_named_like_std_takes_its_own_formals() {
    let src = r#"fn main() {
    let mut m = [1, 2, 3];
    let swap = |s: mut Slice[i64], i: i64, j: i64| s.swap(i, j);
    swap(mut m[..], 0, 2);
    let replace = |s: mut Slice[i64], i: i64| { s[i] = 0; };
    replace(mut m[..], 1);
    let take = |s: mut Slice[i64]| s.len();
    println(f"{take(mut m[..])} {m[0]} {m[1]} {m[2]}");
}
"#;
    let (ok, text) = check("std", src);
    assert!(ok, "{text}");
    assert_eq!(run("std", src), "3 3 0 1\n");
}

#[test]
fn local_named_like_a_program_fn_takes_its_own_formals() {
    // `g` the item takes two shared borrows; the local `g` a slice and an
    // index. Before, the local's call took the item's `ref` formal for its
    // first argument beside the `mut` slice.
    let src = r#"fn g(a: mut ref Vec[i64], b: i64) -> i64 { a.push(b); a.len() }
fn main() {
    let mut v = [1, 2, 3].to_vec();
    println(f"{g(mut v, 4)}");
    let g = |s: mut Slice[i64], i: i64| { s[i] = 9; };
    g(mut v[..], 0);
    println(f"{v[0]} {v.len()}");
}
"#;
    let (ok, text) = check("prog", src);
    assert!(ok, "{text}");
    assert_eq!(run("prog", src), "4\n9 4\n");
}

#[test]
fn local_named_like_std_still_refuses_aliased_mut_args() {
    for name in ["swap", "replace", "take", "f"] {
        let src = format!(
            "fn main() {{
    let mut v = [1, 2, 3].to_vec();
    let {name} = |a: mut ref Vec[i64], b: ref Vec[i64]| {{ a.push(b.len()); }};
    {name}(mut v, v);
    println(f\"{{v.len()}}\");
}}
"
        );
        let (ok, text) = check(&format!("alias-{name}"), &src);
        assert!(!ok, "{name}: accepted:\n{src}");
        assert!(text.contains("E0516"), "{name}: {text}");
    }
}

#[test]
fn local_named_like_std_still_refuses_aliased_slices() {
    let src = r#"fn main() {
    let mut v = [1, 2, 3];
    let swap = |a: mut Slice[i64], b: Slice[i64]| { a[0] = b[1]; };
    swap(mut v[..], v[..]);
    println(f"{v[0]}");
}
"#;
    let (ok, text) = check("alias-slice", src);
    assert!(!ok, "accepted:\n{src}");
    assert!(text.contains("E0516"), "{text}");
}
