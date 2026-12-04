//! The outline (`textDocument/documentSymbol`) and whole-document formatting,
//! the two least-covered requests at 2026-12-03.

use kara_lsp::analysis;
use lsp_types::{DocumentSymbol, SymbolKind};

fn shape(syms: &[DocumentSymbol]) -> Vec<String> {
    syms.iter()
        .map(|s| {
            let kids = s.children.as_deref().map(shape).unwrap_or_default();
            if kids.is_empty() {
                format!("{}:{:?}", s.name, s.kind)
            } else {
                format!("{}:{:?}[{}]", s.name, s.kind, kids.join(", "))
            }
        })
        .collect()
}

/// B-2026-12-03-50: an impl's methods were listed as loose top-level
/// functions, so two impls' `area` read the same and neither said its type.
#[test]
fn the_outline_nests_members_under_their_item() {
    let src = "struct P { x: i64, y: i64 }\nimpl P {\n    fn norm(self) -> i64 { self.x + self.y }\n    fn new() -> P { P { x: 0, y: 0 } }\n}\ntrait Sh { fn area(self) -> i64; }\nimpl Sh for P { fn area(self) -> i64 { 0 } }\nenum C { Red, Green }\nfn main() { println(P.new().norm()); }\n";
    let syms = analysis::document_symbols(src);
    assert_eq!(
        shape(&syms),
        [
            "P:Struct[x:Field, y:Field]",
            "impl P:Object[norm:Method, new:Method]",
            "Sh:Interface[area:Method]",
            "impl Sh for P:Object[area:Method]",
            "C:Enum[Red:EnumMember, Green:EnumMember]",
            "main:Function",
        ]
    );
    // Every selection range is the name as written, inside its range.
    fn check(src: &str, syms: &[DocumentSymbol]) {
        for s in syms {
            let r = s.selection_range;
            assert_eq!(r.start.line, r.end.line);
            let line = src.lines().nth(r.start.line as usize).unwrap();
            let text = &line[r.start.character as usize..r.end.character as usize];
            assert_eq!(text, s.name);
            assert!(r.start >= s.range.start && r.end <= s.range.end);
            if let Some(kids) = &s.children {
                for k in kids {
                    assert!(k.range.start >= s.range.start && k.range.end <= s.range.end);
                }
                check(src, kids);
            }
        }
    }
    check(src, &syms);
    assert_eq!(syms[1].kind, SymbolKind::OBJECT);
}

/// B-2026-12-03-51: any parse error emptied the whole outline, so it
/// blanked on every half-typed line.
#[test]
fn the_outline_survives_a_parse_error() {
    let src = "fn a() -> i64 { 1 }\nfn main() {\n    let x = \n}\nstruct S { f: i64 }\nfn c() -> i64 { 2 }\n";
    assert!(
        analysis::formatting(src).is_none(),
        "the source must not parse"
    );
    assert_eq!(
        shape(&analysis::document_symbols(src)),
        [
            "a:Function",
            "main:Function",
            "S:Struct[f:Field]",
            "c:Function"
        ]
    );
}

/// B-2026-12-03-52: formatting a CRLF document rewrote every line ending
/// to LF.
#[test]
fn formatting_keeps_a_crlf_document_s_line_endings() {
    let messy =
        "fn main() {\r\n  // hi\r\n  let s = \"a\r\nb\";\r\n      println(s.len());\r\n}\r\n";
    let edits = analysis::formatting(messy).expect("edits");
    let out = &edits[0].new_text;
    // The string literal keeps its line break as written (B-2026-12-03-80).
    assert_eq!(
        out,
        "fn main() {\r\n    // hi\r\n    let s = \"a\r\nb\";\r\n    println(s.len());\r\n}\r\n"
    );
    assert_eq!(
        analysis::formatting(out),
        Some(Vec::new()),
        "already formatted"
    );
    // An LF document stays LF.
    let lf = karac::format_source("fn main() {\n  println(1);\n}\n").unwrap();
    assert!(!lf.contains('\r'));
}
