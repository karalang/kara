//! Hover on a library method's name in a call shows its declaration, as
//! signature help does, with each parameter's mode as written; it showed
//! the call's result type (`()` on `v.push`), so `own` never appeared
//! (B-2026-12-03-94).

use kara_lsp::analysis;
use lsp_types::{HoverContents, MarkupContent, Position};

fn hover_text(src: &str, line: u32, col: u32) -> String {
    match analysis::hover(src, Position::new(line, col)).map(|h| h.contents) {
        Some(HoverContents::Markup(MarkupContent { value, .. })) => value,
        other => format!("{other:?}"),
    }
}

const SRC: &str = "fn main() {\n    let mut v: Vec[String] = Vec.new();\n    v.push(\"a\");\n    let s = \"abc\".replace(\"a\", \"b\");\n    println(f\"{v.len()} {s}\");\n}\n";

#[test]
fn hover_on_a_library_method_name_shows_its_declaration() {
    let push = hover_text(SRC, 2, 8);
    assert!(push.contains("fn push(mut ref self, val: own T)"), "{push}");
    let replace = hover_text(SRC, 3, 20);
    assert!(
        replace.contains("fn replace(self, from: Str, to: Str) -> String"),
        "{replace}"
    );
}

#[test]
fn hover_on_a_binding_still_shows_its_type() {
    let v = hover_text(SRC, 2, 4);
    assert!(v.contains("Vec[String]"), "{v}");
}
