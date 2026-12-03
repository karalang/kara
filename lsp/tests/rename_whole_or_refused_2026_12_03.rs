//! A rename edits every site of the name or is refused, never part of them:
//! across modules, a shadowed local, a field through a reference, a method
//! called through a trait, and a file that does not parse.

#![allow(clippy::mutable_key_type)] // `Uri` keys, as `WorkspaceEdit` takes them

use std::collections::HashMap;

use kara_lsp::{analysis, workspace};
use lsp_types::{Position, TextEdit};

fn pos(text: &str, needle: &str, nth: usize, off: usize) -> Position {
    let at = text.match_indices(needle).nth(nth).unwrap().0 + off;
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

fn package(tag: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kara-lsp-rn3-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("kara.toml"), "[package]\nname = \"app\"\n").unwrap();
    for (name, text) in files {
        std::fs::write(dir.join("src").join(name), text).unwrap();
    }
    std::fs::canonicalize(dir).unwrap()
}

/// Rename in a package, apply every edit to disk, and return each file's
/// text afterwards; every module must still check.
fn rename_in_package(
    dir: &std::path::Path,
    file: &str,
    at: Position,
    new: &str,
) -> HashMap<String, String> {
    let path = dir.join("src").join(file);
    let changes = workspace::rename(&path, &HashMap::new(), at, new)
        .expect("allowed")
        .expect("renamed across the package");
    for (uri, edits) in &changes {
        let p = analysis::file_path(uri).unwrap();
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, apply(&t, edits)).unwrap();
    }
    let mut out = HashMap::new();
    for f in std::fs::read_dir(dir.join("src")).unwrap() {
        let p = f.unwrap().path();
        let t = std::fs::read_to_string(&p).unwrap();
        let errs: Vec<_> = karac::check_source_at(&t, &p)
            .into_iter()
            .filter(|d| d.severity == "error")
            .map(|d| d.message)
            .collect();
        assert!(errs.is_empty(), "{}: {errs:#?}\n{t}", p.display());
        out.insert(p.file_name().unwrap().to_string_lossy().into_owned(), t);
    }
    out
}

const SH_UTIL: &str = "pub trait Sh { fn area(self) -> i64; }
pub struct A { pub w: i64 }
pub struct B { pub h: i64 }
impl Sh for A { fn area(self) -> i64 { self.w } }
impl Sh for B { fn area(self) -> i64 { self.h * 2 } }
";

