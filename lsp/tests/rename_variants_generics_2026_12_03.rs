//! Rename and go-to-definition for enum variants across modules, a name in
//! an import list, and generic parameters, each applied and re-checked.

#![allow(clippy::mutable_key_type)] // `Uri` keys, as `WorkspaceEdit` takes them

use std::collections::HashMap;

use kara_lsp::{analysis, workspace};
use lsp_types::{Position, TextEdit};

fn pos(text: &str, needle: &str, nth: usize) -> Position {
    let at = text.match_indices(needle).nth(nth).unwrap().0;
    let line = text[..at].matches('\n').count();
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    Position::new(line as u32, text[start..at].encode_utf16().count() as u32)
}

fn apply(text: &str, edits: &[TextEdit]) -> String {
    let index = analysis::LineIndex::new(text);
    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            (
                index.offset(e.range.start),
                index.offset(e.range.end),
                e.new_text.as_str(),
            )
        })
        .collect();
    spans.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = text.to_string();
    for (a, b, t) in spans {
        out.replace_range(a..b, t);
    }
    out
}

const UTIL: &str =
    "pub enum Shape {\n    Circle(i64),\n    Empty,\n}\npub fn mk() -> Shape { Shape.Circle(1) }\n";
const MAIN: &str = "import util.{Shape, mk};\nfn main() {\n    let s = mk();\n    match s {\n        Shape.Circle(r) => println(f\"c{r}\"),\n        Shape.Empty => println(\"e\"),\n    }\n    let t = Shape.Empty;\n    match t {\n        Shape.Empty => println(\"E\"),\n        _ => {}\n    }\n}\n";

fn package(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kara-lsp-rv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("kara.toml"), "[package]\nname = \"app\"\n").unwrap();
    std::fs::write(dir.join("src/util.kara"), UTIL).unwrap();
    std::fs::write(dir.join("src/main.kara"), MAIN).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

