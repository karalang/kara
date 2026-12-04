//! Hover on a function whose `with` clause declares more than its body
//! does shows the clause under **effects** and the body's set under
//! **body's effects**, as `karac query effects` lists `declared_effects`
//! and `inferred_effects` (B-2026-12-04-5). A function without a clause
//! shows its inferred set alone.

use kara_lsp::analysis;
use lsp_types::{HoverContents, Position};

const SRC: &str = "effect resource R0;
pub fn wide() with reads(R0) suspends { }
fn quiet() { wide(); }
fn main() { quiet(); }
";

fn hover_text(line: u32, character: u32) -> String {
    let h = analysis::hover(SRC, Position::new(line, character)).expect("a hover");
    let HoverContents::Markup(m) = h.contents else {
        panic!("markdown expected");
    };
    m.value
}

#[test]
fn a_wide_clause_shows_the_body_set_below_it() {
    let v = hover_text(1, 8);
    assert!(v.contains("**effects:**"), "{v}");
    assert!(v.contains("reads(R0)") && v.contains("suspends"), "{v}");
    assert!(v.contains("**body's effects:** (pure)"), "{v}");
}

#[test]
fn a_function_without_a_clause_shows_its_inferred_set_alone() {
    let v = hover_text(2, 4);
    assert!(v.contains("**effects:**") && v.contains("reads(R0)"), "{v}");
    assert!(!v.contains("body's effects"), "{v}");
}