const SH_MAIN: &str = "import util.{Sh, A, B};
fn tot[T: Sh](t: T) -> i64 { t.area() }
fn main() {
    let a = A { w: 3 };
    let b = B { h: 4 };
    println(f\"{a.area()} {tot(b)}\");
}
";

/// B-2026-12-03-66: renaming a trait method at an impl in a package edited
/// the trait and its impls and left every call in the other modules on the
/// old name, and the rename was offered. From the trait, an impl or a call,
/// it now renames every module.
#[test]
fn renaming_a_trait_method_in_a_package_edits_every_module() {
    for (tag, file, text, needle, nth) in [
        ("decl", "util.kara", SH_UTIL, "area", 0),
        ("impl", "util.kara", SH_UTIL, "area", 1),
        ("call", "main.kara", SH_MAIN, "area()", 1),
    ] {
        let dir = package(
            &format!("sh-{tag}"),
            &[("util.kara", SH_UTIL), ("main.kara", SH_MAIN)],
        );
        let after = rename_in_package(&dir, file, pos(text, needle, nth, 0), "size");
        for (f, t) in &after {
            assert!(!t.contains("area"), "{tag}: {f} keeps the old name:\n{t}");
        }
        assert_eq!(after["main.kara"].matches("size()").count(), 2, "{tag}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// B-2026-12-03-66: the one-document rename a package falls back to is
/// checked against the whole package, so edits that rename a name in one
/// module and leave another module on the old one are refused.
#[test]
fn a_one_module_rename_that_breaks_another_module_is_refused() {
    let dir = package("one", &[("util.kara", SH_UTIL), ("main.kara", SH_MAIN)]);
    let path = dir.join("src/util.kara");
    // Every `area` in util, none in main.
    let edits: Vec<TextEdit> = SH_UTIL
        .match_indices("area")
        .map(|(i, _)| {
            let index = analysis::LineIndex::new(SH_UTIL);
            TextEdit {
                range: index.range(i, 4),
                new_text: "size".into(),
            }
        })
        .collect();
    let why = workspace::checked_single_file(SH_UTIL, Some(&path), &HashMap::new(), &edits, "size")
        .expect_err("refused");
    assert!(
        why.contains("package") && why.contains("main.kara"),
        "{why}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

const ONE: &str = "trait Sh { fn area(self) -> i64; }
struct A { w: i64 }
impl Sh for A { fn area(self) -> i64 { self.w } }
fn tot[T: Sh](t: T) -> i64 { t.area() }
fn imp(t: impl Sh) -> i64 { t.area() }
fn whr[T](t: T) -> i64 where T: Sh { t.area() }
fn dynt(s: ref dyn Sh) -> i64 { s.area() }
fn main() {
    let a = A { w: 3 };
    println(f\"{a.area()} {tot(a)} {imp(a)} {whr(a)} {dynt(a)}\");
}
";

/// B-2026-12-03-65: a call through a bound (`T: Sh`, `impl Sh`, a `where`
/// clause) was no site of the trait's method, so every rename of it was
/// refused, and go-to-definition on it, or on a call through `dyn Sh`, went
/// nowhere.
#[test]
fn a_call_through_a_bound_is_a_site_of_the_trait_s_method() {
    for (needle, nth) in [("area", 0), ("area", 1), ("t.area", 0), ("s.area", 0)] {
        let off = if needle.contains('.') { 2 } else { 0 };
        let edits = analysis::rename(ONE, pos(ONE, needle, nth, off), "size")
            .expect("a name")
            .expect("renamed");
        let out = apply(ONE, &edits);
        assert!(!out.contains("area"), "{needle}#{nth}:\n{out}");
        assert_eq!(out.matches("size").count(), 7, "{needle}#{nth}:\n{out}");
    }
    let decl = pos(ONE, "area", 0, 0);
    for (needle, nth) in [("t.area", 0), ("t.area", 1), ("t.area", 2), ("s.area", 0)] {
        let def = analysis::definition(ONE, pos(ONE, needle, nth, 2)).expect(needle);
        assert_eq!(def.start, decl, "{needle}#{nth}");
    }
}

/// B-2026-12-03-67: in a module of a package, go-to-definition on a field
/// named in a struct literal of another module's struct went to the
/// struct, so renaming the field skipped the literal and was refused.
#[test]
fn a_pub_field_renames_across_modules_with_its_literals() {
    let util = "pub struct P { pub x: i64, pub y: i64 }\npub fn mk() -> P { P { x: 1, y: 2 } }\n";
    let main = "import util.{P, mk};\nfn get(p: ref P) -> i64 { p.x }\nfn main() {\n    let p = mk();\n    let q = P { x: 5, y: 6 };\n    println(f\"{p.x} {get(q)} {q.y}\");\n}\n";
    let dir = package("field", &[("util.kara", util), ("main.kara", main)]);
    let def = analysis::definition_site_in(
        main,
        Some(&dir.join("src/main.kara")),
        pos(main, "x: 5", 0, 0),
    )
    .expect("a definition");
    assert!(def.0.unwrap().as_str().ends_with("/src/util.kara"));
    assert_eq!(def.1.start, pos(util, "x: i64", 0, 0));
    for (file, text, needle, off) in [
        ("util.kara", util, "x: i64", 0),
        ("main.kara", main, "p.x }", 2),
    ] {
        let _ = std::fs::write(dir.join("src/util.kara"), util);
        let _ = std::fs::write(dir.join("src/main.kara"), main);
        let after = rename_in_package(&dir, file, pos(text, needle, 0, off), "xx");
        assert_eq!(after["main.kara"].matches("xx").count(), 3, "{file}");
        assert_eq!(after["util.kara"].matches("xx").count(), 2, "{file}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A shadowed local renames only its own binding's sites.
#[test]
fn a_shadowed_local_renames_only_its_own_sites() {
    let src = "fn main() {\n    let x = 1;\n    let y = x + 10;\n    let x = x * 2;\n    if true {\n        let x = 100;\n        println(f\"{x}\");\n    }\n    println(f\"{x} {y}\");\n}\n";
    for (needle, nth, off, want) in [
        (
            "x = 1",
            0,
            0,
            "    let z = 1;\n    let y = z + 10;\n    let x = z * 2;",
        ),
        ("x = x", 0, 0, "    let z = x * 2;"),
        (
            "x = 100",
            0,
            0,
            "        let z = 100;\n        println(f\"{z}\");",
        ),
        ("{x} {y}", 0, 1, "    println(f\"{z} {y}\");"),
    ] {
        let edits = analysis::rename(src, pos(src, needle, nth, off), "z")
            .unwrap()
            .expect("renamed");
        let out = apply(src, &edits);
        assert!(out.contains(want), "{needle}:\n{out}");
        assert_eq!(out.matches('z').count(), edits.len(), "{needle}:\n{out}");
    }
}

/// A field renamed through `ref` and `mut ref` access, a shorthand literal
/// and a pattern, from any of its sites.
#[test]
fn a_field_through_a_reference_renames_every_site() {
    let src = "struct P { x: i64 }\nfn get(p: ref P) -> i64 { p.x }\nfn bump(p: mut ref P) { p.x = p.x + 1; }\nfn main() {\n    let x = 7;\n    let mut p = P { x };\n    bump(mut p);\n    let P { x: got } = p;\n    println(f\"{get(p)} {got}\");\n}\n";
    let want = "struct P { val: i64 }\nfn get(p: ref P) -> i64 { p.val }\nfn bump(p: mut ref P) { p.val = p.val + 1; }\nfn main() {\n    let x = 7;\n    let mut p = P { val: x };\n    bump(mut p);\n    let P { val: got } = p;\n    println(f\"{get(p)} {got}\");\n}\n";
    for (needle, off) in [("x: i64", 0), ("p.x }", 2), ("p.x =", 2), ("x: got", 0)] {
        let edits = analysis::rename(src, pos(src, needle, 0, off), "val")
            .unwrap()
            .expect("renamed");
        assert_eq!(apply(src, &edits), want, "{needle}");
    }
}

/// A file that does not parse offers no rename rather than one that could
/// miss a site in the part that did not parse.
#[test]
fn a_file_that_does_not_parse_offers_no_rename() {
    let src = "fn helper(n: i64) -> i64 { n * 2 }\nfn main() {\n    let v = helper(3);\n    println(f\"{v}\");\n}\nfn broken() {\n    let q = \n}\nfn more() -> i64 { helper(1) }\n";
    assert_eq!(
        analysis::rename(src, pos(src, "helper", 0, 0), "dbl"),
        Ok(None)
    );
    assert_eq!(analysis::rename(src, pos(src, "v = ", 0, 0), "w"), Ok(None));
}

/// B-2026-12-03-68: a pub field's rename across modules was refused when
/// another module wrote it as a shorthand; it now writes `P { new: x }`
/// there, keeping the local's name.
#[test]
fn a_pub_field_renames_across_modules_through_a_shorthand() {
    let util = "pub struct P { pub x: i64, pub y: i64 }\npub fn mk() -> P { P { x: 1, y: 2 } }\n";
    let main = "import util.{P, mk};\nfn main() {\n    let x = 9;\n    let r = P { x, y: 1 };\n    let P { x: a, y: _ } = mk();\n    match r {\n        P { x, .. } => println(f\"{x} {a} {r.x}\"),\n    }\n}\n";
    let want = "import util.{P, mk};\nfn main() {\n    let x = 9;\n    let r = P { xx: x, y: 1 };\n    let P { xx: a, y: _ } = mk();\n    match r {\n        P { xx: x, .. } => println(f\"{x} {a} {r.xx}\"),\n    }\n}\n";
    let dir = package("short", &[("util.kara", util), ("main.kara", main)]);
    for (file, text, needle, off) in [
        ("util.kara", util, "x: i64", 0),
        ("main.kara", main, "r.x", 2),
    ] {
        let _ = std::fs::write(dir.join("src/util.kara"), util);
        let _ = std::fs::write(dir.join("src/main.kara"), main);
        let after = rename_in_package(&dir, file, pos(text, needle, 0, off), "xx");
        assert_eq!(after["main.kara"], want, "{file}");
        assert_eq!(after["util.kara"].matches("xx").count(), 2, "{file}");
    }
    let refs = workspace::references(
        &dir.join("src/util.kara"),
        &HashMap::new(),
        pos(util, "x: i64", 0, 0),
        true,
    );
    assert!(refs.is_some());
    let _ = std::fs::remove_dir_all(&dir);
}
