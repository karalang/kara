//! B-2026-12-03-96: renaming a module (`import geo.shapes;` /
//! `shapes.area()`) renames its file, every import of it and every
//! qualified use through such an import, as one workspace edit; it is
//! refused, with the reason, where it would leave something on the old name.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use kara_lsp::workspace;
use lsp_types::{DocumentChangeOperation, DocumentChanges, OneOf, Position, ResourceOp};

const SHAPES: &str = "pub fn area(w: i64, h: i64) -> i64 { w * h }\n";
const MAIN: &str = "import geo.shapes;\nimport geo.shapes.area;\n\nfn main() {\n    let a = shapes.area(2, 3);\n    println(f\"{a} {area(1, 4)}\");\n}\n";

fn package(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kara-lsp-modrename-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("kara.toml"), "[package]\nname = \"app\"\n").unwrap();
    for (path, text) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    std::fs::canonicalize(dir).unwrap()
}

fn pos(text: &str, needle: &str) -> Position {
    let at = text.find(needle).unwrap();
    let line = text[..at].matches('\n').count();
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    Position::new(line as u32, text[start..at].encode_utf16().count() as u32)
}

/// Applies the edit to the package on disk: each file's text edits, then
/// the file rename. Returns the rename's (old, new) paths.
fn apply(edit: lsp_types::WorkspaceEdit) -> (PathBuf, PathBuf) {
    let Some(DocumentChanges::Operations(ops)) = edit.document_changes else {
        panic!("document changes expected");
    };
    let mut renamed = None;
    for op in ops {
        match op {
            DocumentChangeOperation::Edit(e) => {
                assert!(renamed.is_none(), "text edits come before the rename");
                let path = kara_lsp::analysis::file_path(&e.text_document.uri).unwrap();
                let text = std::fs::read_to_string(&path).unwrap();
                let index = kara_lsp::analysis::LineIndex::new(&text);
                let mut spans: Vec<(usize, usize, String)> = e
                    .edits
                    .into_iter()
                    .map(|x| match x {
                        OneOf::Left(t) => (
                            index.offset(t.range.start),
                            index.offset(t.range.end),
                            t.new_text,
                        ),
                        OneOf::Right(a) => (
                            index.offset(a.text_edit.range.start),
                            index.offset(a.text_edit.range.end),
                            a.text_edit.new_text,
                        ),
                    })
                    .collect();
                spans.sort_by_key(|s| std::cmp::Reverse(s.0));
                let mut out = text.clone();
                for (a, b, t) in spans {
                    out.replace_range(a..b, &t);
                }
                std::fs::write(&path, out).unwrap();
            }
            DocumentChangeOperation::Op(ResourceOp::Rename(r)) => {
                let old = kara_lsp::analysis::file_path(&r.old_uri).unwrap();
                let new = kara_lsp::analysis::file_path(&r.new_uri).unwrap();
                std::fs::rename(&old, &new).unwrap();
                renamed = Some((old, new));
            }
            other => panic!("unexpected operation {other:?}"),
        }
    }
    renamed.expect("a file rename")
}

fn errors(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for f in ["src/main.kara", "src/geo/forms.kara", "src/geo/shapes.kara"] {
        let p = dir.join(f);
        if let Ok(text) = std::fs::read_to_string(&p) {
            out.extend(
                karac::check_source_at(&text, &p)
                    .into_iter()
                    .filter(|d| d.severity == "error")
                    .map(|d| format!("{f}: {}", d.message)),
            );
        }
    }
    out
}

