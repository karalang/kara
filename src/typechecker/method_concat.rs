//! `concat()` on a `Vec` or `Slice` (design.md § Vec, ruling for
//! B-2026-11-11-51). A sequence of `Vec`s flattens, as Rust's does: a
//! `Vec[Vec[T]]` or `Slice[Vec[T]]` gives the `Vec[T]` of every element's
//! items in order; lowering routes the call to the library's
//! `Slice[Vec[T]].__concat_vecs`. A sequence of `String` or `Str` keeps the
//! library's text join. On any other element, `concat()` joined their
//! `Display` forms in 0.8.0; in 0.8.x that is a `deprecated` warning whose
//! machine-applicable fix writes `join("")`, and the next minor release
//! makes it an error (B-2026-11-11-81).

use super::types::Type;
use super::{FixIt, TypeChecker, TypeErrorKind};
use crate::ast::{CallArg, Expr};
use crate::token::Span;

/// The element type of a `Vec` or `Slice` receiver, through a borrow.
fn sequence_elem(obj_ty: &Type) -> Option<Type> {
    let ty = match obj_ty {
        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
        t => t,
    };
    match ty {
        Type::Named { name, args } if name == "Vec" && args.len() == 1 => Some(args[0].clone()),
        Type::Slice { element, .. } => Some((**element).clone()),
        _ => None,
    }
}

/// The item type of a `Vec` element, through a borrow.
pub(crate) fn vec_items(elem: &Type) -> Option<Type> {
    let ty = match elem {
        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
        t => t,
    };
    match ty {
        Type::Named { name, args } if name == "Vec" && args.len() == 1 => Some(args[0].clone()),
        _ => None,
    }
}

/// The item type of a `Slice` or array element, through a borrow
/// (B-2026-11-16-173).
fn slice_items(elem: &Type) -> Option<Type> {
    let ty = match elem {
        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
        t => t,
    };
    match ty {
        Type::Slice { element, .. } | Type::Array { element, .. } => Some((**element).clone()),
        _ => None,
    }
}

impl TypeChecker<'_> {
    /// `xs.concat()` over `Vec`s: the flattened `Vec`. Over elements that
    /// are neither sequences nor text, the deprecation of the `Display`
    /// join, after which the call goes on to the existing typing.
    pub(super) fn try_concat_of_sequences(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        args_close_span: &Span,
        obj_ty: &Type,
    ) -> Option<Type> {
        if method != "concat" || !args.is_empty() {
            return None;
        }
        let elem = sequence_elem(obj_ty)?;
        // A program's own `concat` on the receiver's type (a trait it
        // implements for `Vec`) is the one called.
        let own = self.env.impls.iter().any(|imp| {
            imp.trait_name.is_some()
                && matches!(imp.target_type.as_str(), "Vec" | "Slice")
                && imp.methods.contains_key(method)
        });
        if own {
            return None;
        }
        // A sequence of `Slice`s or arrays flattens as one of `Vec`s does
        // (Rust's `[&[u8]].concat()`, B-2026-11-16-172 and -173).
        if let Some(items) = vec_items(&elem).or_else(|| slice_items(&elem)) {
            return Some(Type::Named {
                name: "Vec".to_string(),
                args: vec![items],
            });
        }
        let text = match &elem {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            t => t,
        };
        // An open integer or float literal is a number, never text: it
        // defaults to `i64` or `f64`, so `[1, 2, 3].concat()` is the
        // deprecated `Display` join as `Vec[i64]`'s is (B-2026-12-02-233).
        let literal_default = match text {
            Type::TypeVar(id) => match super::inference::literal_var_kind(*id) {
                Some(super::inference::LiteralKind::Int) => {
                    Some(Type::Int(super::types::IntSize::I64))
                }
                Some(super::inference::LiteralKind::Float) => {
                    Some(Type::Float(super::types::FloatSize::F64))
                }
                None => None,
            },
            _ => None,
        };
        let text = literal_default.as_ref().unwrap_or(text);
        let stringy = matches!(text, Type::Str | Type::TypeVar(_) | Type::Error)
            || matches!(text, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
        if stringy || !self.type_supports_display(text) {
            return None;
        }
        // `concat()` -> `join("")`, from the method name to the `)`.
        let fix = args_close_span
            .offset
            .checked_sub(1 + method.len())
            .filter(|&o| o > object.span.offset)
            .map(|offset| FixIt {
                span: Span {
                    offset,
                    length: args_close_span.offset + args_close_span.length - offset,
                    ..*args_close_span
                },
                replacement: "join(\"\")".to_string(),
            });
        self.type_lint_warning_with_fix(
            "`concat()` joining the elements' `Display` forms is deprecated: \
             `concat()` flattens a sequence of sequences, and a text join of other \
             elements is `join(\"\")`; it becomes an error at the next minor release \
             (design.md § Vec) — suppress with `#[allow(deprecated)]` on the \
             enclosing item"
                .to_string(),
            *span,
            TypeErrorKind::Deprecated,
            "deprecated",
            fix,
        );
        None
    }
}
