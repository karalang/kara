//! B-2026-12-03-62: `sort_by`, `sort_by_key` and `retain` on a `Vec[Str]` hand
//! the closure each element by `ref`, and a shared reference to a `str` is
//! the view's two words themselves. The compiled backends handed it a
//! one-word slot holding the element's address, so the closure read the
//! address as the text's start and whatever followed the slot as its
//! length: `w.len()` saw 0, `w.chars().last()` saw `None`, a sort left the
//! vector as it was and `retain` kept nothing, while the MIR interpreter
//! got them right. Kata 1859 (Sorting the Sentence) sorted its words by
//! their last character.
#![cfg(feature = "llvm")]

mod common;

use std::process::Command;

/// The program's stdout from `karac <cmd> main.kara`, after `karac check`
/// accepted it; `None` when the compiled backend cannot link.
fn checked_and_run(name: &str, src: &str, cmd: &str) -> Option<String> {
    let dir = std::env::temp_dir().join(format!(
        "karac-k1859-str-elem-{name}-{cmd}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let karac = env!("CARGO_BIN_EXE_karac");
    let check = Command::new(karac)
        .arg("check")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{name}: check: {}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let out = Command::new(karac).arg(cmd).arg(&file).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    // Only a failed link may skip: `link_or_skip` fails a refusal, a runtime
    // error or a sanitizer report as the program's own (B-2026-11-21-8).
    if cmd != "__mir-run" {
        common::link_or_skip(if out.status.success() {
            Ok(())
        } else {
            Err(err.clone())
        })?;
    }
    assert!(out.status.success(), "{name}: {cmd}: {err}");
    Some(String::from_utf8(out.stdout).unwrap())
}

fn runs_everywhere(name: &str, src: &str, want: &str) {
    for cmd in ["__mir-run", "__mir-llvm-run", "__mir-llvm-asan"] {
        if let Some(out) = checked_and_run(name, src, cmd) {
            assert_eq!(out, want, "{name}: {cmd}\n{src}");
        }
    }
}

#[test]
fn sort_by_key_and_sort_by_on_a_vec_of_str_see_the_text() {
    runs_everywhere(
        "sort",
        "fn main() {\n\
         let s = \"is2 sentence4 This1 a3\".to_string();\n\
         let mut words: Vec[Str] = s.split(\" \").collect();\n\
         words.sort_by_key(|w| w.chars().last().unwrap());\n\
         let mut by_len: Vec[Str] = [\"bb\", \"a\", \"ccc\"].to_vec();\n\
         by_len.sort_by(|x, y| y.len().cmp(x.len()));\n\
         let mut typed: Vec[Str] = [\"is2\", \"sentence4\", \"a3\"].to_vec();\n\
         typed.sort_by_key(|w: ref Str| w.len());\n\
         println(f\"{words.join(\" \")} | {by_len.join(\" \")} | {typed.join(\" \")}\");\n\
         }\n",
        "This1 is2 a3 sentence4 | ccc bb a | a3 is2 sentence4\n",
    );
}

#[test]
fn retain_on_a_vec_of_str_sees_the_text() {
    runs_everywhere(
        "retain",
        "fn main() {\n\
         let mut a: Vec[Str] = [\"is2\", \"sentence4\", \"This1\", \"a3\"].to_vec();\n\
         a.retain(|w| w.len() > 2);\n\
         let mut b: Vec[Str] = [\"ab\", \"ba\", \"aa\"].to_vec();\n\
         b.retain(|w| w.starts_with(\"a\"));\n\
         println(f\"{a.join(\" \")} | {b.join(\" \")}\");\n\
         }\n",
        "is2 sentence4 This1 | ab aa\n",
    );
}
