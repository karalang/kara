//! B-2026-12-02-4: Rust's `split_mut` (and `chunks_mut`, `chunk_by_mut`, and
//! their `r` / `n` / `exact` forms) on a `Vec`, an array or a slice was
//! refused "did you mean 'split_at'?", a read-only index split that leads
//! nowhere near writing through each run. collections.md has only read-only
//! runs and `split_at_mut`'s two halves, so the refusal now says so and
//! names the index-range form. Found writing kata 1861.

use karac::{run_playground, PlaygroundDiagnostic, PlaygroundResult};

fn errors(r: &PlaygroundResult) -> Vec<&PlaygroundDiagnostic> {
    r.diagnostics
        .iter()
        .filter(|d| d.severity == "error")
        .collect()
}

fn program(setup: &str, call: &str) -> String {
    format!(
        "fn main() {{\n    {setup}\n    for run in {call} {{\n        run.sort();\n    }}\n}}\n"
    )
}

#[test]
fn rust_mutable_runs_name_the_index_range_form() {
    for (setup, call, method, base, ty) in [
        (
            "let mut row: Vec[i64] = [3, 0, 1, 2].to_vec();",
            "row.split_mut(|c| c == 0)",
            "split_mut",
            "split",
            "Vec[i64]",
        ),
        (
            "let mut row: Vec[i64] = [3, 0, 1, 2].to_vec();",
            "row.chunks_mut(2)",
            "chunks_mut",
            "chunks",
            "Vec[i64]",
        ),
        (
            "let mut row: Vec[i64] = [3, 0, 1, 2].to_vec();",
            "row.chunks_exact_mut(2)",
            "chunks_exact_mut",
            "chunks",
            "Vec[i64]",
        ),
        (
            "let mut row: Vec[i64] = [3, 0, 1, 2].to_vec();",
            "row.chunk_by_mut(|a, b| a <= b)",
            "chunk_by_mut",
            "chunk_by",
            "Vec[i64]",
        ),
        (
            "let mut row: Vec[i64] = [3, 0, 1, 2].to_vec();",
            "row[1..].split_mut(|c| c == 0)",
            "split_mut",
            "split",
            "Slice[i64]",
        ),
    ] {
        let r = run_playground(&program(setup, call));
        let errs = errors(&r);
        assert_eq!(errs.len(), 1, "{call}\n{errs:#?}");
        let m = &errs[0].message;
        for part in [
            format!("no method '{method}' on type '{ty}'"),
            format!("the library's `{base}` hands out read-only runs"),
            "`split_at_mut`'s two halves".to_string(),
            "`v[start..end].sort()`".to_string(),
        ] {
            assert!(m.contains(&part), "{call}: {part}\n{m}");
        }
        assert!(!m.contains("did you mean"), "{call}\n{m}");
        assert_eq!(errs[0].line, 3, "{call}\n{:#?}", errs[0]);
    }
}

/// The index-range form the message names checks and writes through each
/// run, and the read-only `split` still runs.
#[test]
fn index_range_runs_sort_in_place() {
    let src = "fn main() {
    let mut row: Vec[char] = ['#', '.', '*', '.', '#', '#'].to_vec();
    let mut start = 0;
    for j in 0..=row.len() {
        if j == row.len() or row[j] == '*' {
            row[start..j].sort_by(|a, b| b.cmp(a));
            start = j + 1;
        }
    }
    let s: String = String.from_iter(row.iter().cloned());
    let runs = row.split(|c| c == '*');
    println(f\"{s} {runs.len()}\");
}
";
    let r = run_playground(src);
    assert!(r.ok, "{:#?}", r.diagnostics);
    assert_eq!(r.stdout.concat(), ".#*.## 2\n");
}
