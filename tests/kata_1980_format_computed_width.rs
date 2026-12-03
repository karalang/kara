//! B-2026-12-02-230: `format!("{:0width$b}", v, width = n)` and
//! `format!("{:0>1$}", v, n)` (a computed width, which no f-string holds in
//! v1: design.md §3 Format specifiers) were refused with "write an
//! f-string", advice that cannot be followed, and `karac fix` declined them
//! with no word on why. They now get the message an f-string's `{v:0>{n}}`
//! gets (B-2026-12-02-201): the width is computed, a width is a literal
//! number in v1, and the pad written by hand. Found writing kata 1980.

use karac::{run_playground, PlaygroundDiagnostic, PlaygroundResult};
use std::process::{Command, Stdio};

fn errors(r: &PlaygroundResult) -> Vec<&PlaygroundDiagnostic> {
    r.diagnostics
        .iter()
        .filter(|d| d.severity == "error")
        .collect()
}

fn program(call: &str) -> String {
    format!("fn main() {{\n    let v = 5;\n    let n = 8;\n    let p = 2;\n    {call};\n}}\n")
}

fn refused(call: &str, msgs: &[&str]) {
    let r = run_playground(&program(call));
    let errs = errors(&r);
    assert_eq!(errs.len(), 1, "{call}\n{errs:#?}");
    for msg in msgs {
        assert!(
            errs[0].message.contains(msg),
            "{call}: {msg}\n{:#?}",
            errs[0]
        );
    }
    assert!(
        !errs[0].message.contains("write an f-string, `f"),
        "{call}\n{:#?}",
        errs[0]
    );
    assert_eq!(errs[0].line, 5, "{call}\n{:#?}", errs[0]);
}

#[test]
fn format_macro_computed_width_names_the_literal_width_rule() {
    for (call, part) in [
        (
            "let a = format!(\"{:0width$b}\", v, width = n)",
            "the width `width$` is computed",
        ),
        (
            "let b = format!(\"{:0>1$}\", v, n)",
            "the width `1$` is computed",
        ),
        (
            "let b = format!(\"bits {} {:>w$}\", v, v, w = n)",
            "the width `w$` is computed",
        ),
        (
            "println!(\"{:0width$b}\", v, width = n)",
            "the width `width$` is computed",
        ),
    ] {
        refused(
            call,
            &[
                "Kāra has no macros",
                part,
                "a width is a literal number in v1",
                "\"0\".repeat(n - s.len())",
            ],
        );
    }
}

#[test]
fn format_macro_computed_precision_names_the_literal_precision_rule() {
    for (call, part) in [
        (
            "let a = format!(\"{:.*}\", p, 1.5)",
            "the precision `*` is computed",
        ),
        (
            "let a = format!(\"{:.p$}\", 1.5, p = p)",
            "the precision `p$` is computed",
        ),
        (
            "print!(\"{:.1$}\", 1.5, p)",
            "the precision `1$` is computed",
        ),
    ] {
        refused(
            call,
            &[
                "Kāra has no macros",
                part,
                "a precision is a literal number in v1",
            ],
        );
    }
}

/// A literal width keeps its f-string advice and its fix.
#[test]
fn format_macro_literal_width_still_rewrites() {
    let src = program("let c = format!(\"{:06b}\", v)");
    let r = run_playground(&src);
    let errs = errors(&r);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert!(
        errs[0].message.contains("write an f-string, `f"),
        "{:#?}",
        errs[0]
    );

    let path = std::env::temp_dir().join(format!("karac-k230-{}.kara", std::process::id()));
    std::fs::write(&path, &src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["fix", path.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let fixed = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fixed.contains("let c = f\"{v:06b}\";"), "{fixed}");
}
