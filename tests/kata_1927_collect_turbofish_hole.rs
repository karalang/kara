//! Kata 1927 built each half of a string read backwards in an f-string
//! hole: `f"{s.chars().rev().collect::<String>()}x"`. A hole formats any
//! type, so nothing there fixes what `collect` builds, and the turbofish's
//! plain deletion left a `collect()` with E0238 and no fix
//! (B-2026-12-02-218). A `collect` that is a whole statement — a hole is
//! re-parsed as one — now gets the `from_iter` rewrite the equality and
//! method-argument positions get. A `let` binding keeps the annotated
//! binding.

use std::process::{Command, Stdio};

/// `src` after `karac fix` until nothing changes, and its `check` stderr.
fn fixed(tag: &str, src: &str) -> (String, String) {
    let path =
        std::env::temp_dir().join(format!("karac-kata1927-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    for _ in 0..6 {
        let before = std::fs::read_to_string(&path).unwrap();
        let _ = Command::new(env!("CARGO_BIN_EXE_karac"))
            .args(["fix", path.to_str().unwrap()])
            .stdin(Stdio::null())
            .output()
            .expect("karac");
        if std::fs::read_to_string(&path).unwrap() == before {
            break;
        }
    }
    let check = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["check", path.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let out = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    (out, String::from_utf8_lossy(&check.stderr).into_owned())
}

#[test]
fn a_collect_that_is_a_whole_hole_or_statement_names_its_collection() {
    let src = "fn main() {\n    let s = \"abc\";\n    println(f\"{s.chars().rev().collect::<String>()}x\");\n    s.chars().collect::<Vec<char>>();\n    let v = s.chars().collect::<String>();\n    println(f\"{v}\");\n}\n";
    let (text, check) = fixed("hole", src);
    for want in [
        "f\"{String.from_iter(s.chars().rev())}x\"",
        "Vec[char].from_iter(s.chars());",
        "let v: String = s.chars().collect();",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    assert!(
        check.contains("All checks passed") || check.is_empty(),
        "{check}"
    );
    let out = karac::mir::lower::run_source(&text)
        .unwrap_or_else(|e| panic!("{e}\n{text}"))
        .output;
    assert_eq!(out, "cbax\nabc\n");
}
