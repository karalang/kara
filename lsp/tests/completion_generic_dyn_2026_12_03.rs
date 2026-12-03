//! Completion after `.` on a receiver whose type is a generic parameter
//! (a bracket bound, a `where` bound, an `impl Trait` parameter) or a
//! `dyn Trait` offers the bound traits' methods and their supertraits';
//! it offered nothing (B-2026-12-03-95).

use kara_lsp::analysis;
use lsp_types::Position;

const BASE: &str = "trait Named {\n    fn name(self) -> String;\n}\ntrait Shape: Named {\n    fn area(self) -> f64;\n}\nstruct Sq { s: f64 }\nimpl Named for Sq {\n    fn name(self) -> String { \"sq\" }\n}\nimpl Shape for Sq {\n    fn area(self) -> f64 { self.s * self.s }\n}\n";

/// The labels completion offers at the end of the last line that holds
/// a `.` in `body` appended to [`BASE`].
fn labels(body: &str) -> Vec<String> {
    let src = format!("{BASE}{body}");
    let dot = src.rfind('.').unwrap() + 1;
    let end = src[dot..].find('\n').unwrap() + dot;
    let line = src[..end].matches('\n').count() as u32;
    let col = (end - src[..end].rfind('\n').unwrap() - 1) as u32;
    let mut l: Vec<String> = analysis::completion(&src, Position::new(line, col))
        .into_iter()
        .map(|i| i.label)
        .collect();
    l.sort();
    l
}

#[test]
fn a_bracket_bound_offers_the_trait_and_supertrait_methods() {
    assert_eq!(
        labels("fn one[T: Shape](x: T) -> f64 {\n    x.\n}\n"),
        ["area", "name"]
    );
}

#[test]
fn a_where_bound_and_an_impl_parameter_offer_the_trait_methods() {
    assert_eq!(
        labels("fn one[T](x: T) -> f64 where T: Shape {\n    x.\n}\n"),
        ["area", "name"]
    );
    assert_eq!(
        labels("fn one(x: impl Shape) -> f64 {\n    x.\n}\n"),
        ["area", "name"]
    );
}

#[test]
fn a_dyn_receiver_offers_the_trait_methods() {
    assert_eq!(
        labels("fn one(x: dyn Shape) -> f64 {\n    x.\n}\n"),
        ["area", "name"]
    );
    assert_eq!(
        labels("fn one(xs: Vec[dyn Shape]) -> f64 {\n    xs[0].ar\n}\n"),
        ["area"]
    );
}

#[test]
fn a_library_bound_offers_the_library_trait_methods() {
    let got = labels("fn first[I: Iterator](it: own I) -> i64 {\n    it.\n}\n");
    assert!(got.iter().any(|l| l == "next"), "{got:?}");
    assert!(got.iter().any(|l| l == "map"), "{got:?}");
}
