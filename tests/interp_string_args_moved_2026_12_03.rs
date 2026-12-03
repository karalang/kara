//! B-2026-12-02-263: the interpreter's `String` methods read their
//! arguments' text in place. They copied every string argument, so a loop of
//! `s[a..b]` over a long string was quadratic in its length: 300k chars took
//! 2.4 s and 600k 9.5 s, against 0.22 s compiled.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

fn scratch(name: &str, src: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-string-args-moved-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    (dir, file)
}

/// The program's stdout under the interpreter, and how long it took.
fn interp(name: &str, src: &str) -> (String, Duration) {
    let (dir, file) = scratch(name, src);
    let start = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&file)
        .output()
        .unwrap();
    let took = start.elapsed();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (String::from_utf8_lossy(&out.stdout).to_string(), took)
}

/// 200k three-char slices of a string `len` long.
fn slices(len: usize) -> String {
    format!(
        r#"
fn main() {{
    let s = "ab".repeat({half});
    let mut total = 0;
    let mut i = 0;
    while i < 200000 {{
        let at = (i * 7) % ({len} - 3);
        total += s[at..at + 3].len();
        i += 1;
    }}
    println(f"{{total}}");
}}
"#,
        half = len / 2
    )
}

/// The same number of slices costs about the same over a long string as
/// over a short one; copying the string made the long one many times
/// slower.
#[test]
fn a_string_slice_costs_what_it_reads() {
    let (short, short_took) = interp("short", &slices(16));
    let (long, long_took) = interp("long", &slices(1_600_000));
    assert_eq!(short, "600000\n");
    assert_eq!(long, "600000\n");
    assert!(
        long_took < short_took * 3 + Duration::from_secs(1),
        "200k slices took {long_took:?} over 1.6M chars, {short_took:?} over 16"
    );
}

/// The text goes back where it came from: a method given the same string
/// twice, through a reference and by its box, sees it both times, and the
/// string is whole afterwards.
#[test]
fn a_string_method_leaves_its_arguments_whole() {
    let (out, _) = interp(
        "whole",
        r#"
fn first_word(s: ref String) -> String {
    match s.find(" ") {
        Some(i) => s[0..i].to_string(),
        None => s.clone(),
    }
}
fn main() {
    let s = "hello world".to_string();
    println(f"{s.contains(s)} {s.starts_with(s)} {s.replace(s, "x")}");
    println(f"{first_word(s)} {s}");
    let t = s.clone();
    println(f"{s.cmp(t) == Ordering.Equal} {t.len()} {s[6..11]} {s}");
}
"#,
    );
    assert_eq!(
        out,
        "true true x\nhello hello world\ntrue 11 world hello world\n"
    );
}