/// Rename at `needle` of `file`, apply, check both modules, and return
/// (util, main) afterwards.
fn renamed(tag: &str, file: &str, needle: &str, nth: usize, new: &str) -> (String, String) {
    let dir = package(tag);
    let text = if file == "util" { UTIL } else { MAIN };
    let path = dir.join(format!("src/{file}.kara"));
    let changes = workspace::rename(&path, &HashMap::new(), pos(text, needle, nth), new)
        .expect("allowed")
        .expect("renamed across the package");
    for (uri, edits) in &changes {
        let p = analysis::file_path(uri).unwrap();
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, apply(&t, edits)).unwrap();
    }
    let read = |f: &str| {
        let p = dir.join(format!("src/{f}.kara"));
        let t = std::fs::read_to_string(&p).unwrap();
        let errs: Vec<_> = karac::check_source_at(&t, &p)
            .into_iter()
            .filter(|d| d.severity == "error")
            .map(|d| d.message)
            .collect();
        assert!(errs.is_empty(), "{tag}: {f}: {errs:#?}\n{t}");
        t
    };
    let out = (read("util"), read("main"));
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// B-2026-12-03-ENUM: in a module of a package, go-to-definition on a
/// variant of another module's enum went to the enum, and on a unit
/// variant's pattern nowhere, so renaming a variant across modules was
/// refused.
#[test]
fn a_variant_renames_across_modules_from_any_site() {
    for (tag, file, needle, nth, new, old) in [
        ("decl", "util", "Circle", 0, "Round", "Circle"),
        ("pattern", "main", "Circle", 0, "Round", "Circle"),
        ("unit-pattern", "main", "Empty", 2, "Nil", "Empty"),
        ("unit-decl", "util", "Empty", 0, "Nil", "Empty"),
    ] {
        let (util, main) = renamed(tag, file, needle, nth, new);
        assert!(
            !util.contains(old) && !main.contains(old),
            "{tag}:\n{util}\n{main}"
        );
        assert!(util.contains(new) && main.contains(new), "{tag}");
    }
    let dir = package("defs");
    let path = dir.join("src/main.kara");
    for (needle, nth, want) in [
        ("Circle", 0, "Circle"),
        ("Empty", 0, "Empty"),
        ("Empty", 2, "Empty"),
        ("Shape", 2, "Shape"),
    ] {
        let (uri, range) = analysis::definition_site_in(MAIN, Some(&path), pos(MAIN, needle, nth))
            .unwrap_or_else(|| panic!("{needle}#{nth}"));
        assert!(uri.unwrap().as_str().ends_with("/src/util.kara"));
        assert_eq!(range.start, pos(UTIL, want, 0), "{needle}#{nth}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// B-2026-12-03-ENUM: an enum renamed from its declaration, its use, or
/// its name in another module's import list renames every module.
#[test]
fn an_enum_renames_across_modules_from_an_import_list() {
    for (tag, file, needle, nth) in [
        ("e-decl", "util", "Shape", 0),
        ("e-import", "main", "Shape", 0),
        ("e-use", "main", "Shape", 2),
    ] {
        let (util, main) = renamed(tag, file, needle, nth, "Form");
        assert!(
            !util.contains("Shape") && !main.contains("Shape"),
            "{tag}:\n{util}\n{main}"
        );
        assert!(
            main.starts_with("import util.{Form, mk};"),
            "{tag}:\n{main}"
        );
    }
}

/// B-2026-12-03-WHERE: a generic parameter's rename skipped its name in a
/// `where` clause, and the check-before-offer refused it.
#[test]
fn a_generic_parameter_renames_in_its_where_clause() {
    let src = "trait Sh { fn area(self) -> i64; }\nfn pick[T](a: own T, b: own T) -> T where T: Sh { if a.area() > b.area() { a } else { b } }\nfn two[T, U](a: T, b: U) -> i64 where T: Sh, U: Sh { a.area() + b.area() }\n";
    for (needle, nth, want) in [
        (
            "T](a",
            0,
            "fn pick[V](a: own V, b: own V) -> V where V: Sh {",
        ),
        (
            "T: Sh {",
            0,
            "fn pick[V](a: own V, b: own V) -> V where V: Sh {",
        ),
        (
            "U](a",
            0,
            "fn two[T, V](a: T, b: V) -> i64 where T: Sh, V: Sh {",
        ),
        (
            "U: Sh {",
            0,
            "fn two[T, V](a: T, b: V) -> i64 where T: Sh, V: Sh {",
        ),
    ] {
        let edits = analysis::rename(src, pos(src, needle, nth), "V")
            .unwrap()
            .expect("renamed");
        let out = apply(src, &edits);
        assert!(out.contains(want), "{needle}:\n{out}");
        assert!(
            karac::check_source(&out)
                .iter()
                .all(|d| d.severity != "error"),
            "{out}"
        );
    }
}

/// B-2026-12-03-GEN: a struct's and its impl's parameters renamed apart
/// (`struct Box2[U]`, `impl[T: Sh] Box2[T]`) still check, so renaming
/// either is offered.
#[test]
fn a_struct_s_or_impl_s_parameter_renames_alone() {
    let src = "trait Sh { fn area(self) -> i64; }\nstruct A { w: i64 }\nimpl Sh for A { fn area(self) -> i64 { self.w } }\nstruct Box2[T] { v: T }\nimpl[T: Sh] Box2[T] { fn get(self) -> i64 { self.v.area() } }\nfn main() {\n    let b = Box2 { v: A { w: 5 } };\n    println(f\"{b.get()}\");\n}\n";
    for (needle, nth, want) in [
        ("T] { v", 0, "struct Box2[U] { v: U }\nimpl[T: Sh] Box2[T]"),
        ("T: Sh]", 0, "struct Box2[T] { v: T }\nimpl[U: Sh] Box2[U]"),
    ] {
        let edits = analysis::rename(src, pos(src, needle, nth), "U")
            .unwrap()
            .expect("renamed");
        let out = apply(src, &edits);
        assert!(out.contains(want), "{needle}:\n{out}");
        let errs: Vec<_> = karac::check_source(&out)
            .into_iter()
            .filter(|d| d.severity == "error")
            .collect();
        assert!(errs.is_empty(), "{needle}: {errs:#?}");
    }
}
