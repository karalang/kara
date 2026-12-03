//! A computed width or precision in a format spec, a nested hole
//! (`{n:0>{w}}`) or Rust's `w$`, `1$` and `.*`, is not in v1 (design.md §3
//! Format specifiers: a width and a precision are literal numbers). It used
//! to be refused as an unsupported TYPE `{` with a list of radix letters;
//! it is now named as a computed width or precision, with the hand pad to
//! write (B-2026-12-02-201).

use karac::{run_playground, PlaygroundDiagnostic, PlaygroundResult};

fn errors(r: &PlaygroundResult) -> Vec<&PlaygroundDiagnostic> {
    r.diagnostics
        .iter()
        .filter(|d| d.severity == "error")
        .collect()
}

/// The program printing `f"[{hole}]"` with `n = 42`, `w = 5` and `x = 1.5`.
fn program(hole: &str) -> String {
    format!(
        "fn main() {{\n    let n = 42;\n    let w = 5;\n    let x = 1.5;\n    println(f\"[{hole}]\");\n    println(f\"{{w}}\");\n}}\n"
    )
}

/// `hole` is refused with one error on line 5 whose message holds each of `msgs`.
fn refused(hole: &str, msgs: &[&str]) {
    let r = run_playground(&program(hole));
    let errs = errors(&r);
    assert_eq!(errs.len(), 1, "{hole}\n{errs:#?}");
    for msg in msgs {
        assert!(
            errs[0].message.contains(msg),
            "{hole}: {msg}\n{:#?}",
            errs[0]
        );
    }
    assert!(
        !errs[0].message.contains("unsupported type"),
        "{hole}\n{:#?}",
        errs[0]
    );
    assert_eq!(errs[0].line, 5, "{hole}\n{:#?}", errs[0]);
}

#[test]
fn format_computed_width_is_named_with_the_hand_pad() {
    for (hole, part) in [
        ("{n:0>{w}}", "the width `{w}` is computed"),
        ("{n:>{w}}", "the width `{w}` is computed"),
        ("{n:{w}}", "the width `{w}` is computed"),
        ("{n:>w$}", "the width `w$` is computed"),
        ("{n:>1$}", "the width `1$` is computed"),
        ("{n:+0width$}", "the width `width$` is computed"),
    ] {
        refused(
            hole,
            &[
                part,
                "a width is a literal number in v1",
                "\"0\".repeat(n - s.len())",
            ],
        );
    }
}

#[test]
fn format_computed_precision_is_named() {
    for (hole, part) in [
        ("{x:.*}", "the precision `*` is computed"),
        ("{x:.{w}}", "the precision `{w}` is computed"),
        ("{x:>8.p$}", "the precision `p$` is computed"),
        ("{x:.2$}", "the precision `2$` is computed"),
    ] {
        refused(hole, &[part, "a precision is a literal number in v1"]);
    }
}

/// The hand pad the diagnostic names runs, and a literal width, a type
/// letter and a precision still parse as before.
#[test]
fn format_hand_pad_and_literal_specs_still_run() {
    let r = run_playground(&program(
        "{\"0\".repeat(w - f\"{n}\".len())}{n} {n:0>5} {n:x} {x:.2}",
    ));
    assert!(r.ok, "{:#?}", r.diagnostics);
    assert_eq!(r.stdout.concat(), "[00042 00042 2a 1.50]\n5\n");
}
