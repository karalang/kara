//! A `Str` copied out of a local list that keeps no text of its own
//! borrows nothing from the list: `table.iter().map(|(name, _, _)| name)
//! .next()` over `let table: Vec[(Str, bool, bool)]` of literals is a copy
//! of a view the list holds, as `table[i].0` is. Kata 2525's iter arm was
//! refused E0509 after f0fdf31fa9 made the closure hand back the `Str`
//! by value (B-2026-12-03-1). A list that keeps text, or whose views see
//! a local `String`, is still refused.

use std::path::PathBuf;
use std::process::Command;

fn program(name: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-strcopy-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &PathBuf) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

const LITERALS: &str = r#"fn kind(bulky: bool, heavy: bool) -> Str {
    let table: Vec[(Str, bool, bool)] = [("Both", true, true), ("Bulky", true, false), ("Heavy", false, true), ("Neither", false, false)].to_vec();
    table.iter().filter(|(_, b, h)| b == bulky and h == heavy).map(|(name, _, _)| name).next().unwrap()
}

fn first(k: i64) -> Str {
    let names: Vec[Str] = ["one", "two"].to_vec();
    names.iter().skip(k).map(|s| s).next().unwrap()
}

fn main() {
    println(kind(true, false));
    println(kind(false, false));
    println(first(1));
}
"#;

#[test]
fn a_str_copied_out_of_a_list_of_literals_checks_and_runs() {
    let f = program("literals", LITERALS);
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "{out}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "{out}");
    assert_eq!(out, "Bulky\nNeither\ntwo\n");
}

#[test]
fn a_str_viewing_a_string_the_list_keeps_is_still_refused() {
    let f = program(
        "owned",
        r#"fn owned() -> Str {
    let v: Vec[String] = ["a".to_string()].to_vec();
    v.iter().map(|s| s.as_str()).next().unwrap()
}

fn main() {
    println(owned());
}
"#,
    );
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "{out}");
    assert!(out.contains("E0509") && out.contains("`v`"), "{out}");
}

#[test]
fn a_str_copied_out_of_a_list_of_views_of_a_local_is_still_refused() {
    let f = program(
        "viewed",
        r#"fn viewed_local() -> Str {
    let s = "x".to_string();
    let t: Vec[Str] = [s.as_str()].to_vec();
    t.iter().map(|x| x).next().unwrap()
}

fn main() {
    println(viewed_local());
}
"#,
    );
    let (ok, out) = karac(&["check"], &f);
    assert!(!ok, "{out}");
    assert!(out.contains("E0509") && out.contains("`s`"), "{out}");
}
