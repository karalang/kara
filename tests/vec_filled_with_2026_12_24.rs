//! B-2026-12-24-12: `Vec.filled_with(n, f)` is not a constructor;
//! `Vec.from_fn(n, |i| ...)` is, with `|_|` for a nullary generator.
//! The diagnostic names it, help-only with no Mend fix.

fn fixed(src: &str) -> String {
    let mut edits: Vec<karac::SourceFix> = karac::check_source(src)
        .into_iter()
        .flat_map(|d| d.fixes)
        .collect();
    edits.sort_by_key(|e| std::cmp::Reverse(e.offset));
    let mut out = src.to_string();
    for e in edits {
        out.replace_range(e.offset..e.offset + e.length, &e.replacement);
    }
    out
}

fn messages(src: &str) -> Vec<String> {
    karac::check_source(src)
        .into_iter()
        .filter(|d| d.severity == "error")
        .map(|d| d.message)
        .collect()
}

#[test]
fn vec_filled_with_is_named_and_fixed_to_from_fn() {
    let src = "fn main() {\n    let v: Vec[i64] = Vec.filled_with(3, || 7);\n    let w: Vec[i64] = Vec.filled_with(4, |i| i * i);\n    println(f\"{v} {w}\");\n}\n";
    let said = messages(src);
    assert_eq!(said.len(), 2, "one error per call: {said:?}");
    assert!(
        said.iter().all(
            |m| m.contains("no associated function 'filled_with' on type 'Vec'")
                && m.contains("Vec.from_fn(n, |i| ...)")
        ),
        "{said:?}"
    );
    assert!(
        said.iter()
            .any(|m| m.contains("write `Vec.from_fn(3, |_| 7)`")),
        "{said:?}"
    );
    assert_eq!(fixed(src), src, "help-only: no destructive Mend fix");
    let out = "fn main() {\n    let v: Vec[i64] = Vec.from_fn(3, |_| 7);\n    let w: Vec[i64] = Vec.from_fn(4, |i| i * i);\n    println(f\"{v} {w}\");\n}\n";
    assert!(
        messages(out).is_empty(),
        "the fixed source checks clean:\n{out}"
    );
    let run = karac::mir::lower::run_source(out).unwrap_or_else(|e| panic!("build: {e}"));
    assert_eq!(run.output, "[7, 7, 7] [0, 1, 4, 9]\n");
}

#[test]
fn vec_filled_with_wrong_arity_and_nonclosure_stay_help_only() {
    for src in [
        "fn main() {\n    let v: Vec[i64] = Vec.filled_with(3);\n}\n",
        "fn main() {\n    let v: Vec[i64] = Vec.filled_with(3, 7);\n}\n",
    ] {
        let said = messages(src);
        assert!(
            said.iter()
                .any(|m| m.contains("filled_with") && !m.contains("write `Vec.from_fn(3, 7)`")),
            "{src}: {said:?}"
        );
        assert_eq!(fixed(src), src, "no Mend fix for {src}");
    }
}
