//! The editor's `source.fixAll` action against `karac fix` over the
//! fix_promises cells (conformance/fix_promises): the action's edit must give
//! the text `karac fix` writes, for every cell (B-2026-12-03-97). Both go
//! through the CLI's passes, the editor's in memory and the CLI's on disk,
//! so this pins the plumbing between them: the path, the lint levels, and
//! the edit's range. At 2026-12-03, applying the per-diagnostic quick fixes
//! instead differed on one cell, library/atomic_ordering_arg, whose
//! `MemoryOrdering` import `karac fix` drops once a fix leaves it unused.

#![allow(clippy::mutable_key_type)]
use kara_lsp::analysis;
use lsp_types::{CodeActionKind, CodeActionOrCommand, Position, Range};
use std::str::FromStr;

/// The text the `source.fixAll` action leaves, or `source` when none is
/// offered.
fn fix_all(source: &str, path: &std::path::Path) -> String {
    let uri = lsp_types::Uri::from_str(&format!(
        "file:///{}",
        path.display().to_string().replace('\\', "/")
    ))
    .unwrap();
    let acts = analysis::code_actions_only(
        source,
        &uri,
        Range::new(Position::new(0, 0), Position::new(0, 0)),
        Some(&[CodeActionKind::SOURCE_FIX_ALL]),
    );
    assert!(acts.len() <= 1, "one fix-all at most: {acts:?}");
    let Some(CodeActionOrCommand::CodeAction(a)) = acts.into_iter().next() else {
        return source.to_string();
    };
    assert_eq!(a.kind, Some(CodeActionKind::SOURCE_FIX_ALL));
    let mut edits: Vec<_> = a
        .edit
        .unwrap()
        .changes
        .unwrap()
        .into_values()
        .flatten()
        .collect();
    assert_eq!(edits.len(), 1, "one whole-file edit");
    let edit = edits.remove(0);
    let index = analysis::LineIndex::new(source);
    let (start, end) = (index.offset(edit.range.start), index.offset(edit.range.end));
    assert_eq!((start, end), (0, source.len()), "the edit covers the file");
    edit.new_text
}

#[test]
fn fix_promises_fix_all_writes_what_karac_fix_writes() {
    let root = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../conformance/fix_promises"
    ));
    let mut cells: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .flat_map(|d| {
            std::fs::read_dir(d.path())
                .unwrap()
                .flatten()
                .map(|e| e.path())
        })
        .filter(|p| p.extension().is_some_and(|e| e == "kara"))
        .collect();
    cells.sort();
    let (mut same, mut changed, mut diff) = (0, 0, Vec::new());
    for cell in &cells {
        let mut src = std::fs::read_to_string(cell).unwrap();
        // A cell's `// flags: -W NAME` turns a lint on; as attributes, the
        // file says so to both sides.
        let attrs: String = src
            .lines()
            .take_while(|l| l.starts_with("//"))
            .filter_map(|l| l.strip_prefix("// flags:"))
            .flat_map(|f| {
                f.split_whitespace()
                    .filter(|w| *w != "-W")
                    .map(|w| format!("#![warn({w})]\n"))
                    .collect::<Vec<_>>()
            })
            .collect();
        src = format!("{attrs}{src}");
        let dir = std::env::temp_dir().join(format!(
            "kara-fixall-{}-{}",
            std::process::id(),
            cell.file_stem().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("main.kara");
        std::fs::write(&p, &src).unwrap();
        let editor = fix_all(&src, &p);
        karac::cli::fix_file_in_place(&p);
        let cli = std::fs::read_to_string(&p).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let rel = cell.strip_prefix(root).unwrap().display().to_string();
        if editor == cli {
            same += 1;
            changed += usize::from(cli != src);
        } else {
            diff.push(format!("{rel}\n--- karac fix\n{cli}\n--- fixAll\n{editor}"));
        }
    }
    assert!(
        diff.is_empty(),
        "{} cell(s) differ:\n{}",
        diff.len(),
        diff.join("\n")
    );
    assert_eq!(same, cells.len());
    // Every cell promises a fix, so a fix-all that offered nothing anywhere
    // would match an unchanged file and pass void.
    assert!(
        changed * 10 >= cells.len() * 9,
        "only {changed} of {same} cells changed"
    );
}

/// The cell the per-diagnostic quick fixes missed: the fix-all drops the
/// `MemoryOrdering` import the deprecated-argument fixes leave unused.
#[test]
fn fix_all_drops_the_import_a_fix_left_unused() {
    let dir = std::env::temp_dir().join(format!("kara-fixall-import-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("main.kara");
    let src = "import std.sync.{Atomic, MemoryOrdering};\n\nfn main() {\n    let c = Atomic.new(0);\n    c.fetch_add(1, MemoryOrdering.SeqCst);\n    println(f\"{c.load()}\");\n}\n";
    std::fs::write(&p, src).unwrap();
    let fixed = fix_all(src, &p);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(fixed.contains("c.fetch_add(1);"), "{fixed}");
    assert!(!fixed.contains("MemoryOrdering"), "{fixed}");
    assert!(
        fixed.contains("import std.sync.{Atomic}") || fixed.contains("import std.sync.Atomic"),
        "{fixed}"
    );
}

/// Asked for quick fixes only, or asked for nothing in particular, the
/// server computes no fix-all; asked for `source`, it offers the fix-all and
/// no quick fix.
#[test]
fn fix_all_answers_only_its_kind() {
    let dir = std::env::temp_dir().join(format!("kara-fixall-only-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("main.kara");
    let src = "fn main() {\n    let count: i64 = 1;\n    println(cout);\n}\n";
    std::fs::write(&p, src).unwrap();
    let uri = lsp_types::Uri::from_str(&format!(
        "file:///{}",
        p.display().to_string().replace('\\', "/")
    ))
    .unwrap();
    let all = Range::new(Position::new(0, 0), Position::new(9, 0));
    let kinds = |only: Option<&[CodeActionKind]>| -> Vec<CodeActionKind> {
        analysis::code_actions_only(src, &uri, all, only)
            .into_iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) => a.kind,
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        kinds(Some(&[CodeActionKind::QUICKFIX])),
        vec![CodeActionKind::QUICKFIX]
    );
    assert_eq!(
        kinds(Some(&[CodeActionKind::SOURCE])),
        vec![CodeActionKind::SOURCE_FIX_ALL]
    );
    // Unasked (a cursor's light bulb), no fix-all is computed.
    assert_eq!(kinds(None), vec![CodeActionKind::QUICKFIX]);
    let _ = std::fs::remove_dir_all(&dir);
}