#[test]
fn renaming_a_module_at_its_import_renames_its_file_and_every_use() {
    let dir = package(
        "import",
        &[("src/geo/shapes.kara", SHAPES), ("src/main.kara", MAIN)],
    );
    assert!(errors(&dir).is_empty(), "{:?}", errors(&dir));
    let edit = workspace::rename_module(
        &dir.join("src/main.kara"),
        &HashMap::new(),
        pos(MAIN, "shapes;"),
        "forms",
        true,
    )
    .expect("offered")
    .expect("a module");
    let (old, new) = apply(edit);
    assert!(old.ends_with("src/geo/shapes.kara"), "{old:?}");
    assert!(new.ends_with("src/geo/forms.kara"), "{new:?}");
    let main = std::fs::read_to_string(dir.join("src/main.kara")).unwrap();
    assert_eq!(
        main,
        MAIN.replace("geo.shapes", "geo.forms")
            .replace("shapes.area(2", "forms.area(2")
    );
    assert!(errors(&dir).is_empty(), "{:?}", errors(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn renaming_a_module_at_a_qualified_use_is_the_same_rename() {
    let dir = package(
        "use",
        &[("src/geo/shapes.kara", SHAPES), ("src/main.kara", MAIN)],
    );
    let edit = workspace::rename_module(
        &dir.join("src/main.kara"),
        &HashMap::new(),
        pos(MAIN, "shapes.area(2"),
        "forms",
        true,
    )
    .expect("offered")
    .expect("a module");
    apply(edit);
    assert!(dir.join("src/geo/forms.kara").is_file());
    assert!(!dir.join("src/geo/shapes.kara").exists());
    assert!(errors(&dir).is_empty(), "{:?}", errors(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name that is no module (a function, a directory segment) is left to
/// the other renames.
#[test]
fn a_name_that_is_no_module_file_is_not_a_module_rename() {
    let dir = package(
        "none",
        &[("src/geo/shapes.kara", SHAPES), ("src/main.kara", MAIN)],
    );
    for needle in ["geo.shapes;", "area(1"] {
        let r = workspace::rename_module(
            &dir.join("src/main.kara"),
            &HashMap::new(),
            pos(MAIN, needle),
            "other",
            true,
        );
        assert!(matches!(r, Ok(None)), "{needle}: {r:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn refused(tag: &str, files: &[(&str, &str)], can_rename_files: bool) -> String {
    let dir = package(tag, files);
    let r = workspace::rename_module(
        &dir.join("src/main.kara"),
        &HashMap::new(),
        pos(MAIN, "shapes;"),
        "forms",
        can_rename_files,
    );
    assert!(
        dir.join("src/geo/shapes.kara").is_file(),
        "nothing is renamed"
    );
    let _ = std::fs::remove_dir_all(&dir);
    match r {
        Err(why) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_module_with_a_test_sibling_is_refused() {
    let why = refused(
        "test-sibling",
        &[
            ("src/geo/shapes.kara", SHAPES),
            (
                "src/geo/shapes_test.kara",
                "test \"area\" {\n    assert(area(2, 3) == 6);\n}\n",
            ),
            ("src/main.kara", MAIN),
        ],
        true,
    );
    assert!(why.contains("shapes_test.kara"), "{why}");
}

#[test]
fn a_module_of_a_library_package_is_refused() {
    let why = refused(
        "library",
        &[
            ("src/geo/shapes.kara", SHAPES),
            ("src/lib.kara", "pub fn get() -> i64 { 1 }\n"),
            ("src/main.kara", MAIN),
        ],
        true,
    );
    assert!(why.contains("library package"), "{why}");
    assert!(why.contains("depend on"), "{why}");
}

#[test]
fn a_client_that_cannot_rename_files_is_told_why() {
    let why = refused(
        "no-file-rename",
        &[("src/geo/shapes.kara", SHAPES), ("src/main.kara", MAIN)],
        false,
    );
    assert!(why.contains("resourceOperations"), "{why}");
}

#[test]
fn a_new_name_that_is_taken_is_refused() {
    let why = refused(
        "taken",
        &[
            ("src/geo/shapes.kara", SHAPES),
            ("src/geo/forms.kara", "pub fn f() -> i64 { 1 }\n"),
            ("src/main.kara", MAIN),
        ],
        true,
    );
    assert!(why.contains("collide"), "{why}");
}
