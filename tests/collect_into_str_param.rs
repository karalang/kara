//! A bare `collect()` as `i64.parse`'s argument passed the check and
//! stopped at MIR with E0516 naming the internal `UnsolvedParam("C")`:
//! a `Str` parameter is a view and fixes nothing about what `collect`
//! builds (B-2026-12-04-14). It now gets the cannot-infer diagnostic,
//! with `String.from_iter(it)` as the fix where the items are `char`s.
//! A parameter that does fix the target (`Vec[char]`) is left alone.

use std::process::{Command, Stdio};

fn karac(tag: &str, sub: &str, src: &str) -> (bool, String, String) {
    let path = std::env::temp_dir().join(format!(
        "karac-collect-str-{tag}-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).unwrap();
    if sub == "fix" {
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
    }
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args([sub, path.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let text = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    (
        out.status.success(),
        text,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_collect_into_a_str_parameter_is_refused_with_the_from_iter_fix() {
    let src = "fn show(s: Str) -> i64 { s.len() }\nfn main() {\n    let text = \"abc\";\n    let first = '7';\n    let n = i64.parse(text.chars().map(|_| first).collect()).unwrap_or(0);\n    println(f\"{n} {show(text.chars().collect())}\");\n}\n";
    let (ok, _, err) = karac("check", "check", src);
    assert!(!ok, "check passed: {err}");
    assert!(err.contains("cannot infer type parameter 'C'"), "{err}");
    assert!(err.contains("String.from_iter(it)"), "{err}");
    assert!(!err.contains("UnsolvedParam"), "{err}");

    // The fix names the collection at both calls, and then it runs.
    let (fixed_ok, text, _) = karac("fix", "fix", src);
    let _ = fixed_ok;
    assert!(
        text.contains("i64.parse(String.from_iter(text.chars().map(|_| first)))"),
        "{text}"
    );
    let out = karac::mir::lower::run_source(&text)
        .unwrap_or_else(|e| panic!("{e}\n{text}"))
        .output;
    assert_eq!(out, "777 3\n");
}

#[test]
fn a_collect_into_a_vec_parameter_still_infers() {
    let src = "fn take(v: Vec[char]) -> i64 { v.len() }\nfn main() {\n    let text = \"abc\";\n    println(take(text.chars().collect()));\n}\n";
    let out = karac::mir::lower::run_source(src)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, "3\n");
}
