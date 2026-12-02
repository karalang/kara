//! B-2026-12-02-233 — `concat()` on a list whose element type is still an
//! integer or float literal's (`let v = [1, 2, 3]; v.concat()`) is the
//! deprecated `Display` join, as `Vec[i64]`'s is: it warns with the
//! `join("")` fix. A list of string literals is text and stays clean.

use std::process::{Command, Stdio};

fn check_json(tag: &str, src: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "karac-concat-lit-{tag}-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["check", "--output=json", path.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let _ = std::fs::remove_file(&path);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

const DEPRECATED: &str = "`concat()` joining the elements' `Display` forms is deprecated";

#[test]
fn concat_of_unannotated_int_and_float_literals_is_deprecated_with_a_join_fix() {
    let json = check_json(
        "num",
        "fn main() {
    let v = [1, 2, 3];
    println(v.concat());
    println(f\"{[1.5, 2.0].concat()}\");
}
",
    );
    assert_eq!(json.matches(DEPRECATED).count(), 2, "{json}");
    assert_eq!(
        json.matches("\"text\":\"join(\\\"\\\")\"").count(),
        2,
        "{json}"
    );
}

#[test]
fn concat_of_string_literals_stays_clean() {
    let json = check_json(
        "str",
        "fn main() {
    let v = [\"a\", \"b\"];
    println(v.concat());
    println([\"c\".to_string(), \"d\".to_string()].concat());
}
",
    );
    assert!(json.contains("\"diagnostics\":[]"), "{json}");
}
