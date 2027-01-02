//! Operator + identifier + path / offset_of / pipe / question
//! expression inference.
//!
//! Houses six per-shape inference rules that sit between the big
//! `infer_expr_inner` dispatch and the lower-level type / impl
//! helpers:
//!
//! - `infer_offset_of` — `offset_of[T](field.path)` per design.md
//!   § Field Offsets.
//! - `resolve_identifier_type` — bare-identifier resolution
//!   (locals / params / functions / constants / enum variants).
//! - `resolve_path_type` — `Foo.Bar` / `Foo.method` path resolution
//!   in expression position.
//! - `infer_binary` — typecheck binary operator expressions
//!   (arithmetic / comparison / bitwise / shift / `+` overloads).
//! - `infer_unary` — typecheck unary operator expressions
//!   (`-x`, `!b`, `~i`, deref).
//! - `infer_pipe` — `a |> f` / `a |> f(args)` desugaring inference.
//! - `infer_question` — `?` operator typechecking + `From`
//!   conversion recording.
//!
//! Lives in a sibling `impl<'a> super::TypeChecker<'a>` block.

use std::collections::HashMap;

use crate::ast::*;
use crate::resolver::SpanKey;
use crate::token::Span;

use super::env::{FunctionSig, ImplInfo};
use super::inference::{compress_vars_in, resolve_type_var_top, resolve_type_vars};
use super::types::{
    float_width_rank, impl_args_match, is_integer, is_numeric, is_prelude_type_or_module_name,
    is_string_concat_operand, strip_refinement, type_display, types_compatible, ConstArg, DimArg,
    IntSize, SubstValue, Type, UIntSize, VariantTypeInfo,
};
use super::{FixIt, TypeErrorKind};

/// Auto-deref reference operands for comparison operators (`==`, `!=`,
/// `<`, `<=`, `>`, `>=`): comparing a value against a borrow of the same
/// type (`String == ref String`) is well-formed because the comparison
/// only reads through the borrow. Recurses through nested `ref` / `mut ref`
/// (mirrors `stdlib_seq::is_str_like`).
pub(super) fn strip_refs_for_compare(ty: &Type) -> &Type {
    match ty {
        Type::Ref(inner) | Type::MutRef(inner) => strip_refs_for_compare(inner),
        _ => ty,
    }
}

/// The `(min, max)` bit-width an integer type can occupy across supported
/// targets (B-2026-08-17-11). Concrete widths are a point; `usize` spans
/// `[32, 64]` because wasm32 is a first-class target (`--target=wasm_wasi`),
/// so any repair the compiler names must preserve values on BOTH widths.
pub(super) fn int_width_range(ty: &Type) -> Option<(u32, u32)> {
    match ty {
        Type::Int(s) => {
            let b = match s {
                IntSize::I8 => 8,
                IntSize::I16 => 16,
                IntSize::I32 => 32,
                IntSize::I64 => 64,
                IntSize::I128 => 128,
                // Pointer-width, like `Usize` below: wasm32 is a first-class
                // target, so any repair the compiler names must hold at 32 too.
                IntSize::Isize => return Some((32, 64)),
            };
            Some((b, b))
        }
        Type::UInt(s) => {
            let b = match s {
                UIntSize::U8 => 8,
                UIntSize::U16 => 16,
                UIntSize::U32 => 32,
                UIntSize::U64 => 64,
                UIntSize::U128 => 128,
                UIntSize::Usize => return Some((32, 64)),
            };
            Some((b, b))
        }
        _ => None,
    }
}

/// `true` when `src as dst` is value-preserving for EVERY value of `src` on
/// EVERY supported target: same signedness needs `dst` at least as wide;
/// unsigned → signed needs `dst` strictly wider (the sign bit costs a value
/// bit, so `u64 as i64` loses the top half); signed → unsigned is never
/// value-preserving (negatives). This is the direction test behind E0200's
/// repair (B-2026-08-17-11): the widening cast is the one the diagnostic may
/// name and apply, because the narrowing one turns a caught compile-time
/// error into an uncaught-until-runtime overflow trap.
fn int_cast_preserves_all_values(src: &Type, dst: &Type) -> bool {
    let (Some((_, src_max)), Some((dst_min, _))) = (int_width_range(src), int_width_range(dst))
    else {
        return false;
    };
    match (matches!(src, Type::UInt(_)), matches!(dst, Type::UInt(_))) {
        (true, false) => src_max < dst_min,
        (false, true) => false,
        _ => src_max <= dst_min,
    }
}

/// The byte offset just past `expr`'s full source text, when that extent is
/// exactly recoverable from the AST — the gate on emitting E0200's fix-it as
/// an ` as <wide>` insertion (B-2026-08-17-11). Two constraints select the
/// shapes below, and both are load-bearing:
///
/// TEXTUAL — the postfix parser aliases most postfix shapes' spans to the
/// RECEIVER's span (`MethodCall.span = receiver.span`, same for `Index` /
/// `Call` / `FieldAccess` / `Cast` / `Question`), so `span.offset + length`
/// is the true end only for atoms, for `MethodCall` (whose `args_close_span`
/// records the closing paren — the end of the whole chain), and for prefix
/// unary (built with `span_from`, covering every consumed token, parens
/// included). Extending this to `Index` (`b[i] as i64`, the kata-278 shape)
/// means recording the `]` span in the AST first — ~293 construction/match
/// sites at last count — so that shape stays prose-only for now.
///
/// SEMANTIC — appending must cast the WHOLE operand. `as` binds at bp 23,
/// tighter than every binary arithmetic op and looser than unary (24) and
/// postfix, so every shape here rebinds correctly (`-x as i64` casts `-x`;
/// `s.len() as i64` casts the call). A `Binary` operand can never qualify
/// even with a known extent: its parens are span-transparent, so the
/// insertion would land INSIDE them and cast only the last term.
impl super::TypeChecker<'_> {
    /// B-2026-10-25-10 — `e` is `x as usize` over an `i64` `x`. Sizes,
    /// lengths and indices are `i64` in Kāra (design.md §5; `usize` is for
    /// FFI), so the cast is Rust's `len()`-is-`usize` habit and deleting it
    /// is the fix. `None` unless the cast's operand ends where a fix can find.
    /// `(x) as usize` or `x as usize` over an integer narrower than `i64`,
    /// in a slot that takes an `i64`: the edits that delete the cast and,
    /// when the operand is parenthesized, its parentheses (B-2026-11-15-50).
    pub(super) fn narrow_usize_cast_removal(
        &self,
        e: &Expr,
    ) -> Option<Vec<crate::resolver::TextEdit>> {
        let ExprKind::Cast {
            expr: inner,
            ty: cast_ty,
        } = &e.kind
        else {
            return None;
        };
        let ty = |x: &Expr| {
            self.expr_types.get(&SpanKey::from_span(&x.span)).map(|t| {
                match resolve_type_var_top(t, &self.env.substitutions) {
                    Type::Ref(t) | Type::MutRef(t) => *t,
                    t => t,
                }
            })
        };
        if ty(e) != Some(Type::UInt(UIntSize::Usize)) {
            return None;
        }
        if !matches!(
            ty(inner),
            Some(
                Type::Int(IntSize::I8 | IntSize::I16 | IntSize::I32)
                    | Type::UInt(UIntSize::U8 | UIntSize::U16 | UIntSize::U32)
            )
        ) {
            return None;
        }
        let to = e.span.offset + e.span.length;
        if cast_ty.span.offset + cast_ty.span.length != to {
            return None;
        }
        let edit = |offset: usize, length: usize| crate::resolver::TextEdit {
            offset,
            length,
            replacement: String::new(),
        };
        // `(a - b) as usize` as a whole index or `let` value: nothing
        // binds around it, so the parentheses go with the cast.
        if let Some((whole, text)) = self
            .program
            .whole_value_casts
            .get(&SpanKey::from_span(&e.span))
        {
            return Some(vec![crate::resolver::TextEdit {
                offset: whole.offset,
                length: whole.length,
                replacement: text.clone(),
            }]);
        }
        if let Some(&closed) = self
            .program
            .cast_operand_ends
            .get(&SpanKey::from_span(&e.span))
        {
            return (to > closed).then(|| vec![edit(closed, to - closed)]);
        }
        if let Some(from) = appended_cast_end_offset(inner) {
            return (to > from).then(|| vec![edit(from, to - from)]);
        }
        // `b as usize`: a single term keeps its place without the cast.
        let end = inner.span.offset + inner.span.length;
        (!self
            .program
            .cast_operand_ends
            .contains_key(&SpanKey::from_span(&e.span))
            && matches!(
                inner.kind,
                ExprKind::Identifier(_)
                    | ExprKind::FieldAccess { .. }
                    | ExprKind::TupleIndex { .. }
                    | ExprKind::MethodCall { .. }
                    | ExprKind::Call { .. }
                    | ExprKind::Index { .. }
            )
            && to > end)
            .then(|| vec![edit(end, to - end)])
    }

    pub(super) fn usize_cast_of_an_i64(&self, e: &Expr) -> Option<FixIt> {
        let ExprKind::Cast {
            expr: inner,
            ty: cast_ty,
        } = &e.kind
        else {
            return None;
        };
        let ty = |x: &Expr| {
            self.expr_types.get(&SpanKey::from_span(&x.span)).map(|t| {
                match resolve_type_var_top(t, &self.env.substitutions) {
                    Type::Ref(t) | Type::MutRef(t) => *t,
                    t => t,
                }
            })
        };
        if ty(e) != Some(Type::UInt(UIntSize::Usize)) {
            return None;
        }
        match ty(inner) {
            Some(Type::Int(IntSize::I64)) => {}
            // `nums[u] as usize` over an `i32` (kata 2003): the value is not
            // already `i64`, so the cast stays and its target becomes `i64`,
            // which every narrower integer widens to without loss.
            Some(
                Type::Int(IntSize::I8 | IntSize::I16 | IntSize::I32)
                | Type::UInt(UIntSize::U8 | UIntSize::U16 | UIntSize::U32),
            ) => {
                return Some(FixIt {
                    span: cast_ty.span,
                    replacement: "i64".to_string(),
                });
            }
            _ => return None,
        }
        // `let n: i64 = (a - b) as usize;`: a whole value needs no
        // parentheses once the cast is gone (B-2026-11-15-50).
        if let Some((whole, text)) = self
            .program
            .whole_value_casts
            .get(&SpanKey::from_span(&e.span))
        {
            return Some(FixIt {
                span: *whole,
                replacement: text.clone(),
            });
        }
        let to = e.span.offset + e.span.length;
        let from = match appended_cast_end_offset(inner) {
            Some(from) => from,
            // `(a * b) as usize`: the operand's span stops inside its
            // parentheses. Written `) as usize`, the edit keeps the `)`.
            None => {
                let end = inner.span.offset + inner.span.length;
                (cast_ty.span.offset == end + ") as ".len()
                    && cast_ty.span.offset + cast_ty.span.length == to)
                    .then_some(end + 1)?
            }
        };
        (to > from).then(|| FixIt {
            span: Span {
                line: e.span.line,
                column: e.span.column,
                offset: from,
                length: to - from,
            },
            replacement: String::new(),
        })
    }
}

/// The words for a [`super::TypeChecker::usize_cast_of_an_i64`] fix: the
/// cast goes when its operand is already `i64`, else its target becomes `i64`.
pub(super) fn usize_cast_remedy(fix: &FixIt) -> &'static str {
    // A deletion, or the operand's own text over a whole parenthesized
    // value, drops the cast; only a retarget writes `i64`.
    if fix.replacement == "i64" {
        "cast to `i64`"
    } else {
        "drop the `as usize`"
    }
}

pub(super) fn appended_cast_end_offset(expr: &Expr) -> Option<usize> {
    match &expr.kind {
        ExprKind::Identifier(_)
        | ExprKind::SelfValue
        | ExprKind::Integer(..)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_) => Some(expr.span.offset + expr.span.length),
        ExprKind::MethodCall {
            args_close_span, ..
        } => Some(args_close_span.offset + args_close_span.length),
        ExprKind::Unary { .. } => Some(expr.span.offset + expr.span.length),
        _ => None,
    }
}

/// Peel a single `ref` / `mut ref` off a numeric SCALAR operand so arithmetic
/// reads through the borrow (design.md § "Compound assignment on `mut ref`
/// lvalues": `a = a + b` on a `mut ref T` lvalue desugars to `*a = *a + b`, so
/// the RHS reads through the borrow and the binop operates on the bare scalar
/// `T`). A non-numeric or unborrowed type passes through untouched, so a borrow
/// of a non-numeric type still reaches the "requires numeric type" diagnostic.
/// Scalar borrows don't nest, so one level suffices.
fn deref_numeric_scalar(ty: Type) -> Type {
    deref_scalar_where(ty, is_numeric)
}

/// Peel a single `ref` / `mut ref` off a scalar whose pointee satisfies
/// `keep`, leaving every other type untouched — the one read-through rule
/// behind `deref_numeric_scalar`, `deref_integer_scalar` and
/// `deref_bool_scalar`. B-2026-09-23-2: 42a9f2c made a borrowed scalar read
/// as its value in let / argument / index / cast positions and a678da68b did
/// it for arithmetic, but conditions, `not`, unary `-`, `~`, `and` / `or`
/// and the bitwise operators still compared the UNPEELED type, so
/// `if flag == true` compiled and `if flag` did not. A pointee that fails
/// `keep` is left borrowed, so the operator's own diagnostic still reports
/// the type the user wrote.
fn deref_scalar_where(ty: Type, keep: impl Fn(&Type) -> bool) -> Type {
    match &ty {
        Type::Ref(inner) | Type::MutRef(inner) if keep(inner) => (**inner).clone(),
        _ => ty,
    }
}

/// `deref_scalar_where` for the bitwise operators, `~` and range bounds.
pub(super) fn deref_integer_scalar(ty: Type) -> Type {
    deref_scalar_where(ty, is_integer)
}

/// `deref_scalar_where` for `not`, `and` / `or` and `if` / `while` / guard
/// conditions.
pub(super) fn deref_bool_scalar(ty: Type) -> Type {
    deref_scalar_where(ty, |t| *t == Type::Bool)
}

/// The `[elem, shape]` generic-arg list of a `Tensor[T, Shape]` type,
/// peeling one `ref` / `mut ref`. `None` for any non-tensor type. Used by
/// `infer_binary` to route element-wise tensor arithmetic and by the
/// element-wise scalar-broadcast path.
fn tensor_named_args(ty: &Type) -> Option<&[Type]> {
    let core = match ty {
        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
        other => other,
    };
    match core {
        Type::Named { name, args } if name == "Tensor" && args.len() == 2 => Some(args),
        _ => None,
    }
}

/// True iff `ty` is a `Tensor[T, Shape]` (peeling one borrow).
fn is_tensor_type(ty: &Type) -> bool {
    tensor_named_args(ty).is_some()
}

/// The element type `T` of a `Column[T]`, peeling one `ref` / `mut ref`.
/// `None` for any non-Column type. Used by `infer_binary` / `infer_unary`
/// to route element-wise Column arithmetic / comparison (phase-11 Arrow).
fn column_elem(ty: &Type) -> Option<&Type> {
    let core = match ty {
        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
        other => other,
    };
    match core {
        Type::Named { name, args } if name == "Column" && args.len() == 1 => Some(&args[0]),
        _ => None,
    }
}

/// True iff `ty` is a `Column[T]` (peeling one borrow).
fn is_column_type(ty: &Type) -> bool {
    column_elem(ty).is_some()
}

/// Merge two shape dims for an element-wise tensor op. Concrete-vs-concrete
/// must be equal (`Err` on mismatch — the static `E_SHAPE` case); a concrete
/// literal paired with any non-literal wins (the codegen runtime-guards the
/// `?` side); two equal non-literals (same param / `?`) survive; two distinct
/// non-literals degrade to `?` (codegen runtime-guards). Mirrors the shipped
/// cross-argument dim-assert flavors (phase-11 line 41).
fn merge_tensor_dim(l: &DimArg, r: &DimArg) -> Result<DimArg, ()> {
    match (l, r) {
        (DimArg::Const(ConstArg::Literal(a)), DimArg::Const(ConstArg::Literal(b))) => {
            if a == b {
                Ok(DimArg::Const(ConstArg::Literal(*a)))
            } else {
                Err(())
            }
        }
        (DimArg::Const(ConstArg::Literal(a)), _) => Ok(DimArg::Const(ConstArg::Literal(*a))),
        (_, DimArg::Const(ConstArg::Literal(b))) => Ok(DimArg::Const(ConstArg::Literal(*b))),
        _ => {
            if l == r {
                Ok(l.clone())
            } else {
                Ok(DimArg::Dynamic)
            }
        }
    }
}

impl<'a> super::TypeChecker<'a> {
    /// strings.md: `String` and `Str` compare by their UTF-8 bytes, so a
    /// view (`s[a..b]`, a v2 core `Str`) compares against a `String` and
    /// the other way round. Both are read, neither moves.
    fn core_text_compare(&self, a: &Type, b: &Type) -> bool {
        let view = |t: &Type| matches!(t, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
        (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
            && ((view(a) && matches!(b, Type::Str)) || (matches!(a, Type::Str) && view(b)))
    }

    /// B-2026-10-03-33 — a comparison between a signed and an unsigned
    /// integer is a type error (design.md § Integer overflow: "Mixed-signedness
    /// across `lhs` and `rhs` is a type error at the call site — cast
    /// explicitly with `as`"). The arithmetic arm enforced it and the
    /// comparison arms did not, so `u > k` over `u: u8`, `k: i64` type-checked
    /// and the backends then disagreed: the interpreter compared the values
    /// (`3 > -1` is true) and the compiled code compared at one width and one
    /// signedness (`-1` became 255, so false). Emits the error and returns
    /// true when the operands mix signedness; a literal promoted to its peer
    /// has already taken the peer's type and never reaches here mixed.
    ///
    /// A literal beside a BORROWED integer (`b == 43` over a `ref u8` match
    /// binding) is not promoted, because promotion asks `is_numeric` of the
    /// unstripped type, so it still carries its default `i64` here. It is
    /// exempt as long as promotion would have accepted it at the stripped
    /// type; a negated literal out of the peer's range (`b > -1`) is not.
    pub(super) fn reject_mixed_signedness_compare(
        &mut self,
        (left_e, left): (&Expr, &Type),
        (right_e, right): (&Expr, &Type),
        span: &Span,
    ) -> bool {
        // design.md § Mixed-width operands covers the comparisons: where one
        // side holds every value of the other (`count_ones() / 2 <= k` over
        // `k: u32`, an `i64` beside a `u32`, kata 1177, B-2026-11-16-212), the narrower widens
        // and MIR lowering widens it, as for the arithmetic arm
        // (B-2026-11-03-12). Only a pair neither side holds (`u32` and
        // `i32`, `u64` and `i64`) mixes signedness.
        let mixed = matches!(
            (left, right),
            (Type::Int(_), Type::UInt(_)) | (Type::UInt(_), Type::Int(_))
        ) && !int_cast_preserves_all_values(left, right)
            && !int_cast_preserves_all_values(right, left)
            && Self::unsuffixed_num_literal(left_e, right).is_none()
            && Self::unsuffixed_num_literal(right_e, left).is_none();
        if mixed {
            self.note_pointer_int_mix(left, right);
            // Rust's `n as usize > v.len()` over an `i64` `n`: Kāra's `len()`
            // is already `i64`, so the cast goes (B-2026-10-25-10's fix).
            let i64_ty = Type::Int(IntSize::I64);
            let drop_cast = if *right == i64_ty {
                self.usize_cast_of_an_i64(left_e)
            } else if *left == i64_ty {
                self.usize_cast_of_an_i64(right_e)
            } else {
                None
            };
            if let Some(fix) = drop_cast {
                let remedy = usize_cast_remedy(&fix);
                self.type_error_with_fix_it(
                    format!(
                        "cannot compare '{}' and '{}': sizes, lengths and indices are \
                         `i64` in Kāra (`usize` is for FFI), so {remedy}",
                        type_display(left),
                        type_display(right)
                    ),
                    *span,
                    TypeErrorKind::InvalidBinaryOp,
                    fix,
                );
                return mixed;
            }
            self.type_error(
                format!(
                    "cannot compare '{}' and '{}': mixing signed and unsigned integers \
                     is a type error -- cast one operand with `as` so both have the \
                     same signedness",
                    type_display(left),
                    type_display(right)
                ),
                *span,
                TypeErrorKind::InvalidBinaryOp,
            );
        }
        mixed
    }

    /// Whether `e` is a literal Q4 promotion re-types to the numeric `peer`
    /// type: an UNSUFFIXED literal, bare (`1`, `1.5`) or negated (`-1`,
    /// `-1.5`, which parse as `Neg(literal)`). `Some(is_float)` when it is.
    ///
    /// B-2026-09-29-94: only the bare shape was recognised, so `a + 1` and
    /// `a.min(1)` over `a: i32` type-checked while `a + -1` and `a.min(-1)`
    /// were rejected for mixing `i32` with the literal's default `i64`.
    /// `let x: i32 = -1` already took the negated form as a literal, so the
    /// rule the author sees did not depend on width; only these sites did.
    ///
    /// A negated integer literal promotes only when its value fits `peer`.
    /// Out of range (`-1` beside a `u8`, `-200` beside an `i8`) it keeps its
    /// default type, and with it the meaning it had before: a mixed-width
    /// comparison such as `u > -1` was accepted and compares the two values,
    /// and promoting would turn it into a range error.
    pub(super) fn unsuffixed_num_literal(e: &Expr, peer: &Type) -> Option<bool> {
        let bare = |x: &Expr| match &x.kind {
            ExprKind::Integer(_, None) => Some(false),
            ExprKind::Float(_, None) => Some(true),
            _ => None,
        };
        match &e.kind {
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => match &operand.kind {
                ExprKind::Integer(n, None) => Self::int_literal_range(peer)
                    .is_none_or(|(min, max)| (min..=max).contains(&-*n))
                    .then_some(false),
                _ => bare(operand),
            },
            _ => bare(e),
        }
    }

    /// B-2026-10-17-1 — a literal promoted beside an arithmetic operator
    /// must fit its peer's type: `300 + y` with `y: u8` is an error, not a
    /// `u8` 300 that wraps to 44. (A comparison is left alone: `c < 300`
    /// over `c: u8` is a meaningful test.) A negated literal is range-checked
    /// before it is promoted at all, and one past `i64` by
    /// `record_promoted_literal`.
    fn check_promoted_arith_literal(&mut self, e: &Expr, ty: &Type) {
        if let ExprKind::Integer(n, None) = &e.kind {
            if matches!(ty, Type::Int(_) | Type::UInt(_)) && i64::try_from(*n).is_ok() {
                self.check_int_literal_fits(*n, ty, &e.span, None);
            }
        }
    }

    /// Record a literal [`Self::unsuffixed_num_literal`] accepted at the type
    /// it promotes to. The negated form records its operand as well, so the
    /// minus and the magnitude agree on the width the backends lower.
    pub(super) fn record_promoted_literal(&mut self, e: &Expr, ty: &Type) {
        // B-2026-10-15-54: an integer literal past `i64` is legal beside a
        // peer whose range holds it (`a == 18446744073709551615` over a
        // `u64`), so the peer is what judges it.
        let value = Self::unsuffixed_int_literal_value(e).or_else(|| match &e.kind {
            // The parser gives a bare upper-half u128 literal a synthetic
            // suffix. A typed peer can still judge its whole magnitude.
            ExprKind::Integer(n, Some(crate::token::IntSuffix::U128))
                if self.is_unsuffixed_u128_literal(&e.span) =>
            {
                Some(*n)
            }
            _ => None,
        });
        if let Some(value) = value {
            if (i64::try_from(value).is_err() || self.is_unsuffixed_u128_literal(&e.span))
                && matches!(ty, Type::Int(_) | Type::UInt(_))
            {
                self.check_int_literal_fits(value, ty, &e.span, None);
            }
        }
        self.record_expr_type(&e.span, ty);
        // MIR uses the typed HIR node, not the span map, for integer
        // widths. Leaving the synthesized i64 here silently truncated wide
        // native-method arguments (B-2026-12-26-1). Only change integer
        // literal nodes promoted to integer types: an integer spelling
        // beside a float must retain its integer source representation so
        // lowering can convert it, rather than emit a float-typed Scalar.
        let integer_peer = value.is_some() && matches!(ty, Type::Int(_) | Type::UInt(_));
        if integer_peer {
            self.record_node_type(e.id, ty);
        }
        if let ExprKind::Unary { operand, .. } = &e.kind {
            self.record_expr_type(&operand.span, ty);
            if integer_peer {
                self.record_node_type(operand.id, ty);
            }
        }
    }

    /// Type-check `offset_of[T](field.path)`. Per `design.md § Field
    /// Offsets`, the target type must be a struct (concrete or
    /// generic-with-fully-resolved args); opaque foreign types and
    /// generic type parameters are rejected at the first segment.
    /// Each path segment must name a field of the type at the previous
    /// segment's resolved type. Returns `usize` (also `Type::Error` on
    /// failure for downstream tolerance).
    pub(super) fn infer_offset_of(
        &mut self,
        ty: &TypeExpr,
        field_path: &[String],
        span: &Span,
    ) -> Type {
        let usize_ty = Type::UInt(UIntSize::Usize);
        // Lower the target with `parent_is_ref = true` so the slice-1b
        // walker doesn't fire E_OPAQUE_TYPE_REQUIRES_INDIRECTION; this
        // intrinsic emits E_OFFSET_OF_OPAQUE_TYPE instead.
        // The enclosing function's generic parameters are in scope, so a
        // parameter target lowers to `TypeParam` and is refused as one below
        // rather than as a non-struct name (B-2026-11-16-303's sweep).
        let scope = self
            .node_generic_frames
            .get(self.current_generic_frame as usize)
            .cloned()
            .unwrap_or_default();
        let resolved = self.lower_type_expr_inner(ty, &scope, true);
        let (mut current_struct_name, _initial_args) = match &resolved {
            Type::Named { name, args } => (name.clone(), args.clone()),
            // Per design.md, generic type-parameter targets are rejected:
            // the typechecker can't see a layout without a concrete
            // instantiation. `Type::TypeParam` and other non-Named
            // shapes route here.
            Type::TypeParam(name) => {
                self.type_error(
                    format!(
                        "error[E_OFFSET_OF_GENERIC_PARAM]: offset_of requires a \
                         concrete type; the type parameter '{name}' is not \
                         resolvable to a layout at this call site"
                    ),
                    ty.span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
            _ => {
                self.type_error(
                    format!(
                        "error[E_OFFSET_OF_NON_STRUCT_TARGET]: offset_of requires a \
                         struct target; got '{}'",
                        type_display(&resolved)
                    ),
                    ty.span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
        };
        if self.env.opaque_foreign_types.contains(&current_struct_name) {
            self.type_error(
                format!(
                    "error[E_OFFSET_OF_OPAQUE_TYPE]: offset_of cannot be applied to \
                     opaque foreign type '{current_struct_name}'; the type's layout \
                     is unknown to Kāra"
                ),
                ty.span,
                TypeErrorKind::TypeMismatch,
            );
            return Type::Error;
        }
        if field_path.is_empty() {
            self.type_error(
                "error[E_OFFSET_OF_INVALID_PATH]: offset_of requires at least \
                 one field-name segment"
                    .to_string(),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return Type::Error;
        }
        // Walk each segment, validating membership in the current struct's
        // declared field set and chasing the field's type for the next
        // segment. At each segment, the current struct is looked up by
        // name in `env.structs`; if absent (e.g., the surface type is an
        // enum or a primitive), `E_OFFSET_OF_NON_STRUCT_TARGET` fires.
        for (segment_idx, segment_name) in field_path.iter().enumerate() {
            let Some(info) = self.env.structs.get(&current_struct_name).cloned() else {
                self.type_error(
                    format!(
                        "error[E_OFFSET_OF_NON_STRUCT_TARGET]: offset_of cannot \
                         walk into '{current_struct_name}'; only struct types \
                         have field offsets"
                    ),
                    ty.span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            };
            let mut found = None;
            for (fname, ftype, is_pub) in &info.fields {
                if fname == segment_name {
                    found = Some((ftype.clone(), *is_pub));
                    break;
                }
            }
            let Some((field_ty, is_pub)) = found else {
                let available: Vec<&str> = info.fields.iter().map(|(n, _, _)| n.as_str()).collect();
                self.type_error(
                    format!(
                        "error[E_OFFSET_OF_UNKNOWN_FIELD]: type '{current_struct_name}' \
                         has no field '{segment_name}'; available fields are: {}",
                        available.join(", ")
                    ),
                    *span,
                    TypeErrorKind::UndefinedField,
                );
                return Type::Error;
            };
            if !is_pub {
                self.check_cross_module_field_access(&current_struct_name, segment_name, span);
            }
            // If this is the last segment, we're done — return usize.
            if segment_idx + 1 == field_path.len() {
                return usize_ty;
            }
            // Otherwise, the field's type must itself be a struct so the
            // next segment can walk into it.
            current_struct_name = match field_ty {
                Type::Named { name, .. } => name,
                _ => {
                    self.type_error(
                        format!(
                            "error[E_OFFSET_OF_NON_STRUCT_TARGET]: field \
                             '{segment_name}' is not a struct type; cannot walk \
                             further into the offset_of path"
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
            };
        }
        usize_ty
    }

    // ── Identifier Resolution ───────────────────────────────────

    /// The built-in enum that owns `name` as a bare constructor, if any.
    ///
    /// B-2026-08-14-10. `Option` and `Result` are ordinary prelude enums living
    /// in `env.enums` next to the user's, so their variant names are not
    /// reserved and a user enum may declare one. This says which enum a
    /// COLLIDING bare name resolves to, and it is deliberately a fixed table
    /// rather than a search: the whole bug was that the answer depended on
    /// where in a hash map the two candidates happened to land.
    ///
    /// Only the bare form is affected. `Sink.None` goes through
    /// `resolve_path_type`, which names its enum explicitly and runs first.
    /// `true` when `name` is bound as an ordinary value — a local, a function
    /// or a constant — and therefore is not an enum-variant reference at all.
    ///
    /// Mirrors the order `resolve_identifier_type` already uses: local scope,
    /// then functions, then constants, and only then the variant scan. Both the
    /// ambiguity diagnostic and the type-directed resolution consult this, so
    /// neither can start disagreeing with that order.
    pub(super) fn name_shadows_variant(&self, name: &str) -> bool {
        self.local_scope.lookup(name).is_some()
            || self.env.functions.contains_key(name)
            || self.env.constants.contains_key(name)
    }

    /// B-2026-11-19-60: `name` is a unit struct in scope (a struct with no
    /// fields, declared or imported here; an unimported standard-library
    /// struct is not in `env.structs`) and no local, function or constant.
    /// A unit struct is built and matched with empty braces (design.md
    /// § Unit struct), so the bare name is neither its value nor a variant
    /// of some enum that happens to share the name: `Err(TimedOut)` with
    /// `std.time.TimedOut` imported read as `RecvTimeoutError.TimedOut`.
    pub(super) fn bare_unit_struct(&self, name: &str) -> bool {
        !self.name_shadows_variant(name)
            && Self::builtin_variant_owner(name).is_none()
            && !is_prelude_type_or_module_name(name)
            && self
                .env
                .structs
                .get(name)
                .is_some_and(|s| s.fields.is_empty())
    }

    /// B-2026-11-19-70: the refusal for a free function named as a value
    /// when one of its named parameters has no default (design.md § Function
    /// values: such a function is a value only if every named parameter has
    /// one). Names the first such parameter and the closure that passes it.
    pub(super) fn required_named_fn_value_message(&self, name: &str) -> Option<String> {
        let info = self.named_fns.get(name)?;
        let n = info.names.len();
        let required = (info.named_from..n).find(|&i| info.defaults[i].is_none())?;
        let label = info.names[required].clone()?;
        let positional: Vec<String> = (0..info.named_from)
            .map(|i| info.names[i].clone().unwrap_or_else(|| format!("a{i}")))
            .collect();
        let mut call_args = positional.clone();
        for i in info.named_from..n {
            if info.defaults[i].is_none() {
                if let Some(l) = &info.names[i] {
                    call_args.push(format!("{l}: …"));
                }
            }
        }
        Some(format!(
            "`{name}` has a named parameter `{label}` with no default, so it cannot be a \
             function value: a value's arguments are positional (design.md § Function \
             values); pass a closure that names it, `|{}| {name}({})`",
            positional.join(", "),
            call_args.join(", ")
        ))
    }

    /// The error for a bare unit-struct name, with the braced form as its
    /// machine fix (B-2026-11-19-60). `pattern` picks the wording.
    pub(super) fn refuse_bare_unit_struct(&mut self, name: &str, span: &Span, pattern: bool) {
        let how = if pattern { "matched" } else { "built" };
        self.type_error_with_fix_it(
            format!(
                "`{name}` here is the unit struct `{name}`, which is {how} with empty \
                 braces: write `{name} {{}}` (design.md § Unit struct)"
            ),
            *span,
            TypeErrorKind::NotCallable,
            FixIt {
                span: *span,
                replacement: format!("{name} {{}}"),
            },
        );
    }

    /// Type-directed resolution of a BARE unit-variant name against the type the
    /// context expects (`let x: Second = A;`, `fn f() -> Second { A }`,
    /// `want_second(A)`).
    ///
    /// Synthesis position has no expected type and must still reject an
    /// ambiguous bare name (B-2026-08-19-17 (b)); this is the checking-position
    /// counterpart, and it is what makes that rejection a narrow one rather
    /// than a dead end — before this, the losing enum of a collision was
    /// unreachable by bare name in EVERY position, annotation included.
    ///
    /// Returns the expected type itself on a match, so a generic enum keeps the
    /// context's instantiation (`Option[i64]`, not a fresh `Option[?T]`).
    ///
    /// Declines, leaving the ordinary path to run, when:
    /// - the name is bound as a local, function or constant — a real binding
    ///   always wins over a variant name, exactly as `resolve_identifier_type`
    ///   orders them, so `let A = 5; let x: First = A;` still means the local;
    /// - the expected type is not a named enum declaring `name`;
    /// - the variant is not a UNIT variant. A bare tuple variant is a
    ///   constructor FUNCTION, not a value of the enum, so `let x: First = W;`
    ///   must keep failing; `W(7)` is a call and never reaches here.
    pub(super) fn bare_variant_from_expected(&self, name: &str, expected: &Type) -> Option<Type> {
        // `Some` / `None` / `Ok` / `Err` are pinned to their builtin owner by
        // the variant scan, so they are never the user-vs-user case this
        // serves — and `check_expr` has dedicated arms for them (the weak-slot
        // `None` coercion, the `Some(..)`/`Ok(..)`/`Err(..)` constructor
        // checks) that resolving here would sit above and skip. Measured: with
        // them included, a `weak T` field initialised to `None` bypassed
        // `karac_weak_downgrade` and the self-host parser miscompiled into a
        // double free.
        if Self::builtin_variant_owner(name).is_some() {
            return None;
        }
        if self.name_shadows_variant(name) {
            return None;
        }
        let Type::Named {
            name: enum_name, ..
        } = expected
        else {
            return None;
        };
        let info = self.env.enums.get(enum_name)?;
        let is_unit = info
            .variants
            .iter()
            .any(|(v, kind)| v == name && matches!(kind, VariantTypeInfo::Unit));
        if !is_unit {
            return None;
        }
        Some(expected.clone())
    }

    /// B-2026-08-19-17 (b) — the USER-declared enums that declare `name` as a
    /// variant, when two or more of them do.
    ///
    /// `resolve_identifier_type`'s scan below picks a winner among these by
    /// sorting the enum names, which makes the answer deterministic (its whole
    /// purpose — B-2026-08-14-10 replaced a `HashMap` scan that was a measured
    /// coin flip on identical bytes) but leaves the user-vs-user tie-break
    /// ALPHABETICAL, which nothing ever chose. The loser is not merely
    /// deprioritized, it is unreachable by bare name: expression position has no
    /// type-direction, so `let x: Second = A;`, `fn f() -> Second { A }` and
    /// `want_second(A)` are all rejected with "expected 'Second', found
    /// 'First'". So the author cannot express the losing enum bare even
    /// deliberately, and picking silently is the worst of the available
    /// behaviours.
    ///
    /// Returns the candidates sorted, for a stable diagnostic. `None` — no
    /// diagnostic — for the two collisions the language resolves ON PURPOSE:
    ///
    /// - `Some` / `None` / `Ok` / `Err`, pinned to their builtin owner so a
    ///   user enum cannot hijack a bare `None` (the scan does this explicitly).
    /// - a user enum shadowing a stdlib/prelude one, which the two-tier sort
    ///   decides in the user's favour on purpose — a user's `MyIoErr.Other`
    ///   must not be hijacked by the seeded `IoError.Other`.
    ///
    /// Both of those have a defined winner that someone reasoned about; only
    /// the user-vs-user case does not.
    pub(super) fn ambiguous_user_variant_owners(&self, name: &str) -> Option<Vec<String>> {
        if Self::builtin_variant_owner(name).is_some() || is_prelude_type_or_module_name(name) {
            return None;
        }
        // A real binding of that name is not a variant reference at all, so
        // there is nothing ambiguous about it. `resolve_identifier_type` checks
        // locals and constants BEFORE it ever reaches the variant scan, and the
        // caller runs after that resolution — so without this guard a perfectly
        // ordinary `let A = 77; println(A);` was reported as an ambiguous
        // variant whenever two enums happened to declare an `A`. Kept here
        // rather than at the call site so this helper and
        // `bare_variant_from_expected` cannot drift on which names count.
        if self.name_shadows_variant(name) {
            return None;
        }
        let mut owners: Vec<String> = self
            .env
            .enums
            .iter()
            .filter(|(enum_name, info)| {
                !info.defining_stdlib_origin
                    && !is_prelude_type_or_module_name(enum_name)
                    && info.variants.iter().any(|(v, _)| v == name)
            })
            .map(|(enum_name, _)| enum_name.clone())
            .collect();
        if owners.len() < 2 {
            return None;
        }
        owners.sort();
        Some(owners)
    }

    /// v2 core: a variant is built with its qualified name (design.md
    /// § Enums); only `Some`, `None`, `Ok` and `Err` are written bare. `ty`
    /// is what the bare `name` resolved to: the enum for a unit variant, the
    /// constructor for a tuple variant (B-2026-10-22-46).
    pub(super) fn refuse_core_bare_variant(&mut self, name: &str, ty: &Type, span: &Span) {
        if !self.cli_lint_overrides.strict_core
            || Self::builtin_variant_owner(name).is_some()
            || self.name_shadows_variant(name)
        {
            return;
        }
        let owner = match ty {
            Type::Named { name, .. } => name,
            Type::Function { return_type, .. } => match &**return_type {
                Type::Named { name, .. } => name,
                _ => return,
            },
            _ => return,
        };
        let declares = self
            .env
            .enums
            .get(owner)
            .is_some_and(|e| e.variants.iter().any(|(v, _)| v == name));
        if !declares || owner.contains("__") {
            return;
        }
        let qualified = format!("{owner}.{name}");
        if self
            .errors
            .iter()
            .any(|e| e.span == *span && matches!(e.kind, TypeErrorKind::BareVariantConstructor))
        {
            return;
        }
        self.type_error_with_fix_it(
            format!(
                "a variant is built with its enum's name: write `{qualified}`; only \
                 `Some`, `None`, `Ok` and `Err` are written bare (design.md § Enums)"
            ),
            *span,
            TypeErrorKind::BareVariantConstructor,
            FixIt {
                span: *span,
                replacement: qualified,
            },
        );
    }

    pub(super) fn builtin_variant_owner(name: &str) -> Option<&'static str> {
        match name {
            "Some" | "None" => Some("Option"),
            "Ok" | "Err" => Some("Result"),
            _ => None,
        }
    }

    pub(super) fn resolve_identifier_type(&mut self, name: &str, span: &Span) -> Type {
        // Check local scope first. Resolve inference vars against the current
        // substitution map before returning: a binding recorded as `Vec[?T]` at
        // `let` time (`let mut out = Vec.new();`) has its element var pinned
        // later by `out.push(x)`, which updates `env.substitutions` but NOT the
        // snapshot stored in `local_scope`. Returning the stale `Vec[?T]` makes a
        // downstream return-position / assignment check compare against an
        // unresolved var and emit a spurious `expected 'Vec[i64]', found
        // 'Vec[?T]'`. Genuinely-unresolved vars stay vars (empty id_to_name), so
        // this never over-resolves. Surfaced by examples/tangle/doubly_linked.kara.
        if let Some(ty) = self.local_scope.lookup(name).cloned() {
            compress_vars_in(&ty, &mut self.env.substitutions);
            return resolve_type_vars(
                &ty,
                &self.env.substitutions,
                &HashMap::new(),
                &self.env.const_substitutions,
                &HashMap::new(),
            );
        }
        // A `const` generic parameter is a value of its declared type
        // (B-2026-11-06-14).
        if let Some((_, ty)) = self.current_fn_const_params.iter().find(|(n, _)| n == name) {
            return ty.clone();
        }
        // Check functions
        if let Some((params, return_type)) = self
            .env
            .functions
            .get(name)
            .map(|sig| (sig.params.clone(), sig.return_type.clone()))
        {
            // `#[deprecated]` slice 4 — emit the deprecation warning
            // BEFORE returning so the cascade has the enclosing fn /
            // impl scope on the stack (the fn body that contains this
            // identifier reference). The lookup queries the resolver's
            // symbol table by name to find the deprecation payload.
            self.check_deprecated_use_at(span, name);
            self.check_unstable_use_at(span, name);
            return Type::Function {
                cross_task: Default::default(),
                params,
                return_type: Box::new(return_type),
            };
        }
        // Check constants
        if let Some(ty) = self.env.constants.get(name).cloned() {
            self.check_deprecated_use_at(span, name);
            self.check_unstable_use_at(span, name);
            return ty;
        }
        // Comptime `Type` pseudovalue (substrate 2): inside a comptime
        // context, a bare struct / enum / union name used in *value* position
        // is a `Type` value (`f(MyStruct)` into a `comptime T: Type` param,
        // `let t = MyStruct; t.fields()`). The receiver form
        // `MyStruct.method()` is intercepted earlier. Gated to comptime so
        // runtime value uses of a (unit/empty) struct name are untouched at
        // depth 0. Prelude type/module names are excluded. The
        // `E_TYPE_VALUE_AT_RUNTIME` boundary is enforced precisely on runtime
        // functions declaring a `Type` parameter (see `check_function`).
        // Spec: deferred.md § Comptime — Types as first-class values.
        // A prelude name the program declares a type of its own by (a
        // `struct Stats` deriving `Serialize`) is that type.
        let prelude = is_prelude_type_or_module_name(name);
        if self.comptime_depth > 0
            && (self
                .env
                .structs
                .get(name)
                .is_some_and(|s| !prelude || !s.defining_stdlib_origin)
                || self
                    .env
                    .enums
                    .get(name)
                    .is_some_and(|e| !prelude || !e.defining_stdlib_origin)
                || (!prelude && self.env.unions.contains_key(name))
                || (!prelude && self.env.distinct_bases.contains_key(name)))
        {
            return Type::Named {
                name: "Type".to_string(),
                args: vec![],
            };
        }
        // Check enum variants (unit variants used as values; tuple variants
        // as constructor functions). Generic enums thread their declared
        // type parameters through the return type's `args` so call-site
        // inference can solve them (see `infer_call`).
        //
        // **Variant-name shadow rule (Slice F).** Skip variants whose
        // bare name collides with a primitive type name (`String`,
        // `Array`, `Map`, `Set`, etc.) — those identifiers are
        // overwhelmingly used as type/module aliases at the call-site
        // (`String.from(...)`, `Map.new()`, `Vec.new()`), not as
        // variant constructors. Without this skip, declaring an enum
        // like `Json.String(String)` retroactively breaks every
        // pre-existing `String.from("...")` call by routing it through
        // the variant-as-function dispatch instead of the impl
        // resolution. Variants are still reachable through the
        // qualified path form (`Json.String(...)`) — `resolve_path_type`
        // above runs before this fallback and finds them by enum name.
        //
        // **Order is load-bearing (B-2026-08-14-10).** `self.env.enums` is a
        // `HashMap`, whose iteration order comes from a per-process
        // `RandomState`, and this scan used to `return` on the FIRST match. The
        // prelude's `Option`/`Result` live in that same map, so a user enum
        // declaring a variant named `None`/`Some`/`Ok`/`Err` made a bare `None`
        // type as `Option[T]` on some runs and as the user enum on others —
        // `karac check` returning a coin flip on identical bytes, measured
        // 15/30, 10/20 and 7/16. Scanning a SORTED key list makes the answer a
        // function of the program alone; `builtin_variant_owner` then decides
        // which enum wins, rather than leaving it to whichever the allocator
        // handed over first.
        //
        // Two tiers, USER-declared before stdlib/prelude, each sorted by name.
        // The tiering mirrors codegen's own bare-name preference and is needed
        // for the same reason it gives: a user's `MyIoErr.Other` must not be
        // hijacked by the seeded `IoError.Other`. Sorting alone would have
        // decided that collision alphabetically, which is deterministic but
        // wrong — and wrong in a way the old coin flip hid, since it got the
        // user's enum half the time.
        //
        // Only the enums declaring a variant called `name` can answer, so the
        // rest are left out before the sort: this fallback runs for every
        // identifier that is not a local, function or constant (each type
        // name in `Vec.new()`), and sorting every enum each time was a
        // quarter of a `karac build --mir`'s instructions.
        let mut enum_names: Vec<&String> = self
            .env
            .enums
            .iter()
            .filter(|(_, info)| info.variants.iter().any(|(v, _)| v == name))
            .map(|(n, _)| n)
            .collect();
        // Prelude-visible by NAME as well as by the `stdlib_origin` flag:
        // `IoError` and its siblings are listed in `PRELUDE_TYPES` but do
        // not carry the flag, and keying on the flag alone let the seeded
        // `IoError.Other` beat a user's `MyIoErr.Other` alphabetically —
        // deterministic, and the wrong side of the very preference codegen
        // documents.
        let tier = |n: &String| {
            self.env.enums[n].defining_stdlib_origin || is_prelude_type_or_module_name(n)
        };
        enum_names.sort_unstable_by(|a, b| (tier(a), a.as_str()).cmp(&(tier(b), b.as_str())));
        // The built-in owner of a colliding constructor name goes first, so a
        // user enum can never retroactively hijack a bare `None` / `Some` /
        // `Ok` / `Err`. This is the same call the Slice F rule above already
        // makes for primitive TYPE names, for the same stated reason: those
        // identifiers are overwhelmingly the built-in meaning at a use site,
        // and the user's variant stays reachable through the qualified form
        // (`Sink.None`), which `resolve_path_type` resolves before this
        // fallback ever runs.
        if let Some(owner) = Self::builtin_variant_owner(name) {
            if self.env.enums.contains_key(owner) {
                enum_names.retain(|n| n.as_str() != owner);
                // Resolved by direct lookup below, ahead of every user enum.
                enum_names.insert(0, self.env.enums.get_key_value(owner).unwrap().0);
            }
        }
        for enum_name in enum_names {
            let enum_info = &self.env.enums[enum_name];
            for (variant_name, variant_type) in &enum_info.variants {
                if variant_name == name {
                    if is_prelude_type_or_module_name(name) {
                        continue;
                    }
                    let return_args: Vec<Type> = enum_info
                        .generic_params
                        .iter()
                        .map(|p| Type::TypeParam(p.clone()))
                        .collect();
                    let return_ty = Type::Named {
                        name: enum_name.clone(),
                        args: return_args,
                    };
                    match variant_type {
                        VariantTypeInfo::Unit => return return_ty,
                        VariantTypeInfo::Tuple(fields) => {
                            return Type::Function {
                                cross_task: Default::default(),
                                params: fields.clone(),
                                return_type: Box::new(return_ty),
                            };
                        }
                        _ => {}
                    }
                }
            }
        }
        // Distinct-type constructor: `UserId(value)` wraps a base value.
        // The name resolves to a one-argument constructor function
        // `fn(Base) -> UserId`, mirroring a tuple-variant constructor, so the
        // ordinary call-dispatch path checks the argument against the base
        // type and types the result as the (nominal) distinct type. The base
        // is recovered from `env.distinct_bases`. design.md § Distinct Types —
        // "Wrap: `UserId(42)` — constructor syntax".
        if self.env.distinct_bases.contains_key(name) {
            self.check_deprecated_use_at(span, name);
            self.check_unstable_use_at(span, name);
            // A generic distinct type's constructor is generic as a
            // tuple variant's is (`user_variant_value_type`): `fn(Vec[T]) ->
            // Ids[T]`, its `T` solved per call from the base value, so
            // `Ids([1])` is an `Ids[i64]` (B-2026-11-18-43).
            let args: Vec<Type> = self
                .env
                .distinct_params
                .get(name)
                .into_iter()
                .flatten()
                .map(|p| Type::TypeParam(p.clone()))
                .collect();
            let base = self.env.distinct_bases[name].clone();
            return Type::Function {
                cross_task: Default::default(),
                params: vec![base],
                return_type: Box::new(Type::Named {
                    name: name.to_string(),
                    args,
                }),
            };
        }
        // NOTE (B-2026-08-11-6): the type-name-in-value-position diagnostic is
        // NOT raised here, even though this is where such a name lands. This
        // helper is also the fallback inside `resolve_path_type`, which calls it
        // on a path's FIRST segment before later machinery gets its turn —
        // resource dispatch (`RandomSource.next()`) resolves that way, and
        // erroring here rejects it. The silent `Error` is load-bearing for that
        // caller. The diagnostic belongs on the bare-identifier arm of
        // `infer_expr`, which is reached only when the identifier really is the
        // whole expression; see `type_name_in_value_position_message`.
        //
        // Fallback — likely a name the resolver already handled
        // Return Error silently (resolver already reported it)
        let _ = span;
        Type::Error
    }

    /// `Some(diagnostic)` when `name` is a TYPE used where a value belongs, and
    /// that type has no callable/constructible bare-name form. `None` for
    /// anything legal, so callers can use it as the gate as well as the message.
    ///
    /// The remedy is per-family because the right answer genuinely differs, and
    /// this is the diagnostic a user meets after following the compiler's own
    /// advice: `max(1.5, 2.5)` is rejected with "use the total-order wrapper
    /// `F64`", and `F64(1.5)` is the next thing anyone writes.
    pub(super) fn type_name_in_value_position_message(&self, name: &str) -> Option<String> {
        if !is_prelude_type_or_module_name(name) && !self.is_type_name(name) {
            return None;
        }
        // A USER-DECLARED VARIANT OF THIS NAME OUTRANKS EVERY ARM BELOW,
        // because for that author the name is not a stray type reference —
        // they declared it, and the bare form they wrote is the one the
        // variant-resolution fallback deliberately skips (see the
        // `is_prelude_type_or_module_name` `continue` in
        // `resolve_identifier_type`: the built-in meaning wins the bare name,
        // and the variant stays reachable QUALIFIED). Every arm below would
        // then answer about the type they did not mean — `Span(a, b)` was told
        // to "construct one with `Span.new(…)`", naming the `std.tracing`
        // struct, which has no `new` either, so following the advice produced a
        // SECOND error and no reachable third step. Name the qualified form
        // instead; it is the one edit that compiles.
        if let Some(owner) = self.user_enum_owning_variant(name) {
            // Since B-2026-08-17-7, unit and tuple variants RESOLVE bare at
            // the one call site that surfaces this message (`infer_expr`'s
            // bare-identifier arm checks `user_variant_value_type` first), so
            // the variant reaching this arm as a diagnostic is Struct-shaped —
            // the shape with no bare-call form anywhere. The remedy must name
            // the braced literal; the `(…)` call form it used to suggest is a
            // guaranteed second error for it. Unit/Tuple formats are kept
            // correct anyway for the `fields.rs` gate caller (which discards
            // the text) and any future caller.
            let call = match self.env.enums[&owner]
                .variants
                .iter()
                .find(|(v, _)| v == name)
                .map(|(_, t)| t)
            {
                Some(VariantTypeInfo::Unit) => format!("{owner}.{name}"),
                Some(VariantTypeInfo::Struct(fields)) => match fields.first() {
                    Some((f, _)) => format!("{owner}.{name} {{ {f}: … }}"),
                    None => format!("{owner}.{name} {{ }}"),
                },
                _ => format!("{owner}.{name}(…)"),
            };
            return Some(format!(
                "'{name}' is a type, not a function — it is also a variant of \
                 enum '{owner}', but the bare name resolves to the type, so \
                 construct the variant with `{call}`"
            ));
        }
        // ORDER MATTERS. The prelude arms come FIRST because the baked types
        // are registered in `env.structs` too — keying on that alone told the
        // author to write `F64 { … }` and `Vec { … }`, neither of which is a
        // thing. Only a genuinely user-declared struct reaches the literal arm.
        let msg = match name {
            // The remedy that motivated the row: `max(1.5, 2.5)` is rejected
            // with "use the total-order wrapper `F64`", so `F64(1.5)` is the
            // very next thing written. `F64.from` exists as of B-2026-08-11-8.
            "F64" | "F32" | "F16" | "Bf16" => {
                format!("wrap a float with `{name}.from(x)`")
            }
            // Numeric primitives only — `bool`/`char`/`String` are in
            // PRELUDE_PRIMITIVES too but have no cast from an arbitrary value,
            // so the cast advice would be wrong for them.
            "i8" | "i16" | "i32" | "i64" | "i128" | "u8" | "u16" | "u32" | "u64" | "u128"
            | "usize" | "isize" | "f16" | "bf16" | "f32" | "f64" => {
                format!("a numeric conversion is the cast `x as {name}`, not a call")
            }
            "String" => "build a string with `String.from(x)`, `x.to_string()` or an \
                         f-string"
                .to_string(),
            "bool" | "char" => {
                format!("there is no `{name}` conversion call; compare or match on the value")
            }
            _ if is_prelude_type_or_module_name(name) => {
                format!("construct one with an associated function such as `{name}.new(…)`")
            }
            _ => {
                // A user struct: name a real field, so the literal form is
                // copy-pasteable rather than a gesture.
                let field = self
                    .env
                    .structs
                    .get(name)
                    .and_then(|i| i.fields.first().map(|f| f.0.clone()));
                match field {
                    Some(f) => format!(
                        "it has named fields, so construct it with a struct literal: \
                         `{name} {{ {f}: … }}`"
                    ),
                    None => format!("construct it with a struct literal: `{name} {{ … }}`"),
                }
            }
        };
        Some(format!("'{name}' is a type, not a function — {msg}"))
    }

    /// A struct of one field named where a function goes, Rust's tuple-struct
    /// constructor passed as a value (`.map(Reverse)`): the closure that
    /// builds it, `|x| Reverse { value: x }` (B-2026-11-15-86).
    pub(super) fn one_field_struct_as_fn(
        &self,
        name: &str,
        span: &crate::token::Span,
    ) -> Option<crate::resolver::TextEdit> {
        if is_prelude_type_or_module_name(name) || self.user_enum_owning_variant(name).is_some() {
            return None;
        }
        let info = self.env.structs.get(name)?;
        let [(field, _, _)] = info.fields.as_slice() else {
            return None;
        };
        Some(crate::resolver::TextEdit {
            offset: span.offset,
            length: span.length,
            replacement: format!("|x| {name} {{ {field}: x }}"),
        })
    }

    /// The USER-declared enum that declares a variant called `name`, if any.
    ///
    /// Stdlib/prelude-owned enums are excluded on purpose: the point is to name
    /// the enum the AUTHOR wrote, so the remedy is an edit they recognize. A
    /// seeded `IoError.Other` is not what someone writing `Other(…)` in their
    /// own file needs pointed at.
    ///
    /// Sorted, so a variant name declared by two user enums always names the
    /// same one rather than whichever the map iterated first — the same
    /// determinism `resolve_identifier_type`'s variant fallback establishes.
    pub(super) fn user_enum_owning_variant(&self, name: &str) -> Option<String> {
        let mut owners: Vec<&String> = self
            .env
            .enums
            .iter()
            .filter(|(n, info)| !info.defining_stdlib_origin && !is_prelude_type_or_module_name(n))
            .filter(|(_, info)| info.variants.iter().any(|(v, _)| v == name))
            .map(|(n, _)| n)
            .collect();
        owners.sort_unstable();
        owners.first().map(|n| (*n).clone())
    }

    /// B-2026-08-17-7 — the value/constructor type of a USER-declared enum
    /// variant whose bare name collides with a prelude type, for the ONE
    /// position where that name can only mean the variant: a bare identifier
    /// that is the whole expression (which is also how `infer_call` types a
    /// call's callee). `None` for every name the built-ins genuinely own.
    ///
    /// This deliberately does NOT live in `resolve_identifier_type`'s variant
    /// fallback, whose prelude skip is load-bearing for a different caller:
    /// that helper also resolves a path's FIRST segment, where `String` in
    /// `String.from(...)` must stay the type even when `Json.String(String)`
    /// exists — the Slice F scenario its comment documents. Here, by
    /// contrast, the identifier is the entire expression, so a type or module
    /// name has no legal meaning at all; before this fallback every one of
    /// these shapes was an error (B-2026-08-11-6's diagnostic, with
    /// B-2026-08-17-5's qualified-form remedy). Resolving them can therefore
    /// change no working program — it converts exactly the erroring set, and
    /// it converts it to the meaning PATTERN position has always given the
    /// same bare name (`match t { Span(n, w) => .. }` binds the user's
    /// variant), closing the positional asymmetry the row measured.
    ///
    /// Exclusions, each load-bearing:
    ///   - `builtin_variant_owner` names (`Some`/`None`/`Ok`/`Err`): the
    ///     built-in variant IS bare-callable, resolves fine, and never
    ///     reaches the error path — listed here for the reader, not the code.
    ///   - stdlib-origin and prelude-NAMED enums: only a variant the USER
    ///     declared can outrank a prelude name they also chose to use.
    ///   - `Struct`-shaped variants: no bare-call form exists for them
    ///     anywhere, so they keep the diagnostic (with -5's qualified-form
    ///     remedy) rather than resolving to something uncallable.
    ///
    /// Owner choice mirrors `user_enum_owning_variant` (sorted, first) so the
    /// diagnostic and the resolution can never name different enums.
    pub(super) fn user_variant_value_type(&self, name: &str) -> Option<Type> {
        if Self::builtin_variant_owner(name).is_some() {
            return None;
        }
        let owner = self.user_enum_owning_variant(name)?;
        let enum_info = &self.env.enums[&owner];
        let (_, variant_type) = enum_info.variants.iter().find(|(v, _)| v == name)?;
        let return_args: Vec<Type> = enum_info
            .generic_params
            .iter()
            .map(|p| Type::TypeParam(p.clone()))
            .collect();
        let return_ty = Type::Named {
            name: owner.clone(),
            args: return_args,
        };
        match variant_type {
            VariantTypeInfo::Unit => Some(return_ty),
            VariantTypeInfo::Tuple(fields) => Some(Type::Function {
                cross_task: Default::default(),
                params: fields.clone(),
                return_type: Box::new(return_ty),
            }),
            VariantTypeInfo::Struct(_) => None,
        }
    }

    /// `Enum[Args].Variant` — a qualified FIELD-LESS enum-variant constant
    /// whose type arguments are given EXPLICITLY at the use site rather than
    /// left for inference (B-2026-09-13-25; design.md § 588 lists this as a
    /// valid argument form, and B-2026-08-21-53 made the qualified spelling the
    /// documented way to pin type arguments).
    ///
    /// WHY IT CANNOT JUST GO THROUGH [`Self::resolve_path_type`]: that path
    /// answers a variant with the enum's DECLARED parameters — `Ho[T]`, a
    /// `Type::TypeParam` per parameter — and relies on the use site to solve
    /// them from the payload. A FIELD-LESS variant has no payload, so there is
    /// nothing to solve from and `Ho.Empty` alone genuinely cannot say which
    /// `Ho[T]` it is. That is exactly the case the explicit spelling exists
    /// for, so here the declared parameters are replaced by the pinned args.
    ///
    /// UNIT VARIANTS ONLY, deliberately. A TUPLE variant already has both its
    /// spellings: `Ho[i64].Full(3)` is a call and resolves through
    /// `try_path_receiver_method` (B-2026-09-12-16), and the bare
    /// `let g = Ho[i64].Full` — a variant used as a first-class function value
    /// — reaches a codegen ICE that has nothing to do with this row: the
    /// UNQUALIFIED, NON-GENERIC `let g = Col.A; g(3)` panics identically at
    /// `closures.rs`'s `into_struct_value`, filed separately. Admitting the
    /// tuple shape here would turn today's clean "cannot infer type parameter
    /// 'T'" into that crash, so it declines and the existing diagnostic stands.
    ///
    /// Returns `None` for anything that is not a two-segment path naming a
    /// unit-shaped variant of a known enum, so every other generic-args path
    /// shape (concrete-type UFCS, `size_of[T]`, …) is untouched.
    pub(super) fn qualified_variant_with_type_args(
        &mut self,
        segments: &[String],
        generic_args: &[GenericArg],
        span: &Span,
    ) -> Option<Type> {
        if segments.len() != 2 {
            return None;
        }
        let enum_info = self.env.enums.get(&segments[0]).cloned()?;
        let (_, variant_type) = enum_info.variants.iter().find(|(n, _)| n == &segments[1])?;
        if !matches!(variant_type, VariantTypeInfo::Unit) {
            return None;
        }
        // Const and shape args cannot appear on an enum's parameter list
        // today, and dropping one silently would bind the WRONG parameter
        // positionally; decline instead and let the ordinary path report.
        let pinned: Vec<Type> = generic_args
            .iter()
            .map(|a| match a {
                GenericArg::Type(t) => Some(self.lower_type_expr(t, &[])),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        if pinned.len() != enum_info.generic_params.len() {
            // Report rather than decline. Declining would fall through to
            // `resolve_path_type`, which answers with the enum's DECLARED
            // parameters and lets inference solve them from the annotation —
            // so `Ho[i64, u8].Empty` would be silently accepted as `Ho[i64]`,
            // while the call spelling `Ho[i64, u8].Full(3)` rejects the same
            // mistake with "cannot construct `Ho[i64]` as `Ho[i64, u8]`".
            self.type_error(
                format!(
                    "enum '{}' takes {} type argument(s), but {} were given",
                    segments[0],
                    enum_info.generic_params.len(),
                    pinned.len()
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return Some(Type::Error);
        }
        Some(Type::Named {
            name: segments[0].clone(),
            args: pinned,
        })
    }

    pub(super) fn resolve_path_type(&mut self, segments: &[String], span: &Span) -> Type {
        // A path through a type alias names the target's members: with
        // `type OldE = NetE;`, `OldE.B` is `NetE.B` (B-2026-10-15-50).
        if segments.len() >= 2 {
            if let Some(target) = self.alias_path_head(&segments[0]) {
                let mut segs = segments.to_vec();
                segs[0] = target;
                return self.resolve_path_type(&segs, span);
            }
        }
        // Value-binding-rooted field path — `F.value`, `CFG.max`,
        // `OUTER.inner.field`, where the leading segment is a value binding
        // (uppercase local or module-level `let`), not a type. The parser
        // consumes an uppercase-led dotted chain greedily into a single
        // multi-segment `Path` (`src/parser/exprs.rs` — the `while
        // self.eat(&Token::Dot)` loop), so `let F: Foo = Foo { value: 5 };
        // let x: i64 = F.value;` arrives here as `Path([F, value])` rather
        // than a `FieldAccess`, and `OUTER.inner.field` as a 3-segment
        // `Path`. Sibling of the uppercase-receiver method-dispatch arm in
        // `infer_call`: that arm covers `Call(Path)` shapes
        // (`REGISTRY.insert(k, v)`), this one covers bare-Path field reads.
        // Without it the trailing segments are dropped at the
        // `resolve_identifier_type(first)` fallthrough below and the path
        // resolves to the *binding's* type instead of the *field's* type, so
        // an annotated binding fails with `expected 'i64', found 'Foo'`.
        // Codegen's `compile_path_expr` already lowers `Path([BINDING,
        // field])` correctly against `module_bindings`, so the fix is
        // typechecker-only. The predicate is the same one the method-dispatch
        // arm reuses; it excludes known type names, so the enum-variant /
        // associated-fn dispatch in the `len() == 2` block below is untouched.
        // Surfaced by slice-10 `test_e2e_modbind_struct_literal`.
        if segments.len() >= 2 && self.path_first_segment_is_value_binding(&segments[0]) {
            let mut current = self.resolve_identifier_type(&segments[0], span);
            let mut walked_all = true;
            for member in &segments[1..] {
                let Type::Named {
                    name: struct_name, ..
                } = &current
                else {
                    // Non-struct intermediate (tuple, primitive, …) — bail to
                    // the existing identifier-resolution path unchanged.
                    walked_all = false;
                    break;
                };
                let Some(struct_info) = self.env.structs.get(struct_name).cloned() else {
                    walked_all = false;
                    break;
                };
                let field = struct_info
                    .fields
                    .iter()
                    .find(|(fname, _, _)| fname == member);
                match field {
                    Some((_, ftype, is_pub)) => {
                        if !is_pub {
                            self.check_cross_module_field_access(struct_name, member, span);
                        }
                        current = ftype.clone();
                    }
                    None => {
                        // Known struct, unknown field — same diagnostic ordinary
                        // field access uses, keyed off the receiver's type (not a
                        // "type 'Foo' is not callable" misdirection).
                        let available: Vec<&str> = struct_info
                            .fields
                            .iter()
                            .map(|(n, _, _)| n.as_str())
                            .collect();
                        self.type_error(
                            format!(
                                "no field '{}' on struct '{}', available fields: {}",
                                member,
                                struct_name,
                                available.join(", ")
                            ),
                            *span,
                            TypeErrorKind::UndefinedField,
                        );
                        return Type::Error;
                    }
                }
            }
            if walked_all {
                return current;
            }
        }

        if segments.len() == 2 {
            let type_name = &segments[0];
            let member = &segments[1];

            // `T.default()` with `T` a type parameter: the parameter's own
            // value, never a type or value the program happens to name `T`
            // (an `enum V`, a bare variant `V`).
            if self
                .node_generic_frames
                .get(self.current_generic_frame as usize)
                .is_some_and(|f| f.iter().any(|p| p == type_name))
            {
                if member == "default" {
                    return Type::Function {
                        cross_task: Default::default(),
                        params: Vec::new(),
                        return_type: Box::new(Type::TypeParam(type_name.clone())),
                    };
                }
                // No bound declares the member: say so, rather than leave
                // an untyped callee for lowering to fail on (B-2026-11-09-4).
                let bounds = self
                    .enclosing_bounds
                    .get(type_name)
                    .cloned()
                    .unwrap_or_default();
                let traits: Vec<String> = bounds
                    .iter()
                    .filter_map(|b| b.path.last().cloned())
                    .collect();
                if !traits
                    .iter()
                    .any(|t| self.find_trait_method(t, member).is_some())
                {
                    let msg = if traits.is_empty() {
                        format!(
                            "no associated function `{member}` on type parameter `{type_name}`, \
                             which has no bounds: a bound whose trait declares `{member}` \
                             (`{type_name}: Trait`) makes `{type_name}.{member}` callable"
                        )
                    } else {
                        let named = traits
                            .iter()
                            .map(|t| format!("`{t}`"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "no associated function `{member}` on type parameter \
                             `{type_name}`: its bounds ({named}) declare none"
                        )
                    };
                    self.type_error(msg, *span, crate::typechecker::TypeErrorKind::NoMethodFound);
                }
                return Type::Error;
            }

            // `ExitCode.SUCCESS` / `ExitCode.FAILURE` — paren-free
            // associated constants of the `ExitCode` distinct type
            // (Phase-8 entry-point contract Slice B). Parsed as a
            // 2-segment `Path` (not a `FieldAccess`, since `ExitCode` is
            // a known type name). Resolve to the `ExitCode` type itself
            // — NOT the bare `i32` base — so `main() -> ExitCode {
            // ExitCode.SUCCESS }` type-checks. The interpreter / codegen
            // sibling intercepts yield the matching `0` / `1`.
            if crate::prelude::lookup_exitcode_const(type_name, member).is_some() {
                return Type::Named {
                    name: type_name.clone(),
                    args: Vec::new(),
                };
            }

            // Check for enum variant. Generic enums thread their declared
            // type parameters through the return type's `args` so call-site
            // inference can solve them (see `infer_call`).
            if let Some(enum_info) = self.env.enums.get(type_name).cloned() {
                for (variant_name, variant_type) in &enum_info.variants {
                    if variant_name == member {
                        let return_args: Vec<Type> = enum_info
                            .generic_params
                            .iter()
                            .map(|p| Type::TypeParam(p.clone()))
                            .collect();
                        let return_ty = Type::Named {
                            name: type_name.clone(),
                            args: return_args,
                        };
                        match variant_type {
                            VariantTypeInfo::Unit => return return_ty,
                            VariantTypeInfo::Tuple(fields) => {
                                // B-2026-09-14-3. `Type::Function` is the right
                                // answer for the CONSTRUCTION form `Col.A(3)`,
                                // which is what `infer_call` asks for. As a
                                // VALUE it was a promise no backend keeps: the
                                // interpreter reports "path 'Col.A' has no
                                // interpreter evaluation rule", and codegen
                                // either panics in `closures.rs`'s
                                // `into_struct_value` (a local binding) or
                                // fails LLVM module verification (an argument
                                // or a return). A clean `karac check` followed
                                // by a compiler panic is the worst of the three
                                // outcomes, so refuse it here and name the
                                // closure form, which works on every backend.
                                if !std::mem::take(&mut self.variant_ctor_in_callee) {
                                    let params: Vec<String> =
                                        (0..fields.len()).map(|i| format!("a{i}")).collect();
                                    let joined = params.join(", ");
                                    // The closure is the fix, so `karac fix`
                                    // writes it (B-2026-11-26-66).
                                    self.type_error_with_fix_it(
                                        format!(
                                            "enum variant constructor '{type_name}.{member}' cannot be used as a \
                                             function value — wrap it in a closure: \
                                             `|{joined}| {type_name}.{member}({joined})`"
                                        ),
                                        *span,
                                        TypeErrorKind::TypeMismatch,
                                        super::FixIt {
                                            span: *span,
                                            replacement: format!(
                                                "|{joined}| {type_name}.{member}({joined})"
                                            ),
                                        },
                                    );
                                    return Type::Error;
                                }
                                return Type::Function {
                                    cross_task: Default::default(),
                                    params: fields.clone(),
                                    return_type: Box::new(return_ty),
                                };
                            }
                            _ => {}
                        }
                    }
                }
            }

            // Check for associated function (from impl). No call-site args
            // context — type_name comes from a Path expression without
            // generic args. Theme-4 conservative: only generic-on-name
            // impls participate; specialized impls (`impl Foo for
            // Bar[i32]`) need an args-aware path-expr lookup that this
            // site doesn't carry.
            // Find the impl first: the stability check below needs `&mut
            // self`, and cloning every impl to get there was most of this
            // function's time.
            // An inherent function hides a trait's of the same name at
            // `T.name` (design.md § Associated functions), whichever impl
            // comes first; `Trait.name` names the trait's (B-2026-11-20-65).
            // `String.from` named as a value (`.map(String.from)`, Rust's
            // `.map(String::from)`) converts whatever its use passes: a
            // string, a `String` or a `char`, as the call does. Its one
            // registered impl is `From[char]`, which would type every such
            // value as taking a `char`; its parameter is left open for the
            // use to fix instead, and the MIR builder picks the library
            // wrapper for it (B-2026-11-20-151).
            // A built-in type's method named as a value (`String.len`,
            // `Str.to_string`, `String.trim`) is the library function that
            // stands for it, ahead of a library impl's method of that name,
            // whose receiver is not the built-in type (B-2026-11-24-7).
            if let Some(t) = self.builtin_method_value(type_name, member, *span) {
                return t;
            }
            if type_name == "String" && member == "from" {
                return Type::Function {
                    cross_task: Default::default(),
                    params: vec![self.env.fresh_type_var()],
                    return_type: Box::new(Type::Str),
                };
            }
            let applies = |imp: &ImplInfo| {
                imp.target_type == *type_name
                    && imp.target_args.is_empty()
                    && imp.methods.contains_key(member)
                    && self.env.ufcs_admits(imp, member)
            };
            let found = self
                .env
                .impls
                .iter()
                .position(|imp| imp.trait_name.is_none() && applies(imp))
                .or_else(|| self.env.impls.iter().position(applies));
            if let Some(i) = found {
                if self.env.impls[i].trait_name.is_none() {
                    let type_name = type_name.clone();
                    self.check_cross_module_method_access(&type_name, member, span);
                }
                let target_generic_args = self.env.impls[i].target_generic_args.clone();
                let sig = self.env.impls[i].methods[member].clone();
                // Phase-8 line 96 — associated-function use-site
                // stability lint (`Server.serve_static(...)` and any
                // other `Type.method(...)` assoc call). This path
                // never touches `method_callee_types`, so the check
                // keys directly off the resolved `(type_name, member)`.
                self.check_method_stability(type_name, member, span);
                // `fn new() -> Self` in an inherent impl: `Self` names
                // the impl target here as it does in the body, written
                // with the impl's own params (`Pair[T]`), the same
                // shape a spelled-out `-> Pair[T]` lowers to.
                // `Slice[T]` is its own type, not a named one: a receiver
                // written `Named("Slice")` matched no slice (B-2026-12-03-48).
                let target = match (type_name.as_str(), target_generic_args.as_slice()) {
                    ("Slice", [element]) => Type::Slice {
                        element: Box::new(element.clone()),
                        mutable: false,
                    },
                    // `String` is the built-in string type, not a named
                    // one (`String.retain`'s receiver is `mut ref String`).
                    (name, []) if self.primitive_type(name).is_some() => {
                        self.primitive_type(name).unwrap_or(Type::Error)
                    }
                    _ => Type::Named {
                        name: type_name.clone(),
                        args: target_generic_args,
                    },
                };
                // design.md §7 Function values: "User.validate is a function
                // whose first parameter is the receiver". The signature
                // leaves `self` out, so a method named as a value takes it
                // back, in the mode it declares (B-2026-11-04-64).
                let receiver = self
                    .inherent_self_param(type_name, member)
                    .map(|m| match m {
                        SelfParam::Owned => target.clone(),
                        SelfParam::Ref => Type::Ref(Box::new(target.clone())),
                        // A slice's `mut ref self` is the writable view,
                        // as `m[..].rotate_left(1)` passes it.
                        SelfParam::MutRef => match &target {
                            Type::Slice { element, .. } => Type::Slice {
                                element: element.clone(),
                                mutable: true,
                            },
                            t => Type::MutRef(Box::new(t.clone())),
                        },
                    });
                // A generic impl's parameters are open in the value
                // (`Wrap.get` is `Fn(Wrap[?T]) -> ?T`), solved by its use
                // as a call's are; left as the impl's own `T` they could
                // never match a concrete `Wrap[i64]`.
                // Named as a value, the method's own parameters are open
                // too, and the value owes the impl's bounds and the
                // method's as a call does, on what its use solves them to
                // (B-2026-12-04-71).
                let as_value = !self.variant_ctor_in_callee;
                let mut subs = HashMap::new();
                let mut name_to_id = HashMap::new();
                if receiver.is_some() || as_value {
                    let mut names: Vec<String> = self.env.impls[i]
                        .generic_params
                        .iter()
                        .flat_map(|g| g.params.iter().map(|p| p.name.clone()))
                        .collect();
                    if as_value {
                        names.extend(sig.generic_params.iter().cloned());
                    }
                    for n in names {
                        let var = self.env.fresh_type_var();
                        if let Type::TypeVar(id) = var {
                            name_to_id.insert(n.clone(), id);
                        }
                        subs.insert(n, super::types::SubstValue::Type(var));
                    }
                }
                if as_value && !name_to_id.is_empty() {
                    let mut constraints: Vec<crate::ast::WhereConstraint> = self.env.impls[i]
                        .generic_params
                        .iter()
                        .flat_map(|g| g.params.iter())
                        .filter(|p| !p.bounds.is_empty())
                        .map(|p| crate::ast::WhereConstraint::TypeBound {
                            type_name: p.name.clone(),
                            bounds: p.bounds.clone(),
                            span: *span,
                        })
                        .collect();
                    if let Some(wc) = &sig.where_clause {
                        constraints.extend(wc.constraints.iter().filter(|c| {
                            matches!(c, crate::ast::WhereConstraint::TypeBound { type_name, .. }
                                if name_to_id.contains_key(type_name))
                        }).cloned());
                    }
                    if !constraints.is_empty() {
                        let id_to_name =
                            name_to_id.iter().map(|(n, id)| (*id, n.clone())).collect();
                        self.deferred_call_bounds.push(super::DeferredCallBounds {
                            constraints,
                            name_to_id,
                            id_to_name,
                            const_id_to_name: HashMap::new(),
                            receiver_subs: HashMap::new(),
                            node: None,
                            span: *span,
                        });
                    }
                }
                let open = |t: Type| {
                    let t = Self::resolve_self_in_type(t, &target);
                    if subs.is_empty() {
                        t
                    } else {
                        super::inference::substitute_type_params(&t, &subs)
                    }
                };
                return Type::Function {
                    cross_task: Default::default(),
                    params: receiver
                        .into_iter()
                        .map(&open)
                        .chain(sig.params.iter().map(|p| open(p.clone())))
                        .collect(),
                    return_type: Box::new(open(sig.return_type.clone())),
                };
            }

            // Module-path free functions registered as "module.fn" in the
            // function table — `process.exit`, `env.args`, `env.var`. The
            // ambient effect-resource methods (`Stdin.read_line`,
            // `FileSystem.write`, …) used to land here too, but the slice-1
            // through slice-3 migration moved every `Type.method` entry into
            // `env.impls` via baked source, so this fallback now only serves
            // module-path free functions.
            let dotted = format!("{}.{}", type_name, member);
            if let Some(sig) = self.env.functions.get(&dotted) {
                return Type::Function {
                    cross_task: Default::default(),
                    params: sig.params.clone(),
                    return_type: Box::new(sig.return_type.clone()),
                };
            }

            // User effect-resource method dispatch: `R.method(args)`
            // where `R` is a user-declared `effect resource`. Resolve the
            // method signature from the resource's provider trait
            // (`effect resource R: Trait;`) or, for a trait-less
            // resource, from a representative override impl recovered by
            // the env-build `with_provider` pre-scan. Returning a real
            // `Type::Function` here is what types an untyped
            // `let got = Store.lookup(1)` binding — without it the call
            // collapsed to the silent `Type::Error` fallthrough, the
            // `method_unwrap_inner_types` side-table never populated, and
            // codegen failed with "no handler for method 'is_some'"
            // (bugs.md). Unresolvable shapes (no trait, no statically
            // visible override) keep the pre-existing permissive
            // fallthrough so nothing that typechecked before is rejected.
            if let Some(bounds) = self.user_effect_resources.get(type_name).cloned() {
                if self.cli_lint_overrides.strict_core
                    && !self.core_resource_call_ok(type_name, &bounds, member, span)
                {
                    return Type::Error;
                }
                if let Some((params, return_type)) =
                    self.resource_dispatch_signature(type_name, &bounds, member)
                {
                    return Type::Function {
                        cross_task: Default::default(),
                        params,
                        return_type: Box::new(return_type),
                    };
                }
            }

            // None of the special arms matched. If `type_name` is a known
            // type — registered enum, registered struct, prelude primitive,
            // or prelude type — emit a clean "no associated function"
            // diagnostic instead of falling through to the silent
            // identifier-resolution path below (which returns `Type::Error`
            // with no user-facing diagnostic). Without this, a call like
            // `String.from_utf8(buf)` (spec'd in design.md but not yet
            // implemented in `runtime/stdlib/`) or any typo
            // (`String.totally_made_up_method(buf)`) propagates a
            // permissive sentinel type, and the user sees the failure
            // first in *codegen* with a misleading "no handler for
            // method 'unwrap' on variable 'x'" — sending future debuggers
            // chasing a phantom heap-payload codegen bug instead of the
            // actual missing / typo'd stdlib API. Surfaced 2026-05-22
            // building the kata-91 bench mirror. Paired with the
            // `Pipeline::has_fatal_errors` extension in `src/cli.rs` —
            // without that companion change, `cmd_build` runs codegen
            // after collecting non-fatal typecheck errors and the
            // codegen failure still wins the user's stderr.
            //
            // **Ambient resource exemption.** Names in
            // `PRELUDE_EFFECT_RESOURCES` (`Clock`, `RandomSource`,
            // `FileSystem`, …) are explicitly *not* gated by this
            // check. At a `with_provider[R](provider, || …)` site (and
            // in the REPL's `:provide R = T {}` flow), the runtime
            // substitutes a user-supplied type whose method surface
            // can name *any* identifier — the typechecker has no way
            // to know which methods that provider will eventually
            // implement, so the original silent fallthrough is
            // load-bearing for this dispatch shape. Without the
            // exemption, `Clock.now()` / `RandomSource.next()` /
            // `:provide RandomSource = FakeRng {}` followed by
            // `RandomSource.next()` all break at typecheck.
            // design.md § `Default`: `T.default()` on a scalar, `String` or a
            // standard collection is its zero or empty value
            // (B-2026-10-13-27). A library impl of `default` won above.
            // A standard collection's or `String`'s `new`, named as a value
            // (`or_insert_with(Vec.new)`, design.md § Standard Data
            // Structures), is the same empty constructor (B-2026-10-06-118).
            let empty_ctor = member == "new"
                && matches!(
                    type_name.as_str(),
                    "Vec" | "VecDeque" | "Set" | "SortedSet" | "Map" | "SortedMap" | "String"
                );
            if member == "default" || empty_ctor {
                if let Some(t) = self.builtin_default_type(type_name) {
                    return Type::Function {
                        cross_task: Default::default(),
                        params: Vec::new(),
                        return_type: Box::new(t),
                    };
                }
            }
            // The v2 `Stdio` is a handle with constructors where the legacy
            // one was an enum (B-2026-10-15-6): `Stdio.Piped` is
            // `Stdio.piped()`.
            if type_name == "Stdio" && matches!(member.as_str(), "Inherit" | "Null" | "Piped") {
                let lower = member.to_lowercase();
                // The constructor may have been pruned from the appended
                // library, which keeps a method only when the program spells
                // it (`library_prune`), and `Piped` does not spell `piped`
                // (B-2026-11-16-186).
                let constructor = self
                    .env
                    .impls
                    .iter()
                    .any(|imp| imp.target_type == "Stdio" && imp.methods.contains_key(&lower))
                    || self
                        .pruned_library_methods
                        .get("Stdio")
                        .is_some_and(|m| m.contains(&lower));
                if constructor {
                    self.type_error_with_fix_it(
                        format!(
                            "no associated function '{member}' on type 'Stdio'; `Stdio` is \
                             built by a constructor now: write `Stdio.{lower}()`"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: *span,
                            replacement: format!("Stdio.{lower}()"),
                        },
                    );
                    return Type::Error;
                }
            }
            // Rust's `Duration::from_millis` / `from_secs` / `from_micros` /
            // `from_nanos` are Kāra's `Duration.ms` / `secs` / `us` / `ns`
            // (kata 1114, B-2026-11-11-33). The float constructors have no
            // Kāra twin.
            if type_name == "Duration" && self.local_scope.lookup(type_name).is_none() {
                let kara = match member.as_str() {
                    "from_millis" => Some("ms"),
                    "from_secs" => Some("secs"),
                    "from_micros" => Some("us"),
                    "from_nanos" => Some("ns"),
                    _ => None,
                };
                let has = |m: &str| {
                    self.env
                        .impls
                        .iter()
                        .any(|imp| imp.target_type == "Duration" && imp.methods.contains_key(m))
                        || self
                            .pruned_library_methods
                            .get("Duration")
                            .is_some_and(|p| p.contains(m))
                };
                if let Some(k) = kara.filter(|k| has(k)) {
                    // The path's span runs to the call's `)`, so the fix
                    // covers `Duration.from_millis` alone and keeps `(n)`.
                    let path = Span {
                        length: span.length.min(type_name.len() + 1 + member.len()),
                        ..*span
                    };
                    self.type_error_with_fix_it(
                        format!(
                            "no associated function '{member}' on type 'Duration'; Rust's \
                             `Duration::{member}` is Kāra's `Duration.{k}`"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: path,
                            replacement: format!("Duration.{k}"),
                        },
                    );
                    return Type::Error;
                }
                if matches!(member.as_str(), "from_secs_f64" | "from_secs_f32") && has("ms") {
                    self.type_error(
                        format!(
                            "no associated function '{member}' on type 'Duration': Kāra's \
                             `Duration` is built from whole units, `Duration.secs(n)`, \
                             `Duration.ms(n)`, `Duration.us(n)` or `Duration.ns(n)`"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    return Type::Error;
                }
            }
            // A `PriorityQueue` is built smallest first by `new` and largest
            // first by `max_first`; a direction guessed into the
            // constructor's name (`PriorityQueue.min()`, kata 1673) is
            // pointed at the one it means.
            if type_name == "PriorityQueue" && self.local_scope.lookup(type_name).is_none() {
                let kara = match member.as_str() {
                    "min" | "min_first" | "min_heap" | "smallest_first" => Some("new"),
                    "max" | "max_heap" | "largest_first" => Some("max_first"),
                    _ => None,
                };
                let has = |m: &str| {
                    self.env.impls.iter().any(|imp| {
                        imp.target_type == "PriorityQueue" && imp.methods.contains_key(m)
                    }) || self
                        .pruned_library_methods
                        .get("PriorityQueue")
                        .is_some_and(|p| p.contains(m))
                };
                if let Some(k) = kara.filter(|k| has(k)) {
                    let path = Span {
                        length: span.length.min(type_name.len() + 1 + member.len()),
                        ..*span
                    };
                    let order = if k == "new" { "smallest" } else { "largest" };
                    self.type_error_with_fix_it(
                        format!(
                            "no associated function '{member}' on type 'PriorityQueue'; a queue \
                             that pops the {order} first is `PriorityQueue.{k}()` \
                             (`new` pops the smallest first, `max_first` the largest)"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: path,
                            replacement: format!("PriorityQueue.{k}"),
                        },
                    );
                    return Type::Error;
                }
            }
            // B-2026-10-14-55: the library declares every method an ambient
            // resource has, so any other name is a typo, as it is through the
            // lowercase module (`clock.bogus()`).
            if self.library_methods_from_source
                && crate::prelude::PRELUDE_EFFECT_RESOURCES.contains(&type_name.as_str())
                && self.local_scope.lookup(type_name).is_none()
            {
                let known = self.env.impls.iter().any(|imp| {
                    imp.target_type == *type_name
                        && imp.target_args.is_empty()
                        && imp.methods.contains_key(member)
                }) || self
                    .env
                    .functions
                    .contains_key(&format!("{type_name}.{member}"));
                if !known {
                    self.type_error(
                        format!("no method '{member}' on resource '{type_name}'"),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    return Type::Error;
                }
            }
            if self.is_known_type_name(type_name)
                && !crate::prelude::PRELUDE_EFFECT_RESOURCES.contains(&type_name.as_str())
                // A comptime-derived type's associated fns (e.g. a derived
                // `decode`) are synthesized after typecheck — its surface is
                // open, so don't claim the function is missing.
                && !self.type_has_comptime_derive(type_name)
            {
                // B-2026-11-14-6 — `Array.filled(n, v)` guessed from
                // `Vec.filled(n, v)`: a fixed array is the repeat literal.
                // Kata 2164: Rust's `VecDeque::from(v)`, which Kāra builds by
                // `collect`, named instead of a bare refusal.
                // Kata 2279: `PriorityQueue.min_first_from(v)`, the mirror of
                // `max_first_from(v)`, is `from(v)`, which is already
                // smallest first (B-2026-11-18-83); `min_first()` itself is
                // named with the other constructor guesses above.
                // Rust's `OpenOptions::new()` is Kāra's `File.options()`, the
                // same options with nothing set (B-2026-11-27-94).
                if type_name == "OpenOptions" && member == "new" {
                    let path = Span {
                        length: span.length.min(type_name.len() + 1 + member.len()),
                        ..*span
                    };
                    self.type_error_with_fix_it(
                        "no associated function 'new' on type 'OpenOptions': Kāra starts the \
                         options with `File.options()`, nothing set, as Rust's \
                         `OpenOptions::new()` does"
                            .to_string(),
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: path,
                            replacement: "File.options".to_string(),
                        },
                    );
                    return Type::Error;
                }
                let smallest = match (type_name.as_str(), member.as_str()) {
                    ("PriorityQueue", "min_first_from") => Some(("from", "max_first_from")),
                    _ => None,
                };
                if let Some((k, other)) = smallest {
                    let path = Span {
                        length: span.length.min(type_name.len() + 1 + member.len()),
                        ..*span
                    };
                    self.type_error_with_fix_it(
                        format!(
                            "no associated function '{member}' on type 'PriorityQueue': \
                             `PriorityQueue.{k}` is already smallest first, and \
                             `{other}` is the other way (library/collections.md)"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: path,
                            replacement: format!("PriorityQueue.{k}"),
                        },
                    );
                    return Type::Error;
                }
                if super::method_ufcs::builtin_type_has_method(type_name, member) {
                    self.type_error(
                        super::method_ufcs::builtin_method_value_refusal(type_name, member),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    return Type::Error;
                }
                let hint = match (type_name.as_str(), member.as_str()) {
                    ("Array", "filled" | "new" | "with_capacity") => {
                        ": a fixed array is built with the repeat literal `[v; N]`, N a \
                         constant; `Vec.filled(n, v)` is the growable form"
                    }
                    ("String" | "StringSlice", "format" | "Format") => {
                        ": `String.format(\"n=%d\", n)` is Java's and C#'s: Kāra formats with \
                         an f-string, `f\"n={n}\"` (`{n:5}`, `{x:.2}` for widths and \
                         precision, library/strings.md)"
                    }
                    ("VecDeque", "from") => {
                        ": a `VecDeque` is built from a list by `collect` \
                         (`let dq: VecDeque[T] = v.into_iter().collect();`), or by \
                         `VecDeque.new()` and `push_back` (library/collections.md)"
                    }
                    _ => "",
                };
                // A member close to a variant or associated function
                // the type does declare is that name mistyped
                // (`E.Alpa`), and the fix renames it; the special-case
                // hints above already say what to write instead.
                let mut candidates: Vec<String> = self
                    .env
                    .enums
                    .get(type_name)
                    .map(|e| e.variants.iter().map(|(v, _)| v.clone()).collect())
                    .unwrap_or_default();
                candidates.extend(self.env.collect_method_names(type_name, &[]));
                let candidate_refs: Vec<&str> = candidates.iter().map(|n| n.as_str()).collect();
                match (
                    hint.is_empty(),
                    crate::edit_distance::suggest_similar(member, &candidate_refs),
                ) {
                    // Help only: no parser-recorded member span, and
                    // whitespace/alias make an anchored span unsafe.
                    (true, Some(c)) => self.type_error(
                        format!(
                            "no associated function '{}' on type '{}'; did you mean '{c}'?",
                            member, type_name
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    ),
                    _ => self.type_error(
                        format!(
                            "no associated function '{}' on type '{}'{hint}",
                            member, type_name
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    ),
                }
                return Type::Error;
            }
        }
        // First segment as identifier
        if let Some(first) = segments.first() {
            return self.resolve_identifier_type(first, span);
        }
        Type::Error
    }

    /// Resolve the `(params, return_type)` signature for a user
    /// effect-resource dispatch call `R.method(args)`. Trait-ful
    /// resources (`effect resource R: Trait;`) read the trait's method
    /// declaration (user program first, then baked stdlib — via
    /// [`Self::find_trait_method`]) and lower its signature; the
    /// receiver (`self` / `ref self` / `mut ref self`) is not part of
    /// the call-site argument list, so only the declared params lower.
    /// Trait-less resources read the representative override impl
    /// recovered by the env-build `with_provider` pre-scan — its
    /// inherent-impl method signatures are already lowered in
    /// `env.impls`. All overrides of a resource share their lowered
    /// method signatures (the vtable-dispatch invariant), so the
    /// representative is authoritative. `None` when the signature
    /// can't be resolved — callers fall through to the pre-existing
    /// permissive path.
    /// core-semantics.md §14.2 (B-2026-10-20-8): `R.m(..)` calls a method
    /// one of `R`'s bounds declares, whatever a provider type in some binding
    /// has, since the bound is the interface. A resource with no bound has
    /// none to call (§14.1), and an `own self` method cannot be called
    /// through a resource, whose provider is lent. Reports and returns false
    /// otherwise.
    fn core_resource_call_ok(
        &mut self,
        resource: &str,
        bounds: &[crate::ast::ProviderBound],
        member: &str,
        span: &Span,
    ) -> bool {
        // A library resource with no trait yet is the library's gap.
        if bounds.is_empty() && crate::prelude::library_declares_resource(resource) {
            return true;
        }
        let message = if bounds.is_empty() {
            format!(
                "`effect resource {resource};` declares no provider trait, so `{resource}.{member}` \
                 has no method to call (core-semantics.md §14.1, §14.2): declare the trait \
                 its providers implement, `effect resource {resource}: SomeTrait;`, with \
                 `{member}` in it"
            )
        } else {
            let owner = bounds
                .iter()
                .find_map(|b| self.find_trait_method(&b.name, member).map(|m| (b, m)));
            match owner {
                None => {
                    let names = bounds
                        .iter()
                        .map(|b| format!("`{}`", b.name))
                        .collect::<Vec<_>>()
                        .join(" or ");
                    format!(
                        "no bound of `{resource}` declares `{member}`: {resource}'s methods are \
                         those of {names}, whatever a provider type has (core-semantics.md \
                         §14.2). Add `{member}` to the trait"
                    )
                }
                Some((b, m)) if m.self_is_own => format!(
                    "`{}.{member}` takes `own self`, and a provider is lent to the code that \
                     uses `{resource}`, never given (core-semantics.md §14.2): declare it \
                     with `self` or `mut ref self`",
                    b.name
                ),
                Some(_) => return true,
            }
        };
        self.type_error(message, *span, TypeErrorKind::NoMethodFound);
        false
    }

    fn resource_dispatch_signature(
        &mut self,
        resource: &str,
        bounds: &[crate::ast::ProviderBound],
        member: &str,
    ) -> Option<(Vec<Type>, Type)> {
        // A MULTI-BOUND resource (`: A + B`, design.md:7216) dispatches
        // `R.method(..)` through whichever bound declares `method` — the union
        // of the bounds' method sets is the resource's surface, since a
        // provider must implement all of them. `check_effect_resource_bounds`
        // rejects a name declared by two bounds at the DECLARATION, so at most
        // one match survives here and "first that declares it" is also "the
        // only one that declares it". B-2026-08-19-3.
        let owner = bounds
            .iter()
            .find(|b| self.find_trait_method(&b.name, member).is_some())
            .cloned();
        match owner {
            Some(bound) => {
                let trait_name = bound.name.as_str();
                // The resource's declared arguments, for the generic-bound form
                // `effect resource RequestCh: Channel[i64];` (B-2026-08-18-41).
                // Absent for every other resource, and the two branches below
                // are deliberately gated on it so a plain `: Trait` bound
                // lowers exactly as it did before this existed.
                let declared_args = bound.args.clone();
                // The TRAIT's own generic params (`trait Channel[T]` -> ["T"]).
                // These must be IN SCOPE when lowering, or `T` lowers to
                // `Type::Named { name: "T" }` and no substitution can reach it
                // -- `substitute_type_params` rewrites `Type::TypeParam` only.
                // That is why binding the args alone was not enough.
                //
                // Collected only when the resource declared arguments. Adding
                // them unconditionally would also change the UNBOUND case
                // (`effect resource RequestCh: Channel;`), turning a `T` that
                // today is a named type into a free type param -- a different
                // unification result for a program this row is not about.
                let trait_gp: Vec<String> = if declared_args.is_some() {
                    self.find_trait_def(trait_name)
                        .map(|t| Self::generic_param_names(&t.generic_params))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                // Clone the TypeExprs out first: `find_trait_method`
                // borrows `self` and `lower_type_expr` needs `&mut self`.
                let (param_tes, ret_te, mut method_gp) = {
                    let m = self.find_trait_method(trait_name, member)?;
                    (
                        m.params.iter().map(|p| p.ty.clone()).collect::<Vec<_>>(),
                        m.return_type.clone(),
                        Self::generic_param_names(&m.generic_params),
                    )
                };
                method_gp.extend(trait_gp.iter().cloned());
                let params: Vec<Type> = param_tes
                    .iter()
                    .map(|te| self.lower_type_expr(te, &method_gp))
                    .collect();
                let return_type = ret_te
                    .as_ref()
                    .map(|te| self.lower_type_expr(te, &method_gp))
                    .unwrap_or(Type::Unit);
                // Bind the TRAIT's own generic params from the resource's
                // declared arguments — `effect resource RequestCh:
                // Channel[i64];` against `trait Channel[T]` makes `T` mean
                // `i64` at every `RequestCh.send(v)` site. Without this the
                // lowered signature still mentions `T`, which nothing binds,
                // and the call fails with "expected 'T', found 'i64'" — naming
                // a type parameter the user never wrote (B-2026-08-18-41).
                // Empty for a non-generic bound, which is every other resource.
                let subs = self.provider_trait_subs(&trait_gp, declared_args);
                if subs.is_empty() {
                    return Some((params, return_type));
                }
                Some((
                    params
                        .iter()
                        .map(|t| super::inference::substitute_type_params(t, &subs))
                        .collect(),
                    super::inference::substitute_type_params(&return_type, &subs),
                ))
            }
            None => {
                // No bound declares `member`. For a BOUND resource that is a
                // genuine miss (the caller falls through to the permissive
                // path, as it did before multi-bounds existed); only a BARE
                // `effect resource R;` reads a representative override impl.
                if !bounds.is_empty() {
                    return None;
                }
                let override_ty = self.user_resource_override_types.get(resource)?;
                for imp in &self.env.impls {
                    if imp.trait_name.is_none() && imp.target_type == *override_ty {
                        if let Some(sig) = imp.methods.get(member) {
                            return Some((sig.params.clone(), sig.return_type.clone()));
                        }
                    }
                }
                None
            }
        }
    }

    /// Substitution binding a provider trait's generic parameters to the
    /// arguments the resource declared: `trait Channel[T]` +
    /// `effect resource RequestCh: Channel[i64];` yields `{T -> i64}`.
    ///
    /// Empty -- and therefore a no-op at the call site -- when the resource
    /// declared no arguments, which is every resource in the corpus today, or
    /// when the trait's definition could not be found. Both cases leave the
    /// pre-existing permissive behaviour rather than inventing a binding.
    ///
    /// ARITY IS NOT CHECKED HERE. `zip` truncates, so a wrong count would
    /// degrade to binding the prefix; the count is verified once at the
    /// declaration by [`Self::check_effect_resource_trait_arity`], which can
    /// point a diagnostic at the declaration instead of firing once per
    /// dispatch site -- and fires there even for a resource that is declared
    /// but never called.
    fn provider_trait_subs(
        &mut self,
        trait_gp: &[String],
        declared_args: Option<Vec<crate::ast::GenericArg>>,
    ) -> HashMap<String, SubstValue> {
        let Some(args) = declared_args else {
            return HashMap::new();
        };
        let mut subs = HashMap::new();
        for (name, arg) in trait_gp.iter().zip(args.iter()) {
            if let crate::ast::GenericArg::Type(te) = arg {
                let ty = self.lower_type_expr(te, &[]);
                subs.insert(name.clone(), SubstValue::Type(ty));
            }
        }
        subs
    }

    /// True when `name` denotes a known Type-class identifier — a registered
    /// enum or struct, a prelude primitive (e.g. `String`, `i32`), or a
    /// prelude type (e.g. `Option`, `Result`, `Vec`). Used by
    /// `resolve_path_type` to decide whether to surface a clean
    /// "no associated function" diagnostic when a 2-segment `Type.method`
    /// path fails to resolve all of its arms — vs. falling through to the
    /// silent identifier-resolution path used for non-type-shaped paths
    /// (e.g., `obj.field.method()` where the first segment is a value).
    pub(super) fn is_known_type_name(&self, name: &str) -> bool {
        self.env.enums.contains_key(name)
            || self.env.structs.contains_key(name)
            || crate::prelude::PRELUDE_PRIMITIVES.contains(&name)
            || crate::prelude::PRELUDE_TYPES.contains(&name)
    }

    /// True when the struct/enum `type_name` carries a `#[derive(X)]` whose
    /// `derive_<snake(X)>` is a comptime fn (in the user program or the baked
    /// stdlib) — i.e. a comptime-backed derive that synthesizes methods *after*
    /// typecheck (e.g. `#[derive(Message)]` → `encode`/`decode`/`merge`).
    ///
    /// Such a type has an **open** method set the typechecker can't enumerate
    /// (the methods don't exist yet at this phase — the comptime pass adds them
    /// later), so method / associated-function resolution must not report its
    /// members as missing. Mirrors `comptime::collect_derive_fns`'s lookup.
    /// The trade-off — a typo'd method on a comptime-derived type isn't flagged
    /// at typecheck — is the price of the post-typecheck expansion model and is
    /// caught when the generated impl fails to provide it.
    /// Does `type_name` derive `trait_name` through a comptime `derive_*`
    /// function (`#[derive(Serialize)]`), whose impl is spliced in after
    /// type checking?
    pub(super) fn comptime_derives(&self, type_name: &str, trait_name: &str) -> bool {
        let derives = match self.env.structs.get(type_name) {
            Some(s) => s.derived_traits.contains(trait_name),
            None => {
                self.env
                    .enums
                    .get(type_name)
                    .is_some_and(|e| e.derived_traits.contains(trait_name))
                    || self
                        .env
                        .distinct_types
                        .get(type_name)
                        .is_some_and(|t| t.contains(trait_name))
            }
        };
        derives
            && self.is_comptime_derive_fn(&format!(
                "derive_{}",
                crate::comptime::to_snake_case(trait_name)
            ))
    }

    /// Is `fn_name` a comptime function of the program or the stdlib?
    pub(super) fn is_comptime_derive_fn(&self, fn_name: &str) -> bool {
        let in_items = |items: &[Item]| {
            items
                .iter()
                .any(|it| matches!(it, Item::Function(f) if f.is_comptime && f.name == fn_name))
        };
        in_items(&self.program.items)
            || crate::prelude::STDLIB_PROGRAMS
                .iter()
                .any(|(_, p)| in_items(&p.items))
    }

    /// The enum or struct a non-generic type alias names, when `name` is
    /// such an alias heading a path and no value binding shadows it
    /// (B-2026-10-15-50).
    pub(super) fn alias_path_head(&self, name: &str) -> Option<String> {
        if self.env.enums.contains_key(name)
            || self.env.structs.contains_key(name)
            || self.local_scope.lookup(name).is_some()
        {
            return None;
        }
        let mut seen = std::collections::HashSet::new();
        let mut cur = name.to_string();
        while let Some(Type::Named { name: inner, args }) = self.env.type_aliases.get(&cur) {
            if !args.is_empty() || !seen.insert(cur.clone()) || *inner == cur {
                return None;
            }
            cur = inner.clone();
        }
        (cur != name && (self.env.enums.contains_key(&cur) || self.env.structs.contains_key(&cur)))
            .then_some(cur)
    }

    pub(super) fn type_has_comptime_derive(&self, type_name: &str) -> bool {
        let traits = match self.env.structs.get(type_name) {
            Some(s) => &s.derived_traits,
            None => match self.env.enums.get(type_name) {
                Some(e) => &e.derived_traits,
                None => return false,
            },
        };
        if traits.is_empty() {
            return false;
        }
        // Open only until the derive has run: the re-check after expansion
        // sees the generated `impl`, and the surface is closed again
        // (B-2026-10-15-45).
        traits.iter().any(|t| {
            self.is_comptime_derive_fn(&format!("derive_{}", crate::comptime::to_snake_case(t)))
                && !self.program_has_trait_impl(t, type_name)
        })
    }

    /// Whether the program holds `impl <trait_name> for <type_name>`.
    fn program_has_trait_impl(&self, trait_name: &str, type_name: &str) -> bool {
        self.program.items.iter().any(|it| {
            let Item::ImplBlock(b) = it else {
                return false;
            };
            let trait_ok = b
                .trait_name
                .as_ref()
                .and_then(|p| p.segments.last())
                .is_some_and(|n| n == trait_name);
            let type_ok = matches!(&b.target_type.kind, TypeKind::Path(p)
                if p.segments.last().is_some_and(|n| n == type_name));
            trait_ok && type_ok
        })
    }

    /// Predicate for the uppercase-receiver method-dispatch rewrite in
    /// `infer_call`. Returns true when the first segment of a
    /// `Path([X, method])` callee resolves as a value binding rather
    /// than a Type-class root. Locals shadow types by Kara design
    /// (the resolver's scope rule), so the `local_scope` lookup wins
    /// against any same-named type unconditionally; module-level
    /// bindings and `const` declarations live in `env.constants` and
    /// participate when there is no same-named known type (the latter
    /// guard preserves the existing `Vec.new()` / `String.from(...)`
    /// associated-call dispatch). The shape `Vec[i64].new()` carries
    /// `generic_args: Some(...)` so it routes through the UFCS path,
    /// not this one; same for longer paths (`module.Sub.fn()`).
    /// Whether `name` is a type parameter the body being checked can
    /// name: its function's or an enclosing item's, or `Self`.
    pub(super) fn type_param_in_scope(&self, name: &str) -> bool {
        name == "Self"
            || self.enclosing_bounds.contains_key(name)
            || self
                .node_generic_frames
                .get(self.current_generic_frame as usize)
                .is_some_and(|f| f.iter().any(|p| p == name))
    }

    pub(super) fn path_first_segment_is_value_binding(&self, name: &str) -> bool {
        // A type parameter in scope names the type, as `V.default()` does,
        // even where the program has a value (a bare variant `V`) by that name.
        if self
            .node_generic_frames
            .get(self.current_generic_frame as usize)
            .is_some_and(|f| f.iter().any(|p| p == name))
        {
            return false;
        }
        if self.local_scope.lookup(name).is_some() {
            return true;
        }
        self.env.constants.contains_key(name) && !self.is_known_type_name(name)
    }

    // ── Binary / Unary Operators ────────────────────────────────

    /// Element-wise arithmetic on `Vector[T, N]` (design.md § Portable SIMD).
    /// Both operands must be the *same* `Vector[T, N]` type; the result is that
    /// type. Slice 1 supports `+ - * / %`; bitwise ops and comparison-producing
    /// `Mask` results are deferred to later slices. A vector-vs-scalar mix is a
    /// type error (splat-from-scalar is an explicit `Vector::splat` call, not an
    /// implicit broadcast).
    fn infer_vector_binary(
        &mut self,
        op: &BinOp,
        left_ty: &Type,
        right_ty: &Type,
        left: &Expr,
        right: &Expr,
        _span: &Span,
    ) -> Type {
        let is_arith = matches!(
            op,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
        );
        let is_bitwise = matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor);
        let is_shift = matches!(op, BinOp::Shl | BinOp::Shr);
        let is_compare = matches!(
            op,
            BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq | BinOp::Eq | BinOp::NotEq
        );
        if !is_arith && !is_bitwise && !is_shift && !is_compare {
            self.type_error(
                format!(
                    "this operator is not yet supported on Vector[T, N] \
                     (element-wise + - * / % and & | ^ << >> on lanes, comparisons \
                     < <= > >= == != yielding a mask); found operands '{}' and '{}'",
                    type_display(left_ty),
                    type_display(right_ty)
                ),
                left.span,
                TypeErrorKind::InvalidBinaryOp,
            );
            return Type::Error;
        }
        match (left_ty, right_ty) {
            (
                Type::Vector {
                    element: le,
                    lanes: ll,
                },
                Type::Vector {
                    element: re,
                    lanes: rl,
                },
            ) => {
                if le != re || ll != rl {
                    self.type_error(
                        format!(
                            "element-wise vector operators require both operands to be the \
                             same Vector[T, N] type; found '{}' and '{}'",
                            type_display(left_ty),
                            type_display(right_ty)
                        ),
                        right.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                // Bitwise `& | ^` and shifts `<< >>` are integer-lane only —
                // float vectors have no meaningful bit ops. Arithmetic /
                // comparisons stay open to all numeric lanes. (Shift lowers to a
                // per-lane `shl`/`ashr`/`lshr`, so the shift-amount operand is a
                // same-width vector — splat a scalar amount to broadcast it.)
                if (is_bitwise || is_shift) && !matches!(**le, Type::Int(_) | Type::UInt(_)) {
                    self.type_error(
                        format!(
                            "bitwise / shift vector operators (& | ^ << >>) require integer \
                             lanes; Vector element is '{}'",
                            type_display(le)
                        ),
                        left.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                // Comparisons yield a per-lane mask `Vector[bool, N]` (lowers to
                // `<N x i1>`); arithmetic / bitwise return the operand type.
                if is_compare {
                    Type::Vector {
                        element: Box::new(Type::Bool),
                        lanes: ll.clone(),
                    }
                } else {
                    left_ty.clone()
                }
            }
            _ => {
                self.type_error(
                    format!(
                        "element-wise vector arithmetic requires both operands to be Vector[T, N]; \
                         found '{}' and '{}' (use Vector::splat to broadcast a scalar)",
                        type_display(left_ty),
                        type_display(right_ty)
                    ),
                    right.span,
                    TypeErrorKind::TypeMismatch,
                );
                Type::Error
            }
        }
    }

    /// Element-wise arithmetic on `Tensor[T, Shape]`. Only `+ - * /` are
    /// defined (design.md § Numerical Types); the result is a fresh tensor.
    ///
    /// - **Tensor ⊕ Tensor:** exact shape match. Concrete-vs-concrete dim
    ///   mismatch is a static `E_SHAPE`; rank mismatch likewise. `?` dims
    ///   defer to a codegen runtime guard. Both element types must match and
    ///   be numeric. Shape mismatch points at the `broadcast_*` methods
    ///   (a future slice).
    /// - **Tensor ⊕ scalar / scalar ⊕ Tensor:** the scalar is `T` (unsuffixed
    ///   literals promote to `T` via the Q4 rule); result shape = the tensor's.
    ///
    /// Like the shape-transform family, the receiver's rank must be statically
    /// known — bare-`S` / splice shapes get a focused error.
    fn infer_tensor_binary(
        &mut self,
        op: &BinOp,
        left_ty: &Type,
        right_ty: &Type,
        left: &Expr,
        right: &Expr,
        span: &Span,
    ) -> Type {
        if !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
            self.type_error(
                format!(
                    "this operator is not defined on Tensor[T, Shape] — only \
                     element-wise + - * / (and unary -) are supported; found \
                     operands '{}' and '{}'",
                    type_display(left_ty),
                    type_display(right_ty)
                ),
                *span,
                TypeErrorKind::InvalidBinaryOp,
            );
            return Type::Error;
        }

        let left_args = tensor_named_args(left_ty).map(<[Type]>::to_vec);
        let right_args = tensor_named_args(right_ty).map(<[Type]>::to_vec);

        match (left_args, right_args) {
            (Some(la), Some(ra)) => {
                let Some((le, ls)) = self.tensor_static_shape(&la, "this binary operator", span)
                else {
                    return Type::Error;
                };
                let Some((re, rs)) = self.tensor_static_shape(&ra, "this binary operator", span)
                else {
                    return Type::Error;
                };
                if !is_numeric(&le) {
                    self.type_error(
                        format!(
                            "element-wise tensor arithmetic requires a numeric element type, \
                             found '{}'",
                            type_display(&le)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                if le != re {
                    self.type_error(
                        format!(
                            "tensor operands must share an element type; found '{}' and '{}'",
                            type_display(&le),
                            type_display(&re)
                        ),
                        right.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                if ls.len() != rs.len() {
                    self.type_error(
                        format!(
                            "shape rank mismatch in element-wise tensor op: '{}' vs '{}' — \
                             tensor-tensor arithmetic requires the same rank (broadcasting is \
                             not in 0.8; see broadcast_add / broadcast_mul)",
                            type_display(left_ty),
                            type_display(right_ty)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                let mut merged = Vec::with_capacity(ls.len());
                for (i, (l, r)) in ls.iter().zip(rs.iter()).enumerate() {
                    match merge_tensor_dim(l, r) {
                        Ok(d) => merged.push(d),
                        Err(()) => {
                            self.type_error(
                                format!(
                                    "shape dim {} mismatch in element-wise tensor op: '{}' vs \
                                     '{}' — operands must have an identical shape (broadcasting \
                                     is not in 0.8; see broadcast_add / broadcast_mul)",
                                    i,
                                    type_display(left_ty),
                                    type_display(right_ty)
                                ),
                                *span,
                                TypeErrorKind::TypeMismatch,
                            );
                            return Type::Error;
                        }
                    }
                }
                Type::Named {
                    name: "Tensor".to_string(),
                    args: vec![le, Type::Shape(merged)],
                }
            }
            (Some(la), None) => {
                let Some((te, ts)) = self.tensor_static_shape(&la, "this binary operator", span)
                else {
                    return Type::Error;
                };
                if !self.check_tensor_scalar(&te, right_ty, right, span) {
                    return Type::Error;
                }
                Type::Named {
                    name: "Tensor".to_string(),
                    args: vec![te, Type::Shape(ts)],
                }
            }
            (None, Some(ra)) => {
                let Some((te, ts)) = self.tensor_static_shape(&ra, "this binary operator", span)
                else {
                    return Type::Error;
                };
                if !self.check_tensor_scalar(&te, left_ty, left, span) {
                    return Type::Error;
                }
                Type::Named {
                    name: "Tensor".to_string(),
                    args: vec![te, Type::Shape(ts)],
                }
            }
            (None, None) => {
                // The caller only routes here when at least one side is a tensor.
                unreachable!("infer_tensor_binary: neither operand is a tensor")
            }
        }
    }

    /// Extract `(elem, dims)` from a `Tensor[T, Shape]` generic-arg list,
    /// requiring a statically-known, splice-free rank. Emits a focused error
    /// and returns `None` for a bare-`S` / splice shape. `what` names the
    /// operation in the diagnostic.
    fn tensor_static_shape(
        &mut self,
        args: &[Type],
        what: &str,
        span: &Span,
    ) -> Option<(Type, Vec<DimArg>)> {
        match args {
            [elem, Type::Shape(dims)]
                if !dims
                    .iter()
                    .any(|d| matches!(d, DimArg::Splice(_) | DimArg::SpliceVar(_))) =>
            {
                Some((elem.clone(), dims.clone()))
            }
            _ => {
                self.type_error(
                    format!(
                        "{} requires the tensor's rank to be statically known; \
                         a bare-`S` or splice-bearing shape isn't supported here \
                         (rank-polymorphic tensor arithmetic is not in 0.8)",
                        what
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                None
            }
        }
    }

    /// Validate the scalar operand of a `Tensor[T, Shape] ⊕ scalar` op. An
    /// unsuffixed numeric literal promotes to the element type `T` (Q4 rule,
    /// re-recording the literal's span); a typed scalar must already be `T`.
    /// Returns `false` (after emitting a diagnostic) on mismatch.
    fn check_tensor_scalar(
        &mut self,
        elem: &Type,
        scalar_ty: &Type,
        scalar: &Expr,
        span: &Span,
    ) -> bool {
        if !is_numeric(elem) {
            self.type_error(
                format!(
                    "element-wise tensor arithmetic requires a numeric element type, found '{}'",
                    type_display(elem)
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return false;
        }
        if let Some(is_float_const) = Self::unsuffixed_const_scalar_is_float(scalar) {
            // A float constant cannot promote to an integer element type.
            let can_promote = !(is_float_const && matches!(elem, Type::Int(_) | Type::UInt(_)));
            if can_promote {
                self.record_expr_type(&scalar.span, elem);
                return true;
            }
        }
        if Self::typed_scalar_matches_element(scalar_ty, elem) {
            return true;
        }
        self.type_error(
            format!(
                "scalar operand of element-wise tensor arithmetic must match the element \
                 type '{}', found '{}' — cast explicitly with `as {}` (an unsuffixed \
                 literal takes the element type automatically)",
                type_display(elem),
                type_display(scalar_ty),
                type_display(elem)
            ),
            scalar.span,
            TypeErrorKind::TypeMismatch,
        );
        false
    }

    /// B-2026-08-14-14 — does a TYPED scalar operand satisfy an element-wise
    /// op's element type?
    ///
    /// Both `check_tensor_scalar` and `check_column_scalar` documented the rule
    /// as "a typed scalar must already be `T`" and then implemented
    /// `scalar_ty == elem || types_compatible(scalar_ty, elem)`.
    /// `types_compatible` is permissive across the numeric types — correct
    /// while one side is still being solved, wrong once both are fixed — so
    /// every width and every domain was admitted and silently coerced to the
    /// element type. `Tensor[u8] + x` with `x: i64 = 300` typechecked, TRAPPED
    /// with "integer overflow" under `--interp`, and printed 45 from the binary.
    ///
    /// The element type is the answer's type, so a concrete numeric scalar has
    /// to BE it; design.md's literal-promotion section writes this exact
    /// program with a tensor and specifies `arr + x` (typed `i64`, `f64`
    /// element) as "compile error: expected f64, got i64 — add `x as f64`".
    /// Non-numeric or not-yet-concrete operands keep `types_compatible`, which
    /// is where its permissiveness is doing real work.
    /// B-2026-08-14-14 — is this scalar an UNSUFFIXED numeric constant
    /// expression, and is it float-domain? `Some(true)` for a float constant,
    /// `Some(false)` for an integer one, `None` when it is not a constant.
    ///
    /// The promotion this feeds used to key on a BARE literal, which meant
    /// `sv * -1.0` — a unary minus on one — took the typed path instead and was
    /// only accepted because that path fell through to `types_compatible`. Two
    /// `std.autograd` lines are written that way, so tightening the typed path
    /// without widening this one would have rejected the stdlib for a constant
    /// the compiler can see. Same argument, and the same shape, as
    /// B-2026-08-14-12's const-expression exemption: a typed variable is a leaf
    /// that returns `None`, so this cannot swallow the case the gate is for.
    ///
    /// A mixed-domain constant (`2 * 1.5`) reports float, which is what the
    /// caller needs to refuse promoting it into an integer element.
    fn unsuffixed_const_scalar_is_float(expr: &Expr) -> Option<bool> {
        match &expr.kind {
            ExprKind::Integer(_, None) => Some(false),
            ExprKind::Float(_, None) => Some(true),
            ExprKind::Unary { op, operand } => matches!(op, UnaryOp::Neg)
                .then(|| Self::unsuffixed_const_scalar_is_float(operand))
                .flatten(),
            ExprKind::Binary { op, left, right } => {
                if !matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
                ) {
                    return None;
                }
                let l = Self::unsuffixed_const_scalar_is_float(left)?;
                let r = Self::unsuffixed_const_scalar_is_float(right)?;
                Some(l || r)
            }
            _ => None,
        }
    }

    fn typed_scalar_matches_element(scalar_ty: &Type, elem: &Type) -> bool {
        if scalar_ty == elem {
            return true;
        }
        let concrete_numeric =
            |t: &Type| matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_));
        if concrete_numeric(scalar_ty) && concrete_numeric(elem) {
            return false;
        }
        types_compatible(scalar_ty, elem)
    }

    /// Element-wise three-valued-logic arithmetic / comparison on `Column[T]`
    /// (phase-11 Arrow). `+ - * /` yield `Column[T]` (numeric element);
    /// `== != < <= > >=` yield `Column[bool]` (any matching element). Either
    /// form null-propagates at runtime. Col-col requires a shared element
    /// type (length agreement is a runtime check); col-scalar / scalar-col
    /// take a scalar of the element type (unsuffixed literals promote, Q4).
    fn infer_column_binary(
        &mut self,
        op: &BinOp,
        left_ty: &Type,
        right_ty: &Type,
        left: &Expr,
        right: &Expr,
        span: &Span,
    ) -> Type {
        let is_arith = matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div);
        let is_cmp = matches!(
            op,
            BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq
        );
        if !is_arith && !is_cmp {
            self.type_error(
                format!(
                    "this operator is not defined on Column[T] — only element-wise \
                     + - * / (yielding Column[T]) and comparisons == != < <= > >= \
                     (yielding Column[bool]), plus unary -, are supported; found \
                     operands '{}' and '{}'",
                    type_display(left_ty),
                    type_display(right_ty)
                ),
                *span,
                TypeErrorKind::InvalidBinaryOp,
            );
            return Type::Error;
        }
        // The result element type: T for arithmetic, bool for comparison.
        let result = |elem: Type| Type::Named {
            name: "Column".to_string(),
            args: vec![if is_arith { elem } else { Type::Bool }],
        };
        match (
            column_elem(left_ty).cloned(),
            column_elem(right_ty).cloned(),
        ) {
            (Some(le), Some(re)) => {
                if le != re {
                    self.type_error(
                        format!(
                            "column operands must share an element type; found '{}' and '{}'",
                            type_display(&le),
                            type_display(&re)
                        ),
                        right.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                if is_arith && !is_numeric(&le) {
                    self.type_error(
                        format!(
                            "element-wise column arithmetic requires a numeric element type, \
                             found '{}'",
                            type_display(&le)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                result(le)
            }
            (Some(le), None) => {
                if !self.check_column_scalar(&le, right_ty, right, is_arith, span) {
                    return Type::Error;
                }
                result(le)
            }
            (None, Some(re)) => {
                if !self.check_column_scalar(&re, left_ty, left, is_arith, span) {
                    return Type::Error;
                }
                result(re)
            }
            (None, None) => unreachable!("infer_column_binary: neither operand is a column"),
        }
    }

    /// Validate the scalar operand of a `Column[T] ⊕ scalar` op. For
    /// arithmetic the element must be numeric; for comparison any matching
    /// element is fine. An unsuffixed numeric literal promotes to `T` (Q4,
    /// re-recording the literal's span); otherwise the scalar must be `T`.
    fn check_column_scalar(
        &mut self,
        elem: &Type,
        scalar_ty: &Type,
        scalar: &Expr,
        require_numeric: bool,
        span: &Span,
    ) -> bool {
        if require_numeric && !is_numeric(elem) {
            self.type_error(
                format!(
                    "element-wise column arithmetic requires a numeric element type, found '{}'",
                    type_display(elem)
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return false;
        }
        if let Some(is_float_const) = Self::unsuffixed_const_scalar_is_float(scalar) {
            // A float constant cannot promote to an integer element type.
            let can_promote = !(is_float_const && matches!(elem, Type::Int(_) | Type::UInt(_)));
            if can_promote && is_numeric(elem) {
                self.record_expr_type(&scalar.span, elem);
                return true;
            }
        }
        // B-2026-08-14-14 — same rule as the tensor sibling; see
        // `typed_scalar_matches_element`.
        if Self::typed_scalar_matches_element(scalar_ty, elem) {
            return true;
        }
        self.type_error(
            format!(
                "scalar operand of an element-wise column op must match the element \
                 type '{}', found '{}' — cast explicitly with `as {}` (an unsuffixed \
                 literal takes the element type automatically)",
                type_display(elem),
                type_display(scalar_ty),
                type_display(elem)
            ),
            scalar.span,
            TypeErrorKind::TypeMismatch,
        );
        false
    }

    /// True iff `ty` is a generic type parameter whose bounds (in the enclosing
    /// scope) name `trait_name` by its last path segment.
    ///
    /// An in-scope type parameter surfaces as `Type::TypeParam` when lowered in
    /// the param context, but as a bare `Type::Named { name, args: [] }` when it
    /// slips through a different lowering path — e.g. a `let x: T` annotation or
    /// a trait method's `-> T` return checked inside a default body (the
    /// Named-vs-TypeParam trap; cf. `Self` lowering). `enclosing_bounds` doubles
    /// as the authoritative in-scope type-param set (`collect_param_bounds`
    /// pre-populates every param name), so a `Named` whose name is a key there
    /// IS that parameter — accept both spellings.
    pub(super) fn type_param_has_trait_bound(&self, ty: &Type, trait_name: &str) -> bool {
        let Some(name) = self.type_param_name(ty) else {
            return false;
        };
        self.enclosing_bounds.get(name).is_some_and(|bounds| {
            bounds
                .iter()
                .any(|b| b.path.last().is_some_and(|t| t == trait_name))
        })
    }

    /// A type parameter whose bounds make it `Copy` (`T: Copy`, or `T:
    /// Numeric`, whose instances are primitives): a `ref T` operand of an
    /// operator reads as the `T` (core semantics §5.10), as a borrowed
    /// integer does (B-2026-11-19-129).
    pub(super) fn copy_bounded_param(&self, ty: &Type) -> bool {
        self.type_param_has_trait_bound(ty, "Copy") || self.type_param_has_numeric_bound(ty)
    }

    /// For an operand of a type parameter bounded by the operator trait `tr`:
    /// the right operand's type when the bound names one (`Add[D]`), and the
    /// result type, the bound's `Output` (design.md § Operator traits): the
    /// type an `Output = X` in scope fixes, else the projection `T.Output`.
    /// A parameter also bounded by `Numeric` is a primitive, whose `Output`
    /// is itself.
    pub(super) fn bounded_operator_types(&mut self, ty: &Type, tr: &str) -> (Option<Type>, Type) {
        let Some(name) = self.type_param_name(ty).cloned() else {
            return (None, ty.clone());
        };
        let bound = self.enclosing_bounds.get(&name).and_then(|bs| {
            bs.iter()
                .find(|b| b.path.last().is_some_and(|t| t == tr))
                .cloned()
        });
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        let rhs = bound
            .as_ref()
            .and_then(|b| b.generic_args.as_ref())
            .and_then(|args| {
                args.iter().find_map(|a| match a {
                    GenericArg::Type(t) => Some(t.clone()),
                    _ => None,
                })
            })
            .map(|t| self.lower_type_expr(&t, &scope));
        if self.type_param_has_trait_bound(ty, "Numeric") {
            return (rhs, ty.clone());
        }
        let projection = Type::AssocProjection {
            param: name,
            assoc: "Output".to_string(),
            args: Vec::new(),
            receiver_args: Vec::new(),
            trait_name: Some(tr.to_string()),
        };
        (rhs, self.normalize_enclosing_assoc_eqs(&projection))
    }

    /// For an operand of a projection (`I.Item`) that an enclosing where
    /// clause bounds by the operator trait `tr`: the right operand's type
    /// (the bound's type argument, else the projection itself) and the
    /// result, the bound's `Output = X` when it names one, and, for a bound
    /// written bare (`Add`), its span, where `[Output = ..]` goes
    /// (B-2026-11-13-48). `None` when no such bound is in scope.
    pub(super) fn projection_operator_types(
        &mut self,
        ty: &Type,
        tr: &str,
    ) -> Option<(Type, Option<Type>, Option<Span>)> {
        let Type::AssocProjection { param, assoc, .. } = ty else {
            return None;
        };
        let bound = self
            .enclosing_proj_bounds
            .get(&(param.clone(), assoc.clone()))?
            .iter()
            .find(|b| b.path.last().is_some_and(|t| t == tr))?
            .clone();
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        let rhs = bound
            .generic_args
            .as_ref()
            .and_then(|args| {
                args.iter().find_map(|a| match a {
                    GenericArg::Type(t) => Some(t.clone()),
                    _ => None,
                })
            })
            .map(|t| self.lower_type_expr(&t, &scope))
            .unwrap_or_else(|| ty.clone());
        let output = bound
            .assoc_bindings
            .iter()
            .find(|b| b.name == "Output")
            .map(|b| b.ty.clone())
            .map(|t| self.lower_type_expr(&t, &scope));
        let bare =
            (bound.generic_args.is_none() && bound.assoc_bindings.is_empty()).then_some(bound.span);
        Some((rhs, output, bare))
    }

    /// When `ty` is the `Output` of an operator on an in-scope parameter
    /// (`T.Output` from `a + b` under `T: Add`) that no `Output =` fixes: the
    /// parameter, and the edit that has its operator bound say `Output = T`
    /// (`Add` becomes `Add[Output = T]`), which is what a body that wants a
    /// `T` back states (design.md § Operator traits; B-2026-10-27-14). The
    /// bound is `tr`'s when the caller knows the operator; otherwise there is
    /// an edit only when the parameter has one operator bound, since
    /// `T.Output` does not say whose it is.
    pub(super) fn unfixed_operator_output(
        &mut self,
        ty: &Type,
        tr: Option<&str>,
    ) -> Option<(String, Option<FixIt>)> {
        const OPERATORS: [&str; 12] = [
            "Add", "Sub", "Mul", "Div", "Rem", "BitAnd", "BitOr", "BitXor", "Shl", "Shr", "Neg",
            "Not",
        ];
        let Type::AssocProjection {
            param,
            assoc,
            args,
            trait_name: of,
            ..
        } = ty
        else {
            return None;
        };
        if assoc != "Output" || !args.is_empty() {
            return None;
        }
        // The projection's own trait, when it carries one, is the bound to
        // fix (B-2026-10-27-18).
        let tr = of.as_deref().or(tr);
        if self.enclosing_assoc_eqs.keys().any(|(p, a, eq_of)| {
            p == param
                && a == "Output"
                && match (eq_of, tr) {
                    (Some(eq_of), Some(tr)) => eq_of == tr,
                    _ => true,
                }
        }) {
            return None;
        }
        let bounds: Vec<TraitBound> = self
            .enclosing_bounds
            .get(param)?
            .iter()
            .filter(|b| {
                b.fn_sig.is_none()
                    && b.path.last().is_some_and(|t| {
                        OPERATORS.contains(&t.as_str()) && tr.is_none_or(|tr| tr == t)
                    })
            })
            .cloned()
            .collect();
        let [bound] = bounds.as_slice() else {
            return (!bounds.is_empty()).then(|| (param.clone(), None));
        };
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        let mut inside: Vec<String> = Vec::new();
        for a in bound.generic_args.iter().flatten() {
            let GenericArg::Type(t) = a else {
                return Some((param.clone(), None));
            };
            let (errors, warnings) = (self.errors.len(), self.warnings.len());
            let lowered = self.lower_type_expr(t, &scope);
            self.errors.truncate(errors);
            self.warnings.truncate(warnings);
            inside.push(type_display(&lowered));
        }
        inside.push(format!("Output = {param}"));
        Some((
            param.clone(),
            Some(FixIt {
                span: bound.span,
                replacement: format!("{}[{}]", bound.path.join("."), inside.join(", ")),
            }),
        ))
    }

    /// The edit an unfixed operator `Output` asks for, in words.
    pub(super) fn output_fix_hint(param: &str, fix: Option<&FixIt>) -> String {
        match fix {
            Some(fix) => format!("write `{}`", fix.replacement),
            None => format!("give the operator's bound `Output = {param}`"),
        }
    }

    /// Reports `message` with `fix` when there is one.
    pub(super) fn type_error_maybe_fix_it(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        fix: Option<FixIt>,
    ) {
        match fix {
            Some(fix) => self.type_error_with_fix_it(message, span, kind, fix),
            None => self.type_error(message, span, kind),
        }
    }

    /// The name of the in-scope generic type parameter `ty` denotes, under
    /// EITHER of the two spellings the lowering paths produce — see
    /// `type_param_has_trait_bound` for the Named-vs-TypeParam trap.
    /// `None` for anything that is not an in-scope type parameter.
    pub(super) fn type_param_name<'t>(&self, ty: &'t Type) -> Option<&'t String> {
        match ty {
            Type::TypeParam(name) => Some(name),
            Type::Named { name, args }
                if args.is_empty() && self.enclosing_bounds.contains_key(name) =>
            {
                Some(name)
            }
            _ => None,
        }
    }

    /// True iff `a` and `b` denote the SAME in-scope generic type parameter,
    /// whichever spelling each side happens to carry.
    ///
    /// B-2026-09-02-18 — the two spellings are not merely a cosmetic wart:
    /// `Type` derives `PartialEq` structurally, so `Named { name: "T" }` and
    /// `TypeParam("T")` compare UNEQUAL even though they are the same
    /// parameter. Every ordinary type check survives that because
    /// `types_compatible` has a permissive `TypeParam` wildcard, but the
    /// arithmetic arms below deliberately bypass it and demand strict
    /// equality — so a generic prefix sum whose accumulator came from a BODY
    /// annotation (`let mut a: Vec[T] = Vec.new();`, lowered `Named`) added to
    /// a SIGNATURE-lowered operand (`zero: T`, lowered `TypeParam`) was
    /// rejected as "both operands must have the same type, found 'T' and 'T'"
    /// — a message that names the two operands identically because they ARE
    /// identical, and only their internal spelling differed.
    pub(super) fn same_type_param(&self, a: &Type, b: &Type) -> bool {
        match (self.type_param_name(a), self.type_param_name(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
    }

    /// True iff `ty` is a generic type parameter that the enclosing scope's
    /// bounds guarantee is `Copy`.
    ///
    /// `Numeric` counts because design.md § Numerical Types defines it as
    /// `Copy + Add + Sub + Mul + Div + PartialOrd` — a `T: Numeric` parameter
    /// instantiates only to primitive numerics, all of which are `Copy`. It is
    /// spelled out here rather than reached through general trait-alias
    /// expansion because user-written aliases are still
    /// `E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET`; `Numeric` is the one the compiler
    /// already special-cases (`type_param_has_numeric_bound`).
    pub(super) fn type_param_has_copy_bound(&self, ty: &Type) -> bool {
        self.type_param_has_trait_bound(ty, "Copy")
            || self.type_param_has_trait_bound(ty, "Numeric")
    }

    /// True iff `ty` is a generic type parameter carrying a `Numeric` bound in
    /// the enclosing scope. Lets the operator checks treat `a + b` / `-a` on a
    /// `T: Numeric` parameter as valid numeric arithmetic — the bound
    /// guarantees `T` instantiates to a primitive numeric type.
    pub(super) fn type_param_has_numeric_bound(&self, ty: &Type) -> bool {
        self.type_param_has_trait_bound(ty, "Numeric")
    }

    /// The stdlib operator trait a binary arithmetic op dispatches through
    /// (`+`→`Add`, `-`→`Sub`, `*`→`Mul`, `/`→`Div`, `%`→`Rem`), if any. Used to
    /// admit `a OP b` on a type parameter carrying that operator-trait bound
    /// (`fn f[T: Add](a: T, b: T) -> T { a + b }`): user operator-trait impls
    /// are forbidden (resolver: "operator traits are stdlib-only"), so every
    /// concrete instantiation of such a `T` is a primitive numeric / `String`
    /// (for `Add`) / distinct-numeric — all of which codegen already lowers for
    /// this operator once the generic body is monomorphized. Result type is
    /// `T`, mirroring the `Numeric`-bound arm.
    /// Warn when `f16` / `bf16` arithmetic will be promoted to `f32` (or,
    /// on wasm, routed through `__extendhfsf2` / `__truncsfhf2` libcalls)
    /// rather than executed at half width.
    ///
    /// Fires per arithmetic operation, which is what makes the cost visible
    /// where it is paid; `#[allow(f16_software_emulated)]` on the enclosing
    /// item silences the whole region through the normal cascade.
    ///
    /// THE TWO WIDTHS ARE NOT THE SAME QUESTION, and treating them as one was
    /// a false negative on every native-`f16` CPU (B-2026-08-22-30):
    ///
    /// * `f16` is a TARGET capability. `apple-m1` executes it natively (`fadd
    ///   h0, h0, h1`); an x86-64 baseline calls `__extendhfsf2`. So it asks
    ///   [`crate::target::target_has_native_f16`], and on a native host the
    ///   lint correctly stays quiet.
    /// * `bf16` is emulated on EVERY target, because *karac itself* widens it:
    ///   `Codegen::…` computes bf16 arithmetic in `f32` and rounds back with
    ///   the RNE sequence unconditionally, since LLVM 18's AArch64 ISel cannot
    ///   select scalar `bfloat` arithmetic (B-2026-07-22-1) and taking the same
    ///   path everywhere is what keeps the two architectures bit-identical.
    ///   No CPU makes that cost go away, so the CPU is not consulted.
    ///
    /// Measured on `apple-m1` before the split: a `bf16` multiply emitted the
    /// widen-compute-round sequence and produced NO warning, which is the one
    /// outcome the lint exists to prevent.
    fn warn_if_f16_is_software_emulated(&mut self, left: &Type, right: &Type, span: &Span) {
        use crate::typechecker::types::FloatSize;
        let half_size = |t: &Type| match t {
            Type::Float(s @ (FloatSize::F16 | FloatSize::BF16)) => Some(*s),
            _ => None,
        };
        let Some(size) = half_size(left).or_else(|| half_size(right)) else {
            return;
        };
        let width = if half_size(left).is_some() {
            left
        } else {
            right
        };
        let detail = match size {
            // Target-dependent: quiet on a CPU measured to run it in hardware.
            FloatSize::F16 => {
                if crate::target::target_has_native_f16() {
                    return;
                }
                // `resolved_cpu`, not `baseline_cpu_and_features`: the decision
                // just above honours `--target-cpu`, so the message has to name
                // the same CPU or it blames one it never judged.
                let cpu = crate::target::resolved_cpu();
                format!("on this target (cpu `{cpu}`): LLVM promotes each operation to `f32`")
            }
            // Target-independent: karac widens it on every backend.
            FloatSize::BF16 => "on every target: each operation is widened to `f32`".to_string(),
            _ => return,
        };
        let w = type_display(width);
        self.type_lint_warning_with_help(
            format!("`{w}` arithmetic is software-emulated {detail} and rounds back"),
            *span,
            TypeErrorKind::TypeMismatch,
            "f16_software_emulated",
            format!(
                "store in `{w}` if you need the space, but compute in `f32`: convert the \
                 operands (`a as f32`) and the result back (`r as {w}`), which makes each \
                 conversion explicit"
            ),
        );
    }

    /// An operator on a type parameter bounded by its operator trait (`T:
    /// Add`, `T: BitAnd`, `T: Shl[i64]`) calls the bound's impl: the right
    /// operand is its `Rhs` (`T` unless the bound names one) and the result
    /// its `Output` (design.md § Operator traits), which is `T` only where
    /// the bound says so (`Add[Output = T]`). B-2026-10-27-14: the result was
    /// `T` whatever the impl's `Output`. The bitwise and shift operators take
    /// this path too (B-2026-11-19-125); they checked for a primitive integer
    /// first. The two spellings of one parameter count as the same
    /// (`same_type_param`, B-2026-09-02-18).
    fn bounded_param_binary(
        &mut self,
        tr: &str,
        what: &str,
        left_ty: &Type,
        right_ty: &Type,
        right: &Expr,
    ) -> Type {
        // A refused right operand leaves the result unknown,
        // so nothing downstream reports it again.
        let (rhs, output) = self.bounded_operator_types(left_ty, tr);
        match rhs {
            Some(rhs) => {
                // `check_assignable` takes a rigid parameter on
                // either side for anything, so a parameter must
                // be the same one.
                let rigid = (self.type_param_name(&rhs).is_some()
                    || self.type_param_name(right_ty).is_some())
                    && rhs != *right_ty
                    && !self.same_type_param(&rhs, right_ty);
                if rigid {
                    self.type_error(
                        format!(
                            "expected '{}', found '{}': the bound `{tr}[{}]` \
                             names the right-hand type",
                            type_display(&rhs),
                            type_display(right_ty),
                            type_display(&rhs)
                        ),
                        right.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                if !self.check_assignable(&rhs, right_ty, right.span) {
                    return Type::Error;
                }
            }
            None if left_ty != right_ty && !self.same_type_param(left_ty, right_ty) => {
                self.type_error(
                    format!(
                        "{what} on a '{tr}'-bounded type parameter requires \
                         both operands to have the same type, found '{}' and \
                         '{}'; a bound names another right-hand type as \
                         `{tr}[R]`",
                        type_display(left_ty),
                        type_display(right_ty)
                    ),
                    right.span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
            None => {}
        }
        output
    }

    /// The operator trait and method a binary operator calls on a user
    /// type (design.md § Operator traits).
    pub(super) fn user_operator_trait(op: &BinOp) -> Option<(&'static str, &'static str)> {
        Some(match op {
            BinOp::Add => ("Add", "add"),
            BinOp::Sub => ("Sub", "sub"),
            BinOp::Mul => ("Mul", "mul"),
            BinOp::Div => ("Div", "div"),
            BinOp::Mod => ("Rem", "rem"),
            BinOp::BitAnd => ("BitAnd", "bitand"),
            BinOp::BitOr => ("BitOr", "bitor"),
            BinOp::BitXor => ("BitXor", "bitxor"),
            BinOp::Shl => ("Shl", "shl"),
            BinOp::Shr => ("Shr", "shr"),
            _ => return None,
        })
    }

    /// B-2026-10-14-30 — `a + b` on a user type with an `impl Add` calls its
    /// `add` (design.md § Operator traits), on the v2 pipelines, whose
    /// resolver admits the impl. The result is the method's return type and
    /// the right operand is checked against its `rhs` parameter.
    fn user_operator_impl(
        &mut self,
        op: &BinOp,
        left_ty: &Type,
        right_ty: &Type,
        right: &Expr,
        span: &Span,
    ) -> Option<Type> {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return None;
        }
        let (tr, method) = Self::user_operator_trait(op)?;
        // B-2026-10-28-22 — an operand of `ref T` type (a `ref` parameter)
        // reaches `T`'s impl through the reference.
        let mut left = resolve_type_var_top(left_ty, &self.env.substitutions);
        while let Type::Ref(inner) | Type::MutRef(inner) = left {
            left = resolve_type_var_top(&inner, &self.env.substitutions);
        }
        let (name, args) = match &left {
            Type::Named { name, args }
                if self.env.structs.contains_key(name) || self.env.enums.contains_key(name) =>
            {
                (name.clone(), args.clone())
            }
            Type::Shared(name) => (name.clone(), Vec::new()),
            _ => return self.primitive_operator_impl(tr, method, &left, right_ty, right, span),
        };
        let (sig, at) = self.operator_impl_for_rhs(tr, method, &name, &args, &left, right_ty)?;
        self.record_user_operator(tr, method, &name, at, span);
        let ret = self.operator_sig_at(&sig.return_type, &left, &name, &args, at);
        if let Some(rhs) = sig.params.first() {
            let rhs = self.operator_sig_at(rhs, &left, &name, &args, at);
            self.check_assignable(&rhs, right_ty, right.span);
        }
        Some(ret)
    }

    /// B-2026-10-28-22 — a user operator's receiver that is a borrowed
    /// place (`x + y` with `x: ref Col`): an impl taking `own self` would
    /// move out of the borrow, which the ownership pass reports as it does
    /// for a method call's receiver (core-semantics §3.7).
    fn note_borrowed_operator_receiver(&mut self, operand: &Expr) {
        if self.cli_lint_overrides.strict_core && self.core_receiver_is_borrowed(operand) {
            self.core_borrowed_receivers
                .insert(SpanKey::from_span(&operand.span));
            self.note_own_param_receiver(operand);
        }
    }

    /// B-2026-10-28-16 — `2.0 * col` with the program's `impl Mul[Col] for
    /// f64`: a primitive left operand calls an impl of the operator for the
    /// primitive whose `rhs` is the right operand's user type. The
    /// primitive's own impls (`Mul for f64`) take a primitive `rhs`, so
    /// they never match here and `2.0 * 3.0` stays the built-in operator.
    fn primitive_operator_impl(
        &mut self,
        tr: &str,
        method: &str,
        left: &Type,
        right_ty: &Type,
        right: &Expr,
        span: &Span,
    ) -> Option<Type> {
        if !matches!(
            left,
            Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char
        ) {
            return None;
        }
        let name = super::types::method_callee_type_name(left)?;
        let peel = |t: &Type| -> Type {
            let mut t = resolve_type_var_top(t, &self.env.substitutions);
            while let Type::Ref(inner) | Type::MutRef(inner) = t {
                t = resolve_type_var_top(&inner, &self.env.substitutions);
            }
            t
        };
        let rhs_ty = peel(right_ty);
        let user = match &rhs_ty {
            Type::Named { name, .. } => {
                self.env.structs.contains_key(name) || self.env.enums.contains_key(name)
            }
            Type::Shared(_) => true,
            _ => false,
        };
        if !user {
            return None;
        }
        let (sig, at) = self
            .env
            .impls_by_trait
            .get(tr)?
            .iter()
            .map(|&i| (&self.env.impls[i], i))
            .filter(|(imp, _)| imp.target_type == name)
            .filter_map(|(imp, i)| Some((imp.methods.get(method)?, i)))
            .find(|(s, i)| {
                s.params.first().is_some_and(|p| {
                    peel(&self.subst_operator_self_in(p, left, &name, Some(*i))) == rhs_ty
                })
            })
            .map(|(s, i)| (s.clone(), i))?;
        self.record_user_operator(tr, method, &name, at, span);
        let ret = self.operator_sig_at(&sig.return_type, left, &name, &[], at);
        if let Some(rhs) = sig.params.first() {
            let rhs = self.operator_sig_at(rhs, left, &name, &[], at);
            self.check_assignable(&rhs, right_ty, right.span);
        }
        Some(ret)
    }

    /// A type in the signature of the operator impl at index `at`, read at
    /// the operand's type `left` (`name[args]`). B-2026-10-18-43: the impl's
    /// own parameters (`impl[T: Add] Add for W[T]`) take the operand's
    /// arguments, and a projection on one (`W[T.Output]`) is the `Output` of
    /// the bound it names, as at a generic call. `Self` is read in the impl's
    /// own terms first so the substitution runs once: the operand's
    /// arguments may spell the CALLER's parameters with the same letters.
    fn operator_sig_at(&self, t: &Type, left: &Type, name: &str, args: &[Type], at: usize) -> Type {
        let imp = &self.env.impls[at];
        let mut solutions: HashMap<String, Type> = HashMap::new();
        super::env::bind_impl_params(&imp.target_generic_args, args, &mut solutions);
        if solutions.is_empty() {
            return self.subst_operator_self_in(t, left, name, Some(at));
        }
        let own = Type::Named {
            name: name.to_string(),
            args: imp.target_generic_args.clone(),
        };
        let t = self.subst_operator_self_in(t, &own, name, Some(at));
        let bounds = Self::bounds_by_param(imp.generic_params.as_ref(), imp.where_clause.as_ref());
        let bare = Self::bare_bounds(imp.generic_params.as_ref(), imp.where_clause.as_ref());
        let t = self.resolve_bounded_projections(&t, &bounds, &bare, &solutions);
        let subs: HashMap<String, super::types::SubstValue> = solutions
            .into_iter()
            .map(|(k, v)| (k, super::types::SubstValue::Type(v)))
            .collect();
        let t = super::inference::substitute_type_params(&t, &subs);
        self.resolve_assoc_projections(&t)
    }

    /// B-2026-10-15-76 — the `method` of the impl of `tr` for `name[args]`
    /// whose `Rhs` is the right operand's type. A type may implement one
    /// operator trait several times with different right-hand types
    /// (`impl Mul for Duration` and `impl Mul[i64] for Duration`, design.md
    /// § Operator traits), so the right operand picks the impl: one whose
    /// `rhs` is exactly its type, else one it is compatible with, else the
    /// first, which then reports the mismatch.
    fn operator_impl_for_rhs(
        &self,
        tr: &str,
        method: &str,
        name: &str,
        args: &[Type],
        left: &Type,
        right_ty: &Type,
    ) -> Option<(FunctionSig, usize)> {
        let sigs: Vec<(&FunctionSig, usize)> = self
            .env
            .impls_by_trait
            .get(tr)?
            .iter()
            .map(|&i| (&self.env.impls[i], i))
            .filter(|(imp, _)| imp.target_type == name && impl_args_match(&imp.target_args, args))
            .filter_map(|(imp, i)| Some((imp.methods.get(method)?, i)))
            .collect();
        if sigs.len() > 1 {
            let peel = |t: &Type| -> Type {
                let mut t = resolve_type_var_top(t, &self.env.substitutions);
                while let Type::Ref(inner) | Type::MutRef(inner) = t {
                    t = resolve_type_var_top(&inner, &self.env.substitutions);
                }
                t
            };
            let right = peel(right_ty);
            let rhs = |(s, i): &(&FunctionSig, usize)| {
                s.params
                    .first()
                    .map(|p| peel(&self.subst_operator_self_in(p, left, name, Some(*i))))
            };
            // A right operand holding a literal no use has fixed yet
            // (`p * (1..3)`, a range of literals) is the impl's whose `rhs`
            // it unifies with (B-2026-11-08-86).
            let unifies = |r: &Type| {
                let mut subs = self.env.substitutions.clone();
                let mut consts = self.env.const_substitutions.clone();
                super::exprs::contains_type_var(&right)
                    && !matches!(right, Type::TypeVar(_))
                    && super::inference::unify_types(r, &right, &mut subs, &mut consts)
                    && super::types::numeric_args_agree(
                        &super::inference::resolve_type_vars(
                            r,
                            &subs,
                            &HashMap::new(),
                            &consts,
                            &HashMap::new(),
                        ),
                        &super::inference::resolve_type_vars(
                            &right,
                            &subs,
                            &HashMap::new(),
                            &consts,
                            &HashMap::new(),
                        ),
                    )
            };
            let pick = sigs
                .iter()
                .find(|c| rhs(c).is_some_and(|r| r == right))
                .or_else(|| sigs.iter().find(|c| rhs(c).is_some_and(|r| unifies(&r))))
                .or_else(|| {
                    sigs.iter()
                        .find(|c| rhs(c).is_some_and(|r| types_compatible(&r, &right)))
                });
            if let Some((s, i)) = pick {
                return Some(((*s).clone(), *i));
            }
        }
        sigs.first().map(|(s, i)| ((*s).clone(), *i))
    }

    /// Records the user operator impl `at` (an index into `env.impls`) a
    /// span calls: its `Type.method` key, and, when `name` has more than
    /// one impl of `tr` with `method`, that impl's own `Type.method#k`
    /// (B-2026-10-29-46).
    fn record_user_operator(&mut self, tr: &str, method: &str, name: &str, at: usize, span: &Span) {
        let key = SpanKey::from_span(span);
        self.record_operator_callee(span, format!("{name}.{method}"));
        self.user_operator_calls
            .insert(key, format!("{name}.{method}"));
        let same: Vec<usize> = self
            .env
            .impls_by_trait
            .get(tr)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&i| {
                let imp = &self.env.impls[i];
                imp.target_type == name && imp.methods.contains_key(method)
            })
            .collect();
        if same.len() > 1 {
            if let Some(k) = same.iter().position(|&i| i == at) {
                self.user_operator_impls
                    .insert(key, format!("{name}.{method}#{k}"));
            }
        }
    }

    /// B-2026-10-14-33 — `-a` / `~a` on a user type with an `impl Neg` /
    /// `impl Not` calls its `neg` / `not`, as a binary operator calls its
    /// impl ([`Self::user_operator_impl`]). `not a` stays logical negation on
    /// `bool` only (design.md § Operator traits).
    fn user_unary_operator_impl(&mut self, op: &UnaryOp, ty: &Type, span: &Span) -> Option<Type> {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return None;
        }
        let (tr, method) = match op {
            UnaryOp::Neg => ("Neg", "neg"),
            UnaryOp::BitNot => ("Not", "not"),
            _ => return None,
        };
        let mut operand = resolve_type_var_top(ty, &self.env.substitutions);
        while let Type::Ref(inner) | Type::MutRef(inner) = operand {
            operand = resolve_type_var_top(&inner, &self.env.substitutions);
        }
        let (name, args) = match &operand {
            Type::Named { name, args }
                if self.env.structs.contains_key(name) || self.env.enums.contains_key(name) =>
            {
                (name.clone(), args.clone())
            }
            Type::Shared(name) => (name.clone(), Vec::new()),
            _ => return None,
        };
        let (sig, at) = self.operator_impl_for_rhs(tr, method, &name, &args, &operand, &operand)?;
        self.record_user_operator(tr, method, &name, at, span);
        Some(self.operator_sig_at(&sig.return_type, &operand, &name, &args, at))
    }

    /// B-2026-10-14-37 — `c[k]` on a user type with an `impl Index` (a read)
    /// or `impl IndexMut` (a write) is the place `*c.index(k)` /
    /// `*c.index_mut(k)` (design.md § `Index` and `IndexMut`): its type is
    /// the impl's `Output`, the referent of the method's result.
    pub(super) fn user_index_impl(
        &mut self,
        obj_ty: &Type,
        idx_ty: &Type,
        index: &Expr,
        write: bool,
        span: &Span,
    ) -> Option<Type> {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return None;
        }
        let mut recv = resolve_type_var_top(obj_ty, &self.env.substitutions);
        while let Type::Ref(inner) | Type::MutRef(inner) = recv {
            recv = resolve_type_var_top(&inner, &self.env.substitutions);
        }
        let (name, args) = match &recv {
            Type::Named { name, args }
                if self.env.structs.contains_key(name) || self.env.enums.contains_key(name) =>
            {
                (name.clone(), args.clone())
            }
            Type::Shared(name) => (name.clone(), Vec::new()),
            _ => return None,
        };
        // The impl's own parameters (`impl[T] Index[i64] for Stack[T]`) read
        // at the receiver's arguments. Of several impls (`Index[String]` and
        // `Index[i64]` for a `Frame`), the key's type picks one
        // (B-2026-10-28-21).
        let lookup = |tr: &str, method: &str| {
            let (sig, at) = self.operator_impl_for_rhs(tr, method, &name, &args, &recv, idx_ty)?;
            let imp = &self.env.impls[at];
            let subs: HashMap<String, super::types::SubstValue> = imp
                .target_generic_args
                .iter()
                .zip(&args)
                .filter_map(|(t, a)| match t {
                    Type::TypeParam(p) => {
                        Some((p.clone(), super::types::SubstValue::Type(a.clone())))
                    }
                    _ => None,
                })
                .collect();
            Some((sig, subs, at))
        };
        // B-2026-10-14-47 — a plain `c[k] = v` to the whole element stores
        // through `IndexSet` when the type implements it: the key may not be
        // present yet. Its type is the stored value's, `index_set`'s second
        // parameter.
        let whole_store = write && self.index_set_target == Some(SpanKey::from_span(span));
        if let Some((sig, subs, imp)) = whole_store
            .then(|| lookup("IndexSet", "index_set"))
            .flatten()
        {
            let at = |this: &Self, t: &Type| {
                super::inference::substitute_type_params(
                    &this.subst_operator_self_in(t, &recv, &name, Some(imp)),
                    &subs,
                )
            };
            let [key, value] = sig.params.as_slice() else {
                self.type_error(
                    format!("`{name}.index_set` must take `mut ref self`, a key and a value"),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Some(Type::Error);
            };
            let key = at(self, key);
            self.check_assignable(&key, idx_ty, index.span);
            self.record_operator_callee(span, format!("{name}.index_set"));
            return Some(at(self, value));
        }
        let read = lookup("Index", "index");
        let written = lookup("IndexMut", "index_mut");
        // The method `[]` runs here, for the effect pass.
        let runs = match (write, &written, &read) {
            (true, Some(_), _) | (false, Some(_), None) => Some("index_mut"),
            (false, _, Some(_)) => Some("index"),
            _ => None,
        };
        let (sig, subs, imp) = match (write, written, read) {
            (true, Some(sig), _) | (false, _, Some(sig)) | (false, Some(sig), None) => sig,
            (true, None, Some(_)) => {
                self.type_error(
                    format!(
                        "`{name}` implements `Index` but not `IndexMut`, so an element of it \
                         cannot be written through `[]`"
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Some(Type::Error);
            }
            // A type that only stores through `IndexSet` (B-2026-10-14-47).
            _ if lookup("IndexSet", "index_set").is_some() => {
                let why = if write {
                    "`IndexMut`, so `[]` can only store a whole element with a plain `=`"
                } else {
                    "`Index`, so an element of it cannot be read through `[]`"
                };
                self.type_error(
                    format!("`{name}` implements `IndexSet` but not {why}"),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Some(Type::Error);
            }
            _ => return None,
        };
        if let Some(method) = runs {
            self.record_operator_callee(span, format!("{name}.{method}"));
        }
        let at = |this: &Self, t: &Type| {
            super::inference::substitute_type_params(
                &this.subst_operator_self_in(t, &recv, &name, Some(imp)),
                &subs,
            )
        };
        if let Some(p) = sig.params.first() {
            let p = at(self, p);
            let p = match p {
                Type::Ref(inner) | Type::MutRef(inner) => *inner,
                p => p,
            };
            self.check_assignable(&p, idx_ty, index.span);
        }
        Some(match at(self, &sig.return_type) {
            Type::Ref(inner) | Type::MutRef(inner) => *inner,
            t => t,
        })
    }

    /// `Self` and `Self.Assoc` in an operator impl's signature, read at the
    /// left operand's type `left` (named `name`), reading `Self.X` from the
    /// impl at index `imp` first (B-2026-10-15-76): a type's `impl Add` and `impl
    /// Mul` each have their own `Output`.
    fn subst_operator_self_in(
        &self,
        t: &Type,
        left: &Type,
        name: &str,
        imp: Option<usize>,
    ) -> Type {
        let recur = |a: &Type| self.subst_operator_self_in(a, left, name, imp);
        match t {
            Type::Named { name: n, args } if n == "Self" && args.is_empty() => left.clone(),
            Type::AssocProjection { param, assoc, .. } if param == "Self" => imp
                .and_then(|i| self.env.impl_own_assoc_types.get(&i))
                .and_then(|own| own.iter().find(|(n, _)| n == assoc))
                .map(|(_, ty)| recur(ty))
                .or_else(|| {
                    self.env
                        .impl_assoc_types
                        .get(&(name.to_string(), assoc.clone()))
                        .filter(|e| e.gat_params.is_empty())
                        .map(|e| e.ty.clone())
                })
                .unwrap_or_else(|| t.clone()),
            Type::Named { name: n, args } => Type::Named {
                name: n.clone(),
                args: args.iter().map(recur).collect(),
            },
            Type::Tuple(ts) => Type::Tuple(ts.iter().map(recur).collect()),
            Type::Ref(i) => Type::Ref(Box::new(recur(i))),
            other => other.clone(),
        }
    }

    pub(super) fn arithmetic_operator_trait(op: &BinOp) -> Option<&'static str> {
        match op {
            BinOp::Add => Some("Add"),
            BinOp::Sub => Some("Sub"),
            BinOp::Mul => Some("Mul"),
            BinOp::Div => Some("Div"),
            BinOp::Mod => Some("Rem"),
            _ => None,
        }
    }

    /// The arithmetic-rejection message, in the TRAIT language design.md
    /// § Operator Traits mandates: "Diagnostics for a missing impl (e.g.,
    /// `vec1 + vec2`) speak the trait language — \"type Vec[T] does not
    /// implement trait Add\" — not operator language".
    ///
    /// B-2026-08-25-30. The old wording — "arithmetic operator requires numeric
    /// type, found 'T'" — told the reader what the compiler CHECKED, never
    /// which trait was missing nor what to do instead. Both redirects are cheap
    /// because the type is in hand here:
    ///
    ///   • `Vec` / `VecDeque`: § Notably absent says the whole reason
    ///     `impl Add for Vec[T]` does not exist is to force an explicit method
    ///     name, which only works if the diagnostic says the name.
    ///   • a `distinct` type: `#[derive(Arithmetic)]` is the opt-in, and going
    ///     without it was previously unmentioned.
    ///
    /// NOTE ON `concat`: design.md's sentence offers "`vec.concat(other)` or
    /// `vec.extend(other)`", but `Vec.concat()` is zero-argument: it
    /// flattens a sequence of sequences or joins a sequence of text
    /// (design.md § Vec, B-2026-11-11-51), and takes no second `Vec`. Only
    /// `extend` is named.
    ///
    /// An operator with no entry in the table above keeps the old operator-
    /// language wording rather than inventing a trait name for it.
    /// "cannot compare 'A' and 'B'", with the edit for the one mismatch that
    /// has a mechanical answer (B-2026-11-01-10): an `Option[ref T]` (a
    /// library lookup, `m.get(k)` / `v.get(i)`) against an `Option[T]` of a
    /// `Copy` `T`. The refusal is the rule (B-2026-10-12-22: the library side
    /// is the ref); `.cloned()` after the ref side copies its item out, which
    /// is the edit the `.copied()` diagnostic already names.
    /// The operands of `==` / `!=` with a variable inside one solved by the
    /// other: both of one named constructor (`Option[?T]` and
    /// `Option[char]`), neither naming a type parameter. Unified on copies,
    /// so a pair that does not agree is left for the mismatch report.
    fn unify_open_compare_operands(&mut self, left: Type, right: Type) -> (Type, Type) {
        let l = strip_refs_for_compare(&left).clone();
        let r = strip_refs_for_compare(&right).clone();
        let same_head = matches!(
            (&l, &r),
            (Type::Named { name: a, .. }, Type::Named { name: b, .. }) if a == b
        );
        if !same_head
            || !(super::exprs::contains_type_var(&l) || super::exprs::contains_type_var(&r))
            || super::types::contains_type_param(&l)
            || super::types::contains_type_param(&r)
        {
            return (left, right);
        }
        let mut subs = self.env.substitutions.clone();
        let mut const_subs = self.env.const_substitutions.clone();
        if super::inference::unify_types(&l, &r, &mut subs, &mut const_subs) {
            self.env.substitutions = subs;
            self.env.const_substitutions = const_subs;
            return (self.resolved_now(&left), self.resolved_now(&right));
        }
        (left, right)
    }

    /// The operands of a comparison, each bare constructor's parameter that
    /// nothing decided (`Err(-100)`'s `T` in `Ok(100) == Err(-100)`, a
    /// `None`'s `T` beside a `Some(2)`) made a variable and solved by the
    /// other side, as Rust's inference solves it (design.md § Type
    /// inference). Only when the other side solves every such variable: a
    /// pair that leaves one open (`Err(1) == Err(2)`) keeps its types
    /// (B-2026-11-19-58, B-2026-11-19-59).
    fn solve_open_compare_constructors(
        &mut self,
        (left, left_ty): (&Expr, Type),
        (right, right_ty): (&Expr, Type),
    ) -> (Type, Type) {
        let (l_fresh, l_made) = self.freshen_open_enum_params(left_ty.clone());
        let (r_fresh, r_made) = self.freshen_open_enum_params(right_ty.clone());
        if l_made.is_empty() && r_made.is_empty() {
            return (left_ty, right_ty);
        }
        let saved = self.env.substitutions.clone();
        let saved_const = self.env.const_substitutions.clone();
        let (l, r) = self.unify_open_compare_operands(l_fresh.clone(), r_fresh.clone());
        let l_open = l_made.iter().any(|id| {
            matches!(
                resolve_type_var_top(&Type::TypeVar(*id), &self.env.substitutions),
                Type::TypeVar(_)
            )
        });
        let solved = l_made.iter().chain(&r_made).all(|id| {
            !matches!(
                resolve_type_var_top(&Type::TypeVar(*id), &self.env.substitutions),
                Type::TypeVar(_)
            )
        });
        if !solved {
            self.env.substitutions = saved;
            self.env.const_substitutions = saved_const;
            // Nothing fixes it (`None == None`, `Err(1) < Err(2)`): the
            // comparison is refused as a `let` of either operand would be,
            // whichever the operator (B-2026-11-19-59).
            let (at, ty) = if !l_made.is_empty() && l_open {
                (left.span, &left_ty)
            } else {
                (right.span, &right_ty)
            };
            let mut names = Vec::new();
            super::expr_method_call::collect_type_param_names(ty, &mut names);
            let param = names
                .into_iter()
                .find(|n| !self.enclosing_bounds.contains_key(n))
                .unwrap_or_else(|| "T".to_string());
            self.type_error(
                format!(
                    "cannot infer type parameter '{param}' of `{}`, this comparison's operand: \
                     nothing in the body fixes it (design.md § Type inference); bind one \
                     operand with a type annotation that names '{param}'",
                    type_display(ty),
                ),
                at,
                TypeErrorKind::CannotInferTypeParam,
            );
            return (left_ty, right_ty);
        }
        // Typed HIR reads each operand's type off its node.
        if !l_made.is_empty() {
            self.record_node_type(left.id, &l_fresh);
            self.record_expr_type(&left.span, &l);
        }
        if !r_made.is_empty() {
            self.record_node_type(right.id, &r_fresh);
            self.record_expr_type(&right.span, &r);
        }
        (l, r)
    }

    /// Whether the operation at `span` is the left side of a `??` being
    /// checked, with a wrapper on its right where its left is none: `a > o
    /// ?? d` and `a - o ?? d` are `(a > o) ?? d` and `(a - o) ?? d`, and the
    /// `??` reports the precedence instead (B-2026-11-20-147, B-2026-12-04-10).
    fn nil_coalesce_operand_hit(&mut self, span: &Span, left_ty: &Type, right_ty: &Type) -> bool {
        let wrapper = |t: &Type| {
            matches!(strip_refs_for_compare(t),
                Type::Named { name, .. } if name == "Option" || name == "Result")
        };
        match self.nil_coalesce_compare.as_mut() {
            Some((key, hit))
                if *key == SpanKey::from_span(span) && wrapper(right_ty) && !wrapper(left_ty) =>
            {
                *hit = true;
                true
            }
            _ => false,
        }
    }

    fn report_compare_mismatch(
        &mut self,
        (left, left_ty): (&Expr, &Type),
        (right, right_ty): (&Expr, &Type),
        span: Span,
    ) {
        // `a > o ?? d` with `o` a wrapper: the `??` that holds this
        // comparison says what was meant (B-2026-11-20-147).
        if self.nil_coalesce_operand_hit(&span, left_ty, right_ty) {
            return;
        }
        let message = format!(
            "cannot compare '{}' and '{}'",
            type_display(left_ty),
            type_display(right_ty)
        );
        // B-2026-12-31-3: a one-scalar string is often a Python-style
        // character literal. Name the char spelling, but never choose the
        // author's comparison intent by editing the source.
        let char_literal_hint = |char_ty: &Type, literal: &Expr, literal_ty: &Type| {
            if !matches!(strip_refs_for_compare(char_ty), Type::Char)
                || !matches!(strip_refs_for_compare(literal_ty), Type::Str)
            {
                return None;
            }
            let ExprKind::StringLit(text) = &literal.kind else {
                return None;
            };
            let mut chars = text.chars();
            let c = chars.next()?;
            chars
                .next()
                .is_none()
                .then(|| format!("'{}'", c.escape_default()))
        };
        if let Some(spelling) = char_literal_hint(left_ty, right, right_ty)
            .or_else(|| char_literal_hint(right_ty, left, left_ty))
        {
            self.type_error(
                format!(
                    "{message}: for a character comparison, write the char literal `{spelling}`"
                ),
                span,
                TypeErrorKind::InvalidBinaryOp,
            );
            return;
        }
        let fix = self
            .option_ref_compare_fix(left, left_ty, right_ty, false)
            .or_else(|| self.option_ref_compare_fix(right, right_ty, left_ty, false));
        let view = if fix.is_some() {
            None
        } else {
            self.option_some_view_fix(right, left_ty, right_ty)
                .or_else(|| self.option_some_view_fix(left, right_ty, left_ty))
        };
        if let Some((fix, arg)) = view {
            // The `.clone()` E0200 offered for the `Some` argument exists only
            // because the literal owns its item: viewed in place, nothing
            // moves, so the two edits must not both apply (B-2026-11-04-61).
            let (start, end) = (arg.offset, arg.offset + arg.length);
            self.errors.retain(|e| {
                e.lint_name.as_deref() != Some("borrow_projection_copy")
                    || e.span.offset < start
                    || e.span.offset > end
            });
            // ... and the ownership pass's use-after-move of the same place,
            // whose `.clone()` edit `karac fix` would apply inside the `ref`.
            self.core_ref_copy_spans.insert(SpanKey::from_span(&arg));
            self.type_error_with_fix_it(
                format!(
                    "{message}: one side views its item, an `Option[ref T]`; `Some(ref e)` \
                     views the other side's item in place too (design.md § Views), with no copy"
                ),
                span,
                TypeErrorKind::InvalidBinaryOp,
                fix,
            );
            return;
        }
        let to_string = if fix.is_some() {
            None
        } else {
            self.option_str_as_deref_fix(right_ty, (left, left_ty))
                .map(|f| (f, left_ty, right_ty))
                .or_else(|| {
                    self.option_str_as_deref_fix(left_ty, (right, right_ty))
                        .map(|f| (f, right_ty, left_ty))
                })
        };
        if let Some((fix, owned, view)) = to_string {
            let (owned, view) = (
                type_display(strip_refs_for_compare(owned)),
                type_display(strip_refs_for_compare(view)),
            );
            self.type_error_with_fix_it(
                format!(
                    "{message}: comparison looks through each operand but not inside type \
                     arguments (design.md), so an `{owned}` never meets an `{view}`; \
                     `.as_deref()` views the owned side as an `{view}`, without moving or \
                     allocating (library/core-types.md)"
                ),
                span,
                TypeErrorKind::InvalidBinaryOp,
                fix,
            );
            return;
        }
        let as_slice = if fix.is_some() {
            None
        } else {
            self.vec_slice_compare_fix(left, left_ty, right_ty)
                .or_else(|| self.vec_slice_compare_fix(right, right_ty, left_ty))
        };
        if let Some(fix) = as_slice {
            self.type_error_with_fix_it(
                format!(
                    "{message}: a `Vec[T]` or `Array[T, N]` passes as a `Slice[T]` only at a \
                     call boundary (design.md § Slices); `.as_slice()` views it as one, \
                     and the two compare element by element"
                ),
                span,
                TypeErrorKind::InvalidBinaryOp,
                fix,
            );
            return;
        }
        // A non-`Copy` item that no view reaches: `.cloned()` on the
        // viewing side is still the repair (design.md § `*` and `ref` in
        // expressions: the look-through is per operand; B-2026-11-07-54).
        let fix = fix.or_else(|| {
            self.option_ref_compare_fix(left, left_ty, right_ty, true)
                .or_else(|| self.option_ref_compare_fix(right, right_ty, left_ty, true))
        });
        match fix {
            Some(fix) => self.type_error_with_fix_it(
                format!(
                    "{message}: one side views its item, an `Option[ref T]`; `.cloned()` \
                     copies the item out (library/core-types.md), and `opt ?? d` reads \
                     it or a default"
                ),
                span,
                TypeErrorKind::InvalidBinaryOp,
                fix,
            ),
            None => self.type_error(message, span, TypeErrorKind::InvalidBinaryOp),
        }
    }

    /// Whether `a == b` compares two sequences element by element: each a
    /// `Slice[T]`, a `Vec[T]` or an `Array[T, N]` of one `T`, in either
    /// order (design.md § Slices, Comparison; B-2026-11-13-17). An ordering
    /// comparison is not one: `<` keeps the `.as_slice()` fix below.
    fn seq_compare(&self, a: &Type, b: &Type) -> bool {
        let resolve = |t: &Type| resolve_type_var_top(t, &self.env.substitutions);
        let element = |t: &Type| match strip_refs_for_compare(&resolve(t)) {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                Some(resolve(&args[0]))
            }
            Type::Array { element, .. } | Type::Slice { element, .. } => Some(resolve(element)),
            _ => None,
        };
        match (element(a), element(b)) {
            (Some(x), Some(y)) => types_compatible(&x, &y),
            _ => false,
        }
    }

    /// The edit appending `.as_slice()` to `side` when `side_ty` is a
    /// `Vec[T]` or `Array[T, N]` (or a reference to one), `other_ty` a
    /// `Slice[T]` of the same `T`, and the end of `side` is known: the
    /// coercion that passes a `Vec` as a `Slice` runs only at call
    /// boundaries (design.md § Slices). Only an ordering comparison
    /// reaches here: `==` and `!=` compare the two as they are.
    fn vec_slice_compare_fix(&self, side: &Expr, side_ty: &Type, other_ty: &Type) -> Option<FixIt> {
        let resolve = |t: &Type| resolve_type_var_top(t, &self.env.substitutions);
        let element = match strip_refs_for_compare(&resolve(side_ty)) {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => resolve(&args[0]),
            Type::Array { element, .. } => resolve(element),
            _ => return None,
        };
        let Type::Slice { element: other, .. } = strip_refs_for_compare(&resolve(other_ty)).clone()
        else {
            return None;
        };
        if !types_compatible(&element, &resolve(&other)) {
            return None;
        }
        let end = match &side.kind {
            ExprKind::MethodCall {
                args_close_span, ..
            } => args_close_span.offset + args_close_span.length,
            ExprKind::Identifier(_)
            | ExprKind::FieldAccess { .. }
            | ExprKind::Index { .. }
            | ExprKind::TupleIndex { .. }
            | ExprKind::Call { .. } => side.span.offset + side.span.length,
            _ => return None,
        };
        Some(FixIt {
            span: Span {
                offset: end,
                length: 0,
                ..side.span
            },
            replacement: ".as_slice()".to_string(),
        })
    }

    /// The edit appending `.cloned()` to a value at `span` of type
    /// `Option[ref T]` checked against an `Option[T]` (B-2026-11-15-37). A
    /// value whose expression binds looser than a postfix `.` is
    /// parenthesized by `parenthesize_suffix_fixes`.
    pub(super) fn option_ref_value_fix(
        &self,
        expected: &Type,
        found: &Type,
        span: Span,
    ) -> Option<FixIt> {
        let item = |t: &Type| -> Option<Type> {
            match t {
                Type::Named { name, args } if name == "Option" && args.len() == 1 => {
                    Some(resolve_type_var_top(&args[0], &self.env.substitutions))
                }
                _ => None,
            }
        };
        let owned = item(expected)?;
        let Type::Ref(inner) = item(found)? else {
            return None;
        };
        if matches!(owned, Type::Ref(_) | Type::MutRef(_) | Type::TypeVar(_))
            || !types_compatible(&inner, &owned)
            || !self.type_supports_clone(&owned)
        {
            return None;
        }
        Some(FixIt {
            span: Span {
                offset: span.offset + span.length,
                length: 0,
                ..span
            },
            replacement: ".cloned()".to_string(),
        })
    }

    /// The edit inserting `.cloned()` after `side`, when `side_ty` is
    /// `Option[ref T]` with `T` `Copy` (any `T` when `any_item`),
    /// `other_ty` is `Option[T]`, and the end of `side` is known.
    fn option_ref_compare_fix(
        &self,
        side: &Expr,
        side_ty: &Type,
        other_ty: &Type,
        any_item: bool,
    ) -> Option<FixIt> {
        let item = |t: &Type| -> Option<Type> {
            match strip_refs_for_compare(t) {
                Type::Named { name, args } if name == "Option" && args.len() == 1 => {
                    Some(resolve_type_var_top(&args[0], &self.env.substitutions))
                }
                _ => None,
            }
        };
        let viewed = item(side_ty)?;
        let owned = item(other_ty)?;
        let inner = match &viewed {
            Type::Ref(inner) => inner.as_ref(),
            _ => return None,
        };
        if matches!(owned, Type::Ref(_) | Type::MutRef(_))
            || !types_compatible(inner, &owned)
            || !(any_item || self.is_copy_type_during_check(inner))
        {
            return None;
        }
        let end = match &side.kind {
            ExprKind::MethodCall {
                args_close_span, ..
            } => args_close_span.offset + args_close_span.length,
            ExprKind::Identifier(_)
            | ExprKind::FieldAccess { .. }
            | ExprKind::Index { .. }
            | ExprKind::TupleIndex { .. }
            | ExprKind::Call { .. } => side.span.offset + side.span.length,
            _ => return None,
        };
        Some(FixIt {
            span: Span {
                offset: end,
                length: 0,
                ..side.span
            },
            replacement: ".cloned()".to_string(),
        })
    }

    /// The edit writing `ref ` before the argument of a `Some(e)` literal
    /// (`side`, of type `Option[T]`) compared with an `Option[ref T]`, when
    /// `e` is a place, for any `T` (B-2026-11-04-61): `Some(ref e)` is an
    /// `Option[ref T]` built in place (design.md § Views), so a non-`Copy`
    /// item needs no copy. Returns the edit and the argument's span.
    /// `opt != Some(TOKEN)` with `opt: Option[String]` and a `Str` in the
    /// `Some` (B-2026-11-09-97): comparison looks through each operand but
    /// not inside type arguments, so the edit views the owned side,
    /// `opt.as_deref() != Some(TOKEN)` (core-types.md § `as_deref`, review
    /// ruling 2026-11-10). `view_ty` is the `Option[Str]` side's type,
    /// `owned` the `Option[String]` operand; an `Option[Vec[T]]` against an
    /// `Option[Slice[T]]` takes the same edit (B-2026-11-11-3).
    fn option_str_as_deref_fix(
        &self,
        view_ty: &Type,
        (owned, owned_ty): (&Expr, &Type),
    ) -> Option<FixIt> {
        let item = |t: &Type| -> Option<Type> {
            match t {
                Type::Named { name, args } if name == "Option" && args.len() == 1 => {
                    Some(resolve_type_var_top(&args[0], &self.env.substitutions))
                }
                _ => None,
            }
        };
        let view_item = item(strip_refs_for_compare(view_ty))?;
        // The owned side by value: `.as_deref()` reads a place or a call's
        // result, and a reference to an `Option` auto-derefs the same way.
        let owned_item = item(strip_refs_for_compare(owned_ty))?;
        // `String` views as `Str`, `Vec[T]` as `Slice[T]` (B-2026-11-11-3).
        let views = match (&view_item, &owned_item) {
            (Type::Named { name, args }, Type::Str) => name == "StringSlice" && args.is_empty(),
            (
                Type::Slice {
                    element,
                    mutable: false,
                },
                Type::Named { name, args },
            ) => {
                name == "Vec"
                    && args.len() == 1
                    && resolve_type_var_top(&args[0], &self.env.substitutions)
                        == resolve_type_var_top(element, &self.env.substitutions)
            }
            _ => false,
        };
        if !views {
            return None;
        }
        let postfix = matches!(
            owned.kind,
            ExprKind::Identifier(_)
                | ExprKind::Path { .. }
                | ExprKind::FieldAccess { .. }
                | ExprKind::Index { .. }
                | ExprKind::TupleIndex { .. }
                | ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
        );
        if !postfix {
            return None;
        }
        let end = owned.span.offset + owned.span.length;
        Some(FixIt {
            span: Span {
                line: owned.span.line,
                column: owned.span.column + owned.span.length,
                offset: end,
                length: 0,
            },
            replacement: ".as_deref()".to_string(),
        })
    }

    fn option_some_view_fix(
        &self,
        side: &Expr,
        viewed_ty: &Type,
        side_ty: &Type,
    ) -> Option<(FixIt, Span)> {
        let ExprKind::Call { callee, args } = &side.kind else {
            return None;
        };
        let is_some = match &callee.kind {
            ExprKind::Identifier(n) => n == "Some",
            ExprKind::Path { segments, .. } => {
                segments.len() == 2 && segments[0] == "Option" && segments[1] == "Some"
            }
            _ => false,
        };
        let [arg] = args.as_slice() else {
            return None;
        };
        if !is_some || arg.label.is_some() || arg.mut_marker {
            return None;
        }
        if !matches!(
            arg.value.kind,
            ExprKind::Identifier(_)
                | ExprKind::FieldAccess { .. }
                | ExprKind::Index { .. }
                | ExprKind::TupleIndex { .. }
        ) {
            return None;
        }
        let item = |t: &Type| -> Option<Type> {
            match strip_refs_for_compare(t) {
                Type::Named { name, args } if name == "Option" && args.len() == 1 => {
                    Some(resolve_type_var_top(&args[0], &self.env.substitutions))
                }
                _ => None,
            }
        };
        let Type::Ref(inner) = item(viewed_ty)? else {
            return None;
        };
        let owned = item(side_ty)?;
        if matches!(owned, Type::Ref(_) | Type::MutRef(_)) || !types_compatible(&inner, &owned) {
            return None;
        }
        let at = arg.value.span;
        Some((
            FixIt {
                span: Span { length: 0, ..at },
                replacement: "ref ".to_string(),
            },
            at,
        ))
    }

    /// `String + t` with `t` a `Str`: the edit that appends `.to_string()`
    /// to `t`, where `t`'s end is known (B-2026-10-24-24).
    fn str_concat_operand_fix(
        &self,
        op: &BinOp,
        left_ty: &Type,
        right: &Expr,
        right_ty: &Type,
    ) -> Option<FixIt> {
        if !matches!(op, BinOp::Add) || !is_string_concat_operand(left_ty) || !is_str_view(right_ty)
        {
            return None;
        }
        // `a + b.as_str()` with `b` a `String`, as Rust writes it: the
        // `.as_str()` is what made the view, so a place is lent (`a + ref
        // b`, as `karac fix` makes of Rust's `a + &b`) and an owned
        // temporary is added as it is (`a + b.clone()`), with no copy
        // (B-2026-11-26-82).
        if let ExprKind::MethodCall {
            object,
            method,
            args,
            args_close_span,
            ..
        } = &right.kind
        {
            let string = self
                .node_types
                .get(&object.id)
                .is_some_and(|(t, _)| is_string_concat_operand(&self.resolved_now(t)));
            if method == "as_str" && args.is_empty() && string {
                let end = args_close_span.offset + args_close_span.length;
                let place = matches!(
                    object.kind,
                    ExprKind::Identifier(_)
                        | ExprKind::FieldAccess { .. }
                        | ExprKind::TupleIndex { .. }
                        | ExprKind::Index { .. }
                );
                let text = crate::formatter::render_expr_one_line(object);
                return Some(FixIt {
                    span: Span {
                        offset: right.span.offset,
                        length: end.checked_sub(right.span.offset)?,
                        ..right.span
                    },
                    replacement: if place { format!("ref {text}") } else { text },
                });
            }
        }
        to_string_fix(right)
    }

    /// `s + ref t` with `s` a `String` and `t` a `Str`: the edits that drop
    /// the `ref` and append `.to_string()` to `t`. Rust's `s + &t` reaches
    /// this as `s + ref t` after `karac fix` rewrites the `&`.
    fn str_concat_ref_operand_fix(
        &self,
        op: &BinOp,
        left_ty: &Type,
        right: &Expr,
        right_ty: &Type,
    ) -> Option<Vec<crate::resolver::TextEdit>> {
        if !matches!(op, BinOp::Add) || !is_string_concat_operand(left_ty) || !is_str_view(right_ty)
        {
            return None;
        }
        // `s + *t` with `t` a `ref Str` (an item lent by `.iter()`) takes
        // the same edits: `s + t.to_string()` (B-2026-11-21-16).
        let ExprKind::Unary {
            op: UnaryOp::Ref | UnaryOp::Deref,
            operand,
        } = &right.kind
        else {
            return None;
        };
        let append = to_string_fix(operand)?;
        Some(vec![
            crate::resolver::TextEdit {
                offset: right.span.offset,
                length: operand.span.offset.checked_sub(right.span.offset)?,
                replacement: String::new(),
            },
            crate::resolver::TextEdit {
                offset: append.span.offset,
                length: 0,
                replacement: append.replacement,
            },
        ])
    }

    /// `s + t` with `s` a `Str` and `t` a `Str` or a `String`: the edit that
    /// appends `.to_string()` to `s`, so the sum starts from an owned
    /// `String` (B-2026-11-03-11).
    fn str_concat_left_fix(
        &self,
        op: &BinOp,
        left: &Expr,
        left_ty: &Type,
        right_ty: &Type,
    ) -> Option<FixIt> {
        if !matches!(op, BinOp::Add)
            || !is_str_view(left_ty)
            || !(is_str_view(right_ty) || is_string_concat_operand(right_ty))
        {
            return None;
        }
        to_string_fix(left)
    }

    /// `a op b` with both operands a variable nothing has typed (not a
    /// literal's): unify them and defer the operator's check to
    /// [`Self::discharge_deferred_operand_vars`]. The result is `bool` for
    /// a comparison and the operand type otherwise.
    fn defer_operator_on_open_vars(
        &mut self,
        op: &BinOp,
        left_ty: &Type,
        right_ty: &Type,
        span: &Span,
    ) -> Option<Type> {
        let arithmetic = Self::arithmetic_operator_trait(op).is_some();
        let compares = matches!(
            op,
            BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq
        );
        let bitwise = matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor);
        if !(arithmetic || compares || bitwise) {
            return None;
        }
        let open = |t: &Type| match strip_refs_for_compare(t) {
            Type::TypeVar(id) if super::inference::literal_var_kind(*id).is_none() => Some(*id),
            _ => None,
        };
        let l = open(&self.resolved_now(left_ty))?;
        let r = open(&self.resolved_now(right_ty))?;
        if l != r {
            super::inference::unify_types(
                &Type::TypeVar(r),
                &Type::TypeVar(l),
                &mut self.env.substitutions,
                &mut self.env.const_substitutions,
            );
        }
        self.deferred_operand_vars.push((op.clone(), l, *span));
        Some(if compares {
            Type::Bool
        } else {
            Type::TypeVar(l)
        })
    }

    /// The operators [`Self::defer_operator_on_open_vars`] put off, now that
    /// the body's later uses have typed their operands: a number (an integer
    /// for a bitwise operator; a `char` or `bool` may be compared) is what
    /// the operator reads. An operand still unknown is left to
    /// `report_unsolved_call_vars`, which says the closure parameter needs
    /// an annotation.
    pub(super) fn discharge_deferred_operand_vars(&mut self) {
        for (op, id, span) in std::mem::take(&mut self.deferred_operand_vars) {
            let t = self.resolved_now(&Type::TypeVar(id));
            let t = strip_refs_for_compare(&t).clone();
            let literal = match &t {
                Type::TypeVar(v) => match super::inference::literal_var_kind(*v) {
                    Some(k) => Some(k),
                    None => continue,
                },
                _ => None,
            };
            if super::exprs::contains_type_var(&t) && literal.is_none() || t == Type::Error {
                continue;
            }
            let int = matches!(t, Type::Int(_) | Type::UInt(_))
                || matches!(literal, Some(super::inference::LiteralKind::Int));
            let number = int
                || matches!(t, Type::Float(_))
                || matches!(literal, Some(super::inference::LiteralKind::Float));
            let ok = match op {
                BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => int,
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq => {
                    number || matches!(t, Type::Char | Type::Bool)
                }
                _ => number,
            };
            if !ok {
                self.type_error(
                    format!(
                        "'{}' on '{}': a closure parameter that a later use types \
                         takes an operator only as a number; annotate the parameter \
                         with its type (design.md § Closures)",
                        super::const_eval::binop_glyph(&op),
                        type_display(&t)
                    ),
                    span,
                    TypeErrorKind::InvalidBinaryOp,
                );
            }
        }
    }

    pub(super) fn arithmetic_rejection_message(
        &self,
        op: &BinOp,
        ty: &Type,
        right_ty: &Type,
    ) -> String {
        let Some(trait_name) = Self::arithmetic_operator_trait(op) else {
            return format!(
                "arithmetic operator requires numeric type, found '{}'",
                type_display(ty)
            );
        };
        // A `String` LEFT operand under `+` reaches this arm only because the
        // RIGHT one is not a String — `String + String` is accepted a few
        // branches above. Saying "does not implement trait Add" here would be
        // FALSE, and falsely specific in a way the old vague wording never was:
        // String does implement Add, the other operand is the fault. Report the
        // operand instead. (`String - String` still lands on the missing-impl
        // message below, which is correct — there is no `Sub` for String.)
        if matches!(op, BinOp::Add) && is_string_concat_operand(ty) {
            return format!(
                "'+' on 'String' requires a 'String' right operand, found '{}'",
                type_display(right_ty)
            );
        }
        let base = format!(
            "type '{}' does not implement trait {}",
            type_display(ty),
            trait_name
        );
        // Python's `"ab" * 3` (B-2026-11-22-5): Kāra's text has no repeat.
        let int_right = super::types::is_integer(right_ty);
        if matches!(op, BinOp::Mul) && is_string_concat_operand(ty) && int_right {
            return format!(
                "{base}: `s * n` is Python's string repetition, which Kāra writes \
                 `s.repeat(n)` (library/strings.md)"
            );
        }
        match ty {
            // Python's set difference (B-2026-12-25-13).
            Type::Named { name, .. }
                if (name == "Set" || name == "SortedSet") && matches!(op, BinOp::Sub) =>
            {
                format!("{base}: a set difference is `a.difference(b)` (library/collections.md)")
            }
            // Python's `[0] * n` (B-2026-12-30-8): repetition, not append —
            // naming `extend` here sends the author to the wrong operation.
            Type::Named { name, .. } if name == "Vec" && matches!(op, BinOp::Mul) && int_right => {
                format!(
                    "{base}: `[value] * n` is Python's list repetition, which Kāra \
                     writes `Vec.filled(n, value)` for a single repeated value \
                     (library/collections.md)"
                )
            }
            Type::Named { name, .. } if name == "Vec" || name == "VecDeque" => format!(
                "{base}; there is deliberately no `impl {trait_name} for {name}[T]` — \
                 use `a.extend(b)` to append b's elements to a"
            ),
            Type::Named { name, .. } if self.env.distinct_types.contains_key(name) => format!(
                "{base}; add #[derive(Arithmetic)] to '{name}' to use arithmetic \
                 operators between two '{name}' values, or unwrap explicitly"
            ),
            // B-2026-10-22-40: under D5 a bare `a: T` borrows, and the
            // operator traits take their operands by value.
            Type::Ref(inner) if matches!(inner.as_ref(), Type::TypeParam(_)) => format!(
                "{base}: a bare `{t}` parameter borrows (core-semantics.md §4.1), and \
                 `{trait_name}` takes its operands by value, so declare it `own {t}`, \
                 or bound `{t}: Copy` as well",
                t = type_display(inner),
            ),
            _ => base,
        }
    }

    /// Whether an ordering operator on `ty` can be lowered to a hand-written
    /// comparator body (B-2026-08-26-10).
    ///
    /// This is deliberately NOT a relaxation of `type_supports_partial_ord`.
    /// That predicate answers "does the DERIVE machinery support this type",
    /// and the bug row that opened this work measured what happens when it is
    /// made to answer yes for a hand-written impl: the operator still runs the
    /// declaration-order comparator, so a reversing `cmp` silently produced the
    /// opposite answer. The derive predicate stays exactly as it was; this is a
    /// separate question — "is there a user body for the operator to call" —
    /// asked only at the operator's own gate, and it is true only when lowering
    /// really will route to that body.
    ///
    /// It must therefore agree with `lowering::ordering_dispatch_comparator`.
    /// Accepting here without a matching desugaring there is the failure mode
    /// the row warns about — a rejection traded for a broken program — so both
    /// sides ask for exactly the same thing: an ordering impl that supplies
    /// `cmp`, or ALL FOUR of the direct `lt`/`le`/`gt`/`ge` methods.
    ///
    /// All four, not any one, and this gate was measured getting it wrong. This
    /// arm accepts a type for the whole `<` `<=` `>` `>=` surface at once, but
    /// lowering picks a target per operator: with `lt` defined and no `cmp`,
    /// `a < b` lowered to the real `P.lt` while `a > b` lowered to a `P.gt`
    /// nobody wrote, and the program passed `karac check` before dying with
    /// `path 'P.gt' has no interpreter evaluation rule` — the very symptom this
    /// row exists to remove, reintroduced through the front door. A partial
    /// direct-method impl is now refused, and the author is pointed at `cmp`,
    /// which covers all four by construction.
    ///
    /// The method lookup is TYPE-WIDE rather than per-impl-block for the same
    /// agree-with-lowering reason: lowering reads `trait_impl_methods`, which is
    /// keyed `(type, method)` with no impl-block boundary, so asking per-block
    /// here could refuse a spelling lowering would have accepted.
    ///
    /// `partial_cmp` alone is enough since the operators desugar through
    /// `PartialOrd.partial_cmp` (483fef4dbc). The same question decides a
    /// `T: PartialOrd` bound ([`super::env::TypeEnv::user_ordering_dispatches`]).
    pub(super) fn ordering_operator_dispatches(&self, ty: &Type) -> bool {
        let name = match ty {
            Type::Named { name, .. } | Type::Shared(name) => name.as_str(),
            _ => return false,
        };
        // Mirror `target_type_name`'s FIRST question exactly: it resolves a user
        // operand only when `trait_impls` — `(trait, type)` pairs — carries
        // `("Ord", name)`. Anything weaker accepts a type lowering will refuse.
        // Measured: with `partial_cmp` in an `impl PartialOrd` and `cmp` in an
        // INHERENT `impl P`, a laxer gate passed `karac check` and both backends
        // then failed ("operator 'Lt' is not defined for operands of type
        // 'Struct'" / "Unsupported struct binary op: Lt"), because lowering found
        // no `impl Ord` and emitted nothing at all.
        // Either ordering trait: `target_type_name` accepts both, because the
        // operators desugar through `PartialOrd.partial_cmp` per design.md and
        // fall back to `Ord.cmp` for a type that carries only the latter.
        self.env.user_ordering_dispatches(name)
    }

    /// The rejection message for a comparison operator whose derive-based gate
    /// failed, specialized for a type that carries a HAND-WRITTEN
    /// operator-trait impl (B-2026-08-26-10).
    ///
    /// The plain "type 'T' does not implement PartialEq" is a flat denial of an
    /// impl the author is looking at, and "add #[derive(PartialEq)]" is worse
    /// than useless there: it compiles, and then the operator uses structural
    /// comparison (or, for ordering, a DECLARATION-ORDER comparator) while the
    /// body they wrote is never called. Measured on both backends.
    ///
    /// What the two families can offer differs, so they are not merged:
    ///
    /// * EQUALITY never reaches here with an impl: `==` calls
    ///   `PartialEq.eq` (design.md § operator traits), so a hand-written
    ///   `impl PartialEq` satisfies the gate on every path. The message
    ///   that told the author to add `impl Eq` described the legacy
    ///   lowering, which only the plain typecheck path still imitated
    ///   (B-2026-11-20-66).
    ///
    /// * ORDERING now dispatches through `cmp`, so a complete
    ///   `impl PartialOrd + impl Ord` never reaches this message at all
    ///   (`ordering_operator_dispatches` accepts it and lowering emits
    ///   `T.cmp(a, b).is_lt()`). What is left here is the ONE ordering shape
    ///   that still cannot be lowered: an impl that supplies `partial_cmp` but
    ///   no `cmp`, because the `Option[Ordering].is_lt()` its desugaring needs
    ///   is unimplemented in codegen. That has a real workaround — write the
    ///   `impl Ord` too — so the message gives it rather than prescribing the
    ///   derive that would discard the body.
    fn comparison_impl_written_but_undispatched(
        &self,
        ty: &Type,
        equality: bool,
    ) -> Option<String> {
        let name = match ty {
            Type::Named { name, .. } | Type::Shared(name) => name.as_str(),
            _ => return None,
        };
        let disp = type_display(ty);
        if equality {
            return None;
        }
        let has_po = self.env.has_impl("PartialOrd", name, &[]);
        let has_o = self.env.has_impl("Ord", name, &[]);
        if !has_po && !has_o {
            return None;
        }
        // Reaching here with a dispatchable impl is impossible — the gate
        // short-circuits on `ordering_operator_dispatches` — so the only
        // ordering impl that gets this message is one without a `cmp` body.
        let written = if has_po && has_o {
            "'impl PartialOrd' and 'impl Ord'"
        } else if has_po {
            "'impl PartialOrd'"
        } else {
            "'impl Ord'"
        };
        Some(format!(
            "ordering operators dispatch through 'cmp', which your {written} for \
             '{disp}' does not define — add 'impl Ord for {disp} {{ fn cmp(ref \
             self, other: ref {disp}) -> Ordering {{ ... }} }}' to enable '<', \
             '<=', '>', '>='; 'partial_cmp' alone cannot be lowered yet, and \
             '#[derive(PartialOrd)]' would compile but compare by field \
             DECLARATION ORDER, never calling your impl"
        ))
    }

    /// The binary operator a compound assignment implies — `x += y` means
    /// `x = x + y`, so `+=` checks under `Add`. B-2026-08-14-29: the
    /// `CompoundAssign` arm needs this to route through [`Self::infer_binary`];
    /// codegen (`src/codegen/stmts.rs`) and the interpreter
    /// (`src/interpreter/eval_stmt.rs`) each carry the same table for their own
    /// desugaring, and all three must agree on the mapping.
    pub(super) fn compound_op_binop(op: &crate::ast::CompoundOp) -> BinOp {
        use crate::ast::CompoundOp;
        match op {
            CompoundOp::Add => BinOp::Add,
            CompoundOp::Sub => BinOp::Sub,
            CompoundOp::Mul => BinOp::Mul,
            CompoundOp::Div => BinOp::Div,
            CompoundOp::Mod => BinOp::Mod,
            CompoundOp::BitAnd => BinOp::BitAnd,
            CompoundOp::BitOr => BinOp::BitOr,
            CompoundOp::BitXor => BinOp::BitXor,
            CompoundOp::Shl => BinOp::Shl,
            CompoundOp::Shr => BinOp::Shr,
        }
    }

    /// Whether `e`, a string literal or a `Some` / `Ok` / `Err` / tuple
    /// built of string literals, can take `want`, the other comparison
    /// operand's type: each literal sits where `want` has a `Str`, a
    /// `ref Str` or a `ref String`, which a literal is promoted to
    /// (design.md § `*` and `ref` in expressions; core-semantics §5.3;
    /// B-2026-11-07-54). An owned `String` slot is what the literal already
    /// types as, so it fits too, but at least one literal must not.
    fn text_literal_takes(&self, e: &Expr, want: &Type) -> bool {
        /// An unsuffixed number literal (or its negation) into a number
        /// type, a `char` literal into `char`, a `bool` into `bool`.
        fn scalar_literal_fits(e: &Expr, want: &Type) -> bool {
            match (&e.kind, want) {
                (ExprKind::Integer(_, None), Type::Int(_) | Type::UInt(_) | Type::Float(_)) => true,
                (ExprKind::Float(_, None), Type::Float(_)) => true,
                (
                    ExprKind::Unary {
                        op: UnaryOp::Neg,
                        operand,
                    },
                    Type::Int(_) | Type::Float(_),
                ) => scalar_literal_fits(operand, want),
                (ExprKind::CharLit(_), Type::Char) => true,
                (ExprKind::Bool(_), Type::Bool) => true,
                _ => false,
            }
        }
        /// A unit variant of the enum `want` names: `None` of an `Option`,
        /// `E.V` of a user enum `E` (B-2026-12-02-237).
        fn unit_variant_of(tc: &super::TypeChecker<'_>, e: &Expr, want: &Type) -> bool {
            let Type::Named { name, .. } = want else {
                return false;
            };
            match &e.kind {
                ExprKind::Identifier(n) => n == "None" && name == "Option",
                ExprKind::Path { segments, .. } => match segments.as_slice() {
                    [en, v] if en == "Option" => v == "None" && name == "Option",
                    [en, v] if en == name => tc.env.enums.get(en).is_some_and(|info| {
                        info.variants.iter().any(|(n, vi)| {
                            n == v && matches!(vi, super::types::VariantTypeInfo::Unit)
                        })
                    }),
                    _ => false,
                },
                _ => false,
            }
        }
        fn fits(tc: &super::TypeChecker<'_>, e: &Expr, want: &Type, retyped: &mut bool) -> bool {
            match (&e.kind, want) {
                (ExprKind::StringLit(_), Type::Str) => true,
                (ExprKind::StringLit(_), w) if is_str_view(w) => {
                    *retyped = true;
                    true
                }
                (ExprKind::StringLit(_), Type::Ref(inner)) if **inner == Type::Str => {
                    *retyped = true;
                    true
                }
                // A number, `char` or `bool` literal takes a `Copy` element
                // the other side views or narrows: `m.get(k) == Some(3)`
                // over `Option[ref i64]`, `o == Some(4)` over `Option[i32]`
                // (design.md §5; B-2026-11-08-22).
                (_, Type::Ref(inner)) if scalar_literal_fits(e, inner) => {
                    *retyped = true;
                    true
                }
                // A unit variant takes the type the other side views or
                // names, as a literal does: `items.last() == Some(None)`
                // over a `Vec[Option[i32]]` (B-2026-12-02-237).
                (_, Type::Ref(inner)) if unit_variant_of(tc, e, inner) => {
                    *retyped = true;
                    true
                }
                (_, w) if unit_variant_of(tc, e, w) => true,
                // A constructor of literals and unit variants where the
                // other side views a value: `Some(Some(None))` against an
                // `Option[ref Option[Option[i32]]]` (B-2026-12-02-237).
                (ExprKind::Call { .. }, Type::Ref(inner)) => {
                    let ok = fits(tc, e, inner, retyped);
                    if ok {
                        *retyped = true;
                    }
                    ok
                }
                (_, w) if scalar_literal_fits(e, w) => {
                    if !matches!(
                        w,
                        Type::Int(IntSize::I64)
                            | Type::Float(super::types::FloatSize::F64)
                            | Type::Char
                            | Type::Bool
                    ) {
                        *retyped = true;
                    }
                    true
                }
                (ExprKind::Tuple(es), Type::Tuple(ws))
                    if es.len() == ws.len() && !es.is_empty() =>
                {
                    es.iter().zip(ws).all(|(e, w)| fits(tc, e, w, retyped))
                }
                (ExprKind::Call { callee, args }, Type::Named { name, args: wa }) => {
                    let ctor = match &callee.kind {
                        ExprKind::Identifier(n) => n.as_str(),
                        ExprKind::Path { segments, .. } if segments.len() == 1 => {
                            segments[0].as_str()
                        }
                        _ => return false,
                    };
                    let slot = match (ctor, name.as_str(), wa.as_slice()) {
                        ("Some", "Option", [t]) => t,
                        ("Ok", "Result", [t, _]) => t,
                        ("Err", "Result", [_, t]) => t,
                        _ => return false,
                    };
                    matches!(args.as_slice(), [a] if fits(tc, &a.value, slot, retyped))
                }
                _ => false,
            }
        }
        // A bare number literal operand keeps its own comparison rule
        // (`c < 300` over a `u8` compares wider); only one inside a
        // constructor or tuple takes the element type.
        if scalar_literal_fits(e, want) || matches!(want, Type::Ref(t) if scalar_literal_fits(e, t))
        {
            return false;
        }
        let mut retyped = false;
        fits(self, e, want, &mut retyped) && retyped
    }

    /// Whether comparison operand `side`, a constructor or tuple literal of
    /// places and literals typed `side_ty`, is `other` but for `ref`s to
    /// `Copy` values inside it, so it can be checked against `other`.
    fn compare_reads_as_other(&mut self, side: &Expr, side_ty: &Type, other: &Type) -> bool {
        fn plain(e: &Expr) -> bool {
            match &e.kind {
                ExprKind::Identifier(_)
                | ExprKind::FieldAccess { .. }
                | ExprKind::Integer(..)
                | ExprKind::Float(..)
                | ExprKind::Bool(_)
                | ExprKind::CharLit(_)
                | ExprKind::StringLit(_) => true,
                _ => built(e),
            }
        }
        fn built(e: &Expr) -> bool {
            match &e.kind {
                ExprKind::Tuple(es) => !es.is_empty() && es.iter().all(plain),
                ExprKind::Call { callee, args } => {
                    let ctor = match &callee.kind {
                        ExprKind::Identifier(n) => n.as_str(),
                        ExprKind::Path { segments, .. } => {
                            segments.last().map(String::as_str).unwrap_or("")
                        }
                        _ => "",
                    };
                    matches!(ctor, "Some" | "Ok" | "Err") && args.iter().all(|a| plain(&a.value))
                }
                _ => false,
            }
        }
        if !built(side)
            || side_ty == other
            || super::exprs::contains_type_var(other)
            || self.mentions_foreign_param(other)
        {
            return false;
        }
        self.reads_as(other, side_ty)
    }

    /// `have` is `want` but for `ref`s to `Copy` values it holds, at the top
    /// or inside an `Option` / `Result` / tuple, and for a variant's
    /// parameters nothing decided.
    fn reads_as(&self, want: &Type, have: &Type) -> bool {
        match (want, have) {
            (w, Type::Ref(inner)) if !matches!(w, Type::Ref(_) | Type::MutRef(_)) => {
                **inner == *w && self.is_copy_type_during_check(inner)
            }
            (Type::Tuple(ws), Type::Tuple(hs)) if ws.len() == hs.len() => ws
                .iter()
                .zip(hs)
                .all(|(w, h)| w == h || self.reads_as(w, h)),
            (Type::Named { name: wn, args: wa }, Type::Named { name: hn, args: ha })
                if wn == hn
                    && wa.len() == ha.len()
                    && matches!(wn.as_str(), "Option" | "Result") =>
            {
                // A parameter nothing decided (`Ok(n)`'s error type) is
                // the other side's.
                wa.iter().zip(ha).all(|(w, h)| {
                    w == h
                        || self.reads_as(w, h)
                        || matches!(h, Type::TypeVar(_))
                        || (matches!(h, Type::TypeParam(_)) && self.mentions_foreign_param(h))
                })
            }
            _ => false,
        }
    }

    /// `t` with every variable the substitutions have solved put in.
    pub(super) fn resolved_now(&self, t: &Type) -> Type {
        super::inference::resolve_type_vars(
            t,
            &self.env.substitutions,
            &HashMap::new(),
            &self.env.const_substitutions,
            &HashMap::new(),
        )
    }

    /// design.md § Type inference: a literal operand is a variable the
    /// other operand fixes (B-2026-11-07-3). Two literals of one kind are
    /// one variable, which arithmetic results in (`x + x` with `let x = 5;`
    /// is still open to a later `take_i32`), and a shift's literal left side
    /// is its result. `None` leaves the operator to the rest of
    /// `infer_binary`, with any literal there still open.
    fn literal_binary(
        &mut self,
        op: &BinOp,
        left_ty: &mut Type,
        right_ty: &mut Type,
        left: &Expr,
        right: &Expr,
        span: &Span,
    ) -> Option<Type> {
        use super::inference::LiteralKind;
        // An operand inferred before the other one fixed its literal reads
        // as what it was fixed to (`left == total - left - x`).
        for t in [&mut *left_ty, &mut *right_ty] {
            if super::exprs::contains_type_var(t) {
                *t = self.resolved_now(t);
            }
        }
        let ll = self.unbound_literal_var(strip_refs_for_compare(left_ty));
        let rl = self.unbound_literal_var(strip_refs_for_compare(right_ty));
        if ll.is_none() && rl.is_none() {
            return None;
        }
        let arith = matches!(
            op,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
        );
        let bits = matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor);
        let compares = matches!(
            op,
            BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq
        );
        let result = |l: super::types::TypeVarId| {
            if compares {
                Type::Bool
            } else {
                Type::TypeVar(l)
            }
        };
        match (ll, rl) {
            (Some((l, lk)), Some((r, rk)))
                if lk == rk && (arith || compares || (bits && lk == LiteralKind::Int)) =>
            {
                super::inference::unify_types(
                    &Type::TypeVar(l),
                    &Type::TypeVar(r),
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                );
                Some(result(l))
            }
            (Some((l, LiteralKind::Int)), _) if matches!(op, BinOp::Shl | BinOp::Shr) => {
                // Its amount is judged once the literal's type is settled
                // (B-2026-11-16-323), unless a promotion judges it first.
                if let Some(n) = Self::const_shift_amount(right) {
                    if !(self.promoting_literal_tree && Self::is_int_literal_operator_tree(left)) {
                        self.pending_const_shifts.push((l, n, *span));
                    }
                }
                if rl.is_some() {
                    *right_ty = self.settle_literals(right_ty);
                    self.record_expr_type(&right.span, right_ty);
                    self.record_node_type(right.id, right_ty);
                }
                is_integer(strip_refs_for_compare(right_ty)).then_some(Type::TypeVar(l))
            }
            // A shift's right side is any integer, and fixes nothing.
            (None, Some(_)) if matches!(op, BinOp::Shl | BinOp::Shr) => {
                *right_ty = self.settle_literals(right_ty);
                self.record_expr_type(&right.span, right_ty);
                self.record_node_type(right.id, right_ty);
                None
            }
            // A literal beside a variable that is not a literal's: one type.
            (Some((l, _)), None) | (None, Some((l, _))) if arith || compares || bits => {
                let (lit_side, other) = if ll.is_some() {
                    (left, &*right_ty)
                } else {
                    (right, &*left_ty)
                };
                let other = self.resolved_now(strip_refs_for_compare(other));
                if !matches!(other, Type::TypeVar(_)) {
                    // A literal written in the operator takes its peer's
                    // type, as it always has; a binding holding one keeps
                    // its default and widens by § Mixed-width operands, so
                    // `h ^ b` with `let mut h = 2166136261;` and `b: u8`
                    // stays `i64`. So does a literal compared with a narrower
                    // value it does not fit (`c < 300` over `c: u8`): the
                    // comparison widens, and only arithmetic must fit its peer.
                    let unfit = compares
                        && Self::int_literal_operator_tree_value(lit_side).is_some_and(|v| {
                            Self::int_literal_range(&other).is_some_and(|(lo, hi)| v < lo || v > hi)
                        });
                    // Beside an integer type that does not widen into the
                    // default (`u64`, `usize`, `i128`, `u128`), the binding's
                    // literal takes that type instead: `i - k` with
                    // `let k = 2;` and `i: u64` (design.md §8 Literals,
                    // B-2026-11-08-18).
                    let lit_kind = if ll.is_some() { ll } else { rl }.map(|(_, k)| k);
                    // A compound assignment into a target whose type is
                    // fixed is an assignment to it, so the value's literal
                    // takes the target's type: `rods[i] |= bit` with
                    // `let bit = 4;` and `rods: [u8; 10]` (design.md §8
                    // Literals, kata 2103 ruling).
                    let into_fixed_target = ll.is_none()
                        && !left.id.is_dummy()
                        && self.compound_assign_target == Some(left.id)
                        && match lit_kind {
                            Some(LiteralKind::Int) => is_integer(&other),
                            Some(LiteralKind::Float) => matches!(other, Type::Float(_)),
                            None => false,
                        };
                    let takes_other = into_fixed_target
                        || (lit_kind == Some(LiteralKind::Int)
                            && is_integer(&other)
                            && !super::types::int_coercion_is_widening(
                                &other,
                                &Type::Int(super::types::IntSize::I64),
                            )
                            && other != Type::Int(super::types::IntSize::I64));
                    if !is_literal_tree(lit_side) && takes_other {
                        super::inference::unify_types(
                            &Type::TypeVar(l),
                            &other,
                            &mut self.env.substitutions,
                            &mut self.env.const_substitutions,
                        );
                        let ty = if ll.is_some() {
                            &mut *left_ty
                        } else {
                            &mut *right_ty
                        };
                        *ty = self.resolved_now(ty);
                        self.record_expr_type(&lit_side.span, ty);
                        self.record_node_type(lit_side.id, ty);
                        return None;
                    }
                    // A binding's integer literal compared with a type that
                    // widens into the default fixes nothing and is not
                    // settled where it stands: a comparison has no result
                    // type to choose, so a later use may still fix it, and
                    // with none it ends at the default as the rule wants
                    // (design.md §8 Literals, B-2026-11-14-1). Signedness is
                    // judged at the type it ends with. A tree of literal
                    // operators (`1 << b`) is not a binding: it takes its
                    // peer's type below (B-2026-10-29-28).
                    if compares
                        && !unfit
                        && !is_literal_tree(lit_side)
                        && !Self::is_int_literal_operator_tree(lit_side)
                        && lit_kind == Some(LiteralKind::Int)
                        && is_integer(&other)
                    {
                        self.deferred_literal_compares
                            .push((left.clone(), right.clone(), *span));
                        return Some(Type::Bool);
                    }
                    if !is_literal_tree(lit_side) || unfit {
                        let ty = if ll.is_some() {
                            &mut *left_ty
                        } else {
                            &mut *right_ty
                        };
                        *ty = self.settle_literals(ty);
                        self.record_expr_type(&lit_side.span, ty);
                        self.record_node_type(lit_side.id, ty);
                    }
                    return None;
                }
                // A variable nothing has typed yet (an unannotated closure
                // parameter, `|x| x + 1`) becomes the literal's, so it stays
                // open for a later use in the body (`let y: i32 = f(2)`) and
                // takes the default only at the end, as the literal would.
                // Bound the other way, the literal's kind was lost and the
                // parameter was `i64` by the closure's end (design.md §8
                // Type variables; review-thread ruling 2026-11-24,
                // B-2026-11-24-15).
                let other = self.resolved_now(strip_refs_for_compare(&other));
                if let Type::TypeVar(v) = other {
                    if v != l
                        && super::inference::literal_var_kind(v).is_none()
                        && self.open_closure_param_vars.contains(&v)
                    {
                        let ok = super::inference::unify_types(
                            &Type::TypeVar(v),
                            &Type::TypeVar(l),
                            &mut self.env.substitutions,
                            &mut self.env.const_substitutions,
                        );
                        if ok {
                            self.held_open_literals.push(l);
                            self.open_closure_param_literals.push(l);
                        }
                        return ok.then(|| result(l));
                    }
                }
                super::inference::unify_types(
                    &Type::TypeVar(l),
                    &other,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                )
                .then(|| result(l))
            }
            _ => None,
        }
    }

    pub(super) fn infer_binary(
        &mut self,
        op: &BinOp,
        left: &Expr,
        right: &Expr,
        span: &Span,
    ) -> Type {
        // Arithmetic-returns-base (design.md § Refinement Types: "Arithmetic
        // on refined types returns the base type — no automatic constraint
        // propagation"). Strip any refinement off the operand types before
        // the result-type logic below, so `Positive + Positive -> i64` and
        // comparisons / bitwise ops on refined operands operate on the base.
        // The operands' *own* recorded types (in `expr_types`) are untouched
        // — only the local types driving this binop's result are normalized.
        // B-2026-10-14-27 — a comparison borrows its operands, so `*w ==
        // target` reads through the view and copies nothing.
        let compares = matches!(
            op,
            BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq
        );
        let mut borrowed = Vec::new();
        if compares {
            for side in [left, right] {
                if let ExprKind::Unary {
                    op: UnaryOp::Deref, ..
                } = &side.kind
                {
                    let key = SpanKey::from_span(&side.span);
                    if self.borrowed_deref_operands.insert(key) {
                        borrowed.push(key);
                    }
                }
            }
        }
        // design.md § Collection literals: an empty literal takes its element
        // types from the expected type, and in a comparison that is the other
        // operand's: `v == []` (B-2026-11-04-75).
        let empty = |e: &Expr| matches!(&e.kind, ExprKind::ArrayLiteral(v) if v.is_empty());
        // So is a list literal's whole type, for `==` and `!=`: with `m:
        // Array[u8, 4]`, `m != [75, 82, 69, 67]` builds an `Array[u8, 4]`,
        // with `s: Set[i64]`, `s == [1, 2]` a `Set`, and with `v: Vec[i32]`,
        // `v == [1, 2]` a `Vec[i32]` (B-2026-11-13-2).
        let list = |e: &Expr| matches!(&e.kind, ExprKind::ArrayLiteral(v) if !v.is_empty());
        // A repeat literal takes the same path against an `Array`, so
        // `need == [0; 4]` with `need: Array[i32, 4]` builds an
        // `Array[i32, 4]` rather than keeping the literal's default `i64`
        // and stopping every backend on mismatched MIR operands
        // (B-2026-12-05-6). Against a `Vec` it is read as written, below.
        let repeat = |e: &Expr| {
            matches!(
                &e.kind,
                ExprKind::RepeatLiteral { type_name, .. }
                    if type_name.as_deref().is_none_or(|n| n == "Array")
            )
        };
        let lit = |e: &Expr| list(e) || repeat(e);
        let equality = matches!(op, BinOp::Eq | BinOp::NotEq);
        let lit_side = if equality && lit(right) && !lit(left) && !empty(left) {
            Some(false)
        } else if equality && lit(left) && !lit(right) && !empty(right) {
            Some(true)
        } else {
            None
        };
        let (mut left_ty, mut right_ty) = if let Some(lit_left) = lit_side {
            let (other, lit) = if lit_left {
                (right, left)
            } else {
                (left, right)
            };
            let o = strip_refinement(&self.infer_expr(other)).clone();
            let want = self.resolved_now(strip_refs_for_compare(&o));
            // A `Slice[T]` is met by a `Vec[T]` of the literal, compared as
            // a slice: `assert_eq(m.read_bytes(4, 2), [0x44, 0x33])` with a
            // `Slice[u8]` (example:rv32).
            let want = match want {
                Type::Slice { element, .. } => Type::Named {
                    name: "Vec".to_string(),
                    args: vec![*element],
                },
                other => other,
            };
            let builds = match &want {
                Type::Array { .. } => true,
                // A repeat literal against a `Vec` / `Set` is read as
                // written (B-2026-12-05-6); only a list literal builds one.
                Type::Named { name, args } if list(lit) => {
                    matches!(name.as_str(), "Vec" | "Set") && args.len() == 1
                }
                _ => false,
            };
            let l = if builds {
                strip_refinement(&self.check_expr(lit, &want)).clone()
            } else {
                strip_refinement(&self.infer_expr_open(lit)).clone()
            };
            if lit_left {
                (l, o)
            } else {
                (o, l)
            }
        } else if compares && empty(right) && !empty(left) {
            // The comparison reads the other side's literals at their type
            // now, as it does below (`let v = [1, 2]; v == []`).
            let l = strip_refinement(&self.infer_expr(left)).clone();
            let l = self.settle_nested_literals(&l);
            let want = strip_refs_for_compare(&l).clone();
            let r = strip_refinement(&self.check_expr(right, &want)).clone();
            (l, r)
        } else if compares && empty(left) && !empty(right) {
            let r = strip_refinement(&self.infer_expr(right)).clone();
            let r = self.settle_nested_literals(&r);
            let want = strip_refs_for_compare(&r).clone();
            let l = strip_refinement(&self.check_expr(left, &want)).clone();
            (l, r)
        } else {
            let l = strip_refinement(&self.infer_expr_open(left)).clone();
            let r = strip_refinement(&self.infer_expr_open(right)).clone();
            (l, r)
        };
        for key in borrowed {
            self.borrowed_deref_operands.remove(&key);
        }
        // A `Never` operand (`let a = { return 7; }; a + 1`) means the
        // operation is never reached. `Never` coerces to whatever its use
        // needs (design.md § Types, the bottom type), so it takes the other
        // operand's type, and two `Never` operands make a `Never` result
        // (B-2026-11-27-11).
        match (
            matches!(self.resolved_now(&left_ty), Type::Never),
            matches!(self.resolved_now(&right_ty), Type::Never),
        ) {
            (true, true) => return Type::Never,
            (true, false) => left_ty = right_ty.clone(),
            (false, true) => right_ty = left_ty.clone(),
            (false, false) => {}
        }
        // An `if`, `match` or block whose every value is an unsuffixed
        // literal takes the other operand's numeric type, as a literal
        // written there does: `r += if up { 1 } else { -1 }` with `r: i32`
        // (design.md §8 Literals, B-2026-11-10-6, kata 2087).
        if !matches!(op, BinOp::And | BinOp::Or | BinOp::Shl | BinOp::Shr) {
            let compound = |e: &Expr| {
                matches!(
                    e.kind,
                    ExprKind::If { .. } | ExprKind::Match { .. } | ExprKind::Block(_)
                )
            };
            let numeric = |t: &Type| matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_));
            let l = self.resolved_now(strip_refs_for_compare(&left_ty));
            let r = self.resolved_now(strip_refs_for_compare(&right_ty));
            if compound(right) && numeric(&l) && r != l && Self::literal_tree_fits(right, &l) {
                // Its branches' literals may still be one open variable
                // (`if c { 1 } else { -1 }`): it is this type too.
                if let Some((id, _)) = self.unbound_literal_var(&r) {
                    super::inference::unify_types(
                        &Type::TypeVar(id),
                        &l,
                        &mut self.env.substitutions,
                        &mut self.env.const_substitutions,
                    );
                }
                self.promote_literal_tree(right, &l);
                self.record_node_type(right.id, &l);
                right_ty = l;
            } else if compound(left) && numeric(&r) && l != r && Self::literal_tree_fits(left, &r) {
                if let Some((id, _)) = self.unbound_literal_var(&l) {
                    super::inference::unify_types(
                        &Type::TypeVar(id),
                        &r,
                        &mut self.env.substitutions,
                        &mut self.env.const_substitutions,
                    );
                }
                self.promote_literal_tree(left, &r);
                self.record_node_type(left.id, &r);
                left_ty = r;
            }
        }
        if let Some(t) = self.literal_binary(op, &mut left_ty, &mut right_ty, left, right, span) {
            return t;
        }
        // design.md § Type inference: an operand whose type is still a
        // variable (`best.unwrap()` of `let mut best = None;`) is fixed by
        // the other operand, as any later use fixes it (B-2026-11-06-13).
        if !matches!(op, BinOp::And | BinOp::Or | BinOp::Shl | BinOp::Shr) {
            let l = self.resolved_now(&left_ty);
            let r = self.resolved_now(&right_ty);
            let known = |t: &Type| {
                !super::exprs::contains_type_var(t) && !matches!(t, Type::Error | Type::Never)
            };
            if matches!(strip_refs_for_compare(&r), Type::TypeVar(_)) && known(&l) {
                let fixed = strip_refs_for_compare(&l).clone();
                super::inference::unify_types(
                    strip_refs_for_compare(&r),
                    &fixed,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                );
                right_ty = self.resolved_now(&right_ty);
                self.record_expr_type(&right.span, &right_ty);
                self.record_node_type(right.id, &right_ty);
            } else if matches!(strip_refs_for_compare(&l), Type::TypeVar(_)) && known(&r) {
                let fixed = strip_refs_for_compare(&r).clone();
                super::inference::unify_types(
                    strip_refs_for_compare(&l),
                    &fixed,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                );
                left_ty = self.resolved_now(&left_ty);
                self.record_expr_type(&left.span, &left_ty);
                self.record_node_type(left.id, &left_ty);
            }
        }
        // A literal the other operand could not fix takes its default here,
        // as it had before literals were variables (B-2026-11-07-3).
        for (side, ty) in [(left, &mut left_ty), (right, &mut right_ty)] {
            if self
                .unbound_literal_var(strip_refs_for_compare(ty))
                .is_some()
            {
                *ty = self.settle_literals(ty);
                self.record_expr_type(&side.span, ty);
                self.record_node_type(side.id, ty);
            }
        }
        // design.md § Closures (synthesis mode): a closure parameter nothing
        // has typed yet is typed by a later use in the same body (`let f =
        // |x, n| x + n; f(1, 2)`), so an operator on two such variables
        // makes them one type and is judged at the end of `check`, where a
        // parameter still unknown is §8's "cannot infer closure parameter
        // type" rather than a missing operator trait (B-2026-11-10-8).
        if let Some(t) = self.defer_operator_on_open_vars(op, &left_ty, &right_ty, span) {
            return t;
        }
        // A tuple of open literals (`let pair = (2, 5)`) compared with a
        // tuple of values takes their types, read as values: `pair == (n, 5)`
        // with `n: ref i64` (design.md §8 Literals, B-2026-11-10-40).
        if compares {
            let l = self.resolved_now(&left_ty);
            let r = self.resolved_now(&right_ty);
            for (mine, theirs, left_side) in [(l.clone(), r.clone(), true), (r, l, false)] {
                let open_parts = |t: &Type| match t {
                    Type::Tuple(ts) => ts.iter().any(|p| self.unbound_literal_var(p).is_some()),
                    _ => false,
                };
                if !open_parts(&mine) {
                    continue;
                }
                let want = Self::peel_scalar_refs_in_tuple(&theirs);
                // Two tuples that both hold open literals meet part by part
                // (`(0, k) > (v, 2)`: each side fixes the other's literal,
                // B-2026-11-19-41); anything else open on the other side
                // is not a type to take.
                let both_open_tuples = matches!((&mine, &want), (Type::Tuple(a), Type::Tuple(b))
                    if a.len() == b.len() && open_parts(&want));
                if super::exprs::contains_type_var(&want) && !both_open_tuples {
                    continue;
                }
                let mut subs = self.env.substitutions.clone();
                let mut consts = self.env.const_substitutions.clone();
                if super::inference::unify_types(&mine, &want, &mut subs, &mut consts) {
                    self.env.substitutions = subs;
                    self.env.const_substitutions = consts;
                    let now = self.resolved_now(&mine);
                    if left_side {
                        left_ty = now;
                    } else {
                        right_ty = now;
                    }
                    break;
                }
            }
        }
        // B-2026-10-29-35 — a constructor or tuple operand of a comparison is
        // checked against the other operand's type where it differs from it
        // only by `ref`s to `Copy` values: `value == Some(n)` with `n` an
        // item of `v.iter()` reads `n` as the `i64` it is (core-semantics
        // §5.10), as `let w: Option[i64] = Some(n)` does.
        if compares {
            // A string literal inside a constructor takes the element type
            // the other operand fixes: `opt == Some("")` with `opt:
            // Option[Str]`, `lines.last() == Some("")` over a `Vec[Str]`
            // (design.md § `*` and `ref` in expressions; B-2026-11-07-54).
            for (lit, other_ty, is_right) in [
                (right, left_ty.clone(), true),
                (left, right_ty.clone(), false),
            ] {
                let want = strip_refs_for_compare(&other_ty).clone();
                if self.text_literal_takes(lit, &want) {
                    let t = self.check_expr(lit, &want);
                    if t != Type::Error {
                        self.record_expr_type(&lit.span, &want);
                        self.record_node_type(lit.id, &want);
                        if is_right {
                            right_ty = want;
                        } else {
                            left_ty = want;
                        }
                    }
                    break;
                }
            }
            if self.compare_reads_as_other(right, &right_ty, &left_ty) {
                self.check_expr(right, &left_ty);
                self.record_expr_type(&right.span, &left_ty);
                self.record_node_type(right.id, &left_ty);
                right_ty = left_ty.clone();
            } else if self.compare_reads_as_other(left, &left_ty, &right_ty) {
                self.check_expr(left, &right_ty);
                self.record_expr_type(&left.span, &right_ty);
                self.record_node_type(left.id, &right_ty);
                left_ty = right_ty.clone();
            }
            // A tuple literal of integer literals compares at the other
            // operand's integer types: `a == (1, 2)` with `a: (i32, i32)`
            // builds an `(i32, i32)`, not the `(i64, i64)` synthesis gave
            // it (B-2026-11-04-82).
            for (lit, lit_ty, other_ty, is_right) in [
                (right, right_ty.clone(), left_ty.clone(), true),
                (left, left_ty.clone(), right_ty.clone(), false),
            ] {
                let other = Self::peel_borrow(&other_ty).clone();
                if matches!(lit.kind, ExprKind::Tuple(_))
                    && matches!(other, Type::Tuple(_))
                    && lit_ty != other
                    && self.retype_literal(&other, &lit_ty, lit.span)
                {
                    self.retyped_int_literal = None;
                    if is_right {
                        right_ty = other;
                    } else {
                        left_ty = other;
                    }
                    break;
                }
            }
        }

        if left_ty == Type::Error || right_ty == Type::Error {
            return Type::Error;
        }

        if let Some(ty) = self.user_operator_impl(op, &left_ty, &right_ty, right, span) {
            self.note_borrowed_operator_receiver(left);
            return ty;
        }

        // `c == None`, `a == Box1.Nil`: a variant whose parameters nothing
        // decided compares at the other operand's type, which typed HIR
        // records for it.
        if matches!(
            op,
            BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq
        ) {
            for (side, side_ty, other_ty) in
                [(right, &right_ty, &left_ty), (left, &left_ty, &right_ty)]
            {
                let other = Self::peel_borrow(other_ty);
                if self.is_underdetermined_variant(side, side_ty, other)
                    && !self.mentions_foreign_param(other)
                {
                    self.record_node_type(side.id, other);
                }
            }
        }

        // `f16_software_emulated` (design.md:2347) — the last starter-set
        // lint that was target-dependent rather than mechanical, and so
        // outlived the other seven (B-2026-08-22-7). Emitted HERE, in the
        // typechecker, and not from codegen: `#[allow(...)]` cascade support
        // lives on `effective_lint_level` and has no counterpart under
        // `src/codegen/`, and a lint that only exists in `--features llvm`
        // builds would be silently absent from a default `karac check`.
        //
        // That is only possible because the capability question is answered
        // WITHOUT the backend — see `target::target_has_native_f16`, whose
        // CPU list is measured with `llc` rather than inferred, precisely
        // because no LLVM-C entry point expands a CPU name to its resolved
        // subtarget features.
        if Self::arithmetic_operator_trait(op).is_some() {
            self.warn_if_f16_is_software_emulated(&left_ty, &right_ty, span);
        }

        // Pull-side closure-param inference (B-2026-07-12-10). A let-bound
        // closure with an un-annotated numeric param (`let f = |x| x + 1`) types
        // `x` as a fresh inference var; nothing else solves it, so without this
        // the arithmetic below rejects `?T0` as non-numeric. When exactly one
        // arithmetic operand resolves to an unsolved inference var and the other
        // to a concrete numeric type (here `1: i64`), solve the var to that type
        // — the closure then types as `Fn(i64) -> i64` and the later call
        // `f(5)` checks cleanly. This is the pull-side complement of the working
        // push-side case (`xs.iter().map(|x| x + 1)`, where the element type is
        // already concrete). After solving, re-resolve both operands so the
        // checks below see the concrete types. `resolve_type_var_top` is the
        // identity on a non-var / unsolved-var type, so nothing else is
        // affected.
        let (left_ty, right_ty) = if matches!(
            op,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
        ) {
            let lr = resolve_type_var_top(&left_ty, &self.env.substitutions);
            let rr = resolve_type_var_top(&right_ty, &self.env.substitutions);
            match (&lr, &rr) {
                (Type::TypeVar(id), other) if is_numeric(other) => {
                    self.env.substitutions.insert(*id, other.clone());
                }
                (other, Type::TypeVar(id)) if is_numeric(other) => {
                    self.env.substitutions.insert(*id, other.clone());
                }
                _ => {}
            }
            (
                resolve_type_var_top(&left_ty, &self.env.substitutions),
                resolve_type_var_top(&right_ty, &self.env.substitutions),
            )
        } else {
            (left_ty, right_ty)
        };

        // Element-wise tensor arithmetic on `Tensor[T, Shape]` (design.md
        // § Numerical Types — "Tensor-tensor requires exact shape match";
        // scalar broadcast via the operator trait). Handled before literal
        // promotion so the tensor path owns scalar-literal promotion to the
        // element type itself. `Add`/`Sub`/`Mul`/`Div` + `Neg` only; reduces
        // and broadcasting are separate slices (phase-11 line 47).
        if is_tensor_type(&left_ty) || is_tensor_type(&right_ty) {
            return self.infer_tensor_binary(op, &left_ty, &right_ty, left, right, span);
        }

        // Element-wise three-valued-logic arithmetic / comparison on
        // `Column[T]` (phase-11 Arrow, design.md "null + x = null", "null ==
        // null = null"). `+ - * /` yield `Column[T]`; `== != < <= > >=` yield
        // `Column[bool]`; either form null-propagates (a null slot on either
        // side → null in the result, never `false`). Handled before literal
        // promotion so the Column path owns scalar-literal promotion to the
        // element type. Col-col length agreement is a runtime check (lengths
        // aren't statically known).
        if is_column_type(&left_ty) || is_column_type(&right_ty) {
            return self.infer_column_binary(op, &left_ty, &right_ty, left, right, span);
        }

        // Element-wise SIMD arithmetic on `Vector[T, N]` (design.md § Portable
        // SIMD). Handled before literal promotion — a vector never pairs with a
        // bare scalar literal in v1 (splat-from-scalar is a separate method).
        // Slice 1 covers `+ - * / %`; bitwise ops and comparison-to-`Mask` are
        // later slices (phase-7 line 289).
        if matches!(left_ty, Type::Vector { .. }) || matches!(right_ty, Type::Vector { .. }) {
            return self.infer_vector_binary(op, &left_ty, &right_ty, left, right, span);
        }

        // Auto-deref a `ref` / `mut ref` wrapper around a numeric SCALAR
        // operand for arithmetic. design.md § "Compound assignment on `mut
        // ref` lvalues" (:5306) mandates read-through: `a = a + b` on a `mut
        // ref T` lvalue desugars to `*a = *a + b`, so the RHS reads through the
        // borrow and the binop operates on the bare scalar `T` — both operand
        // types and the result type. This mirrors the ref-stripping comparison
        // already does (`strip_refs_for_compare`), keeping arithmetic
        // consistent. Placed BEFORE Q4 literal promotion so an unsuffixed
        // literal operand (`x + 1`) still promotes to the pointee type and
        // records its span; a borrow left un-stripped makes `is_numeric` false,
        // which would skip promotion and risk a codegen literal-width mismatch.
        // The tensor / Column / Vector paths above have already returned, so
        // any borrow surviving here wraps a scalar; stripping only when the
        // pointee is numeric preserves the "requires numeric type" diagnostic
        // for a non-numeric borrow.
        //
        // The same read-through applies to the bitwise and logical operators
        // (B-2026-09-23-2): an integer borrow under `& | ^ << >>` and a bool
        // borrow under `and` / `or`, each peeled only when the pointee is the
        // kind the operator takes.
        let (left_ty, right_ty) = match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                // A borrowed `Arithmetic` distinct value reads through too:
                // `x += d` on a `mut ref` of one is `*x = *x + d`
                // (B-2026-11-18-16).
                let peel = |t: Type| match &t {
                    Type::Ref(inner) | Type::MutRef(inner)
                        if self.distinct_type_has_arithmetic(inner)
                            || self.copy_bounded_param(inner) =>
                    {
                        (**inner).clone()
                    }
                    _ => deref_numeric_scalar(t),
                };
                (peel(left_ty), peel(right_ty))
            }
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                let peel = |t: Type| match &t {
                    Type::Ref(inner) | Type::MutRef(inner) if self.copy_bounded_param(inner) => {
                        (**inner).clone()
                    }
                    _ => deref_integer_scalar(t),
                };
                (peel(left_ty), peel(right_ty))
            }
            BinOp::And | BinOp::Or => (deref_bool_scalar(left_ty), deref_bool_scalar(right_ty)),
            _ => (left_ty, right_ty),
        };

        // Q4 literal promotion: for arithmetic, comparison, and equality ops,
        // when one operand is a suffix-free numeric literal and the other is a
        // concrete numeric type T, re-record the literal's span with type T so
        // the lowering pass sees a homogeneous pair. `effective_ty` tracks the
        // canonical type for the whole expression after promotion.
        let is_promotable_op = matches!(
            op,
            BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Mod
                | BinOp::Lt
                | BinOp::LtEq
                | BinOp::Gt
                | BinOp::GtEq
                | BinOp::Eq
                | BinOp::NotEq
        );
        // After promotion these hold the effective operand types seen by the
        // match arms below. Initialised to the inferred types; overwritten when
        // promotion fires.
        let is_arith_op = matches!(
            op,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
        );
        let (eff_left_ty, eff_right_ty) = if is_promotable_op {
            // B-2026-09-29-94: `-1` is a literal too (`Neg(Integer)`), so it
            // promotes exactly as `1` does.
            let left_lit = Self::unsuffixed_num_literal(left, &right_ty);
            let right_lit = Self::unsuffixed_num_literal(right, &left_ty);
            let left_is_unsuffixed = left_lit.is_some();
            let right_is_unsuffixed = right_lit.is_some();
            if right_is_unsuffixed && !left_is_unsuffixed && is_numeric(&left_ty) {
                // Float literal cannot be promoted to an integer type.
                let can_promote =
                    !(right_lit == Some(true) && matches!(left_ty, Type::Int(_) | Type::UInt(_)));
                if can_promote {
                    self.record_promoted_literal(right, &left_ty);
                    if is_arith_op {
                        self.check_promoted_arith_literal(right, &left_ty);
                    }
                    (left_ty.clone(), left_ty.clone())
                } else {
                    (left_ty.clone(), right_ty.clone())
                }
            } else if left_is_unsuffixed && !right_is_unsuffixed && is_numeric(&right_ty) {
                let can_promote =
                    !(left_lit == Some(true) && matches!(right_ty, Type::Int(_) | Type::UInt(_)));
                if can_promote {
                    self.record_promoted_literal(left, &right_ty);
                    if is_arith_op {
                        self.check_promoted_arith_literal(left, &right_ty);
                    }
                    (right_ty.clone(), right_ty.clone())
                } else {
                    (left_ty.clone(), right_ty.clone())
                }
            } else {
                (left_ty.clone(), right_ty.clone())
            }
        } else {
            (left_ty.clone(), right_ty.clone())
        };
        let left_ty = eff_left_ty;
        let right_ty = eff_right_ty;
        // B-2026-10-15-51: beside `& | ^`, an operand built only from
        // unsuffixed integer literals (`0xC0`, `1 << 8`) takes the other
        // operand's integer type, each leaf range-checked at it: `0xC0 | c`
        // with `c: u8` is a `u8`. When both sides are such trees there is no
        // typed peer, and the context types the whole tree (B-2026-10-06-88).
        // Arithmetic and comparisons too (B-2026-10-29-28): `r + (255 << b)`
        // and `r == (1 << b)` with `r: u64` shift a `u64`, since a shift has
        // the type of its left operand.
        let (left_ty, right_ty) = if matches!(
            op,
            BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Mod
                | BinOp::Lt
                | BinOp::LtEq
                | BinOp::Gt
                | BinOp::GtEq
                | BinOp::Eq
                | BinOp::NotEq
        ) {
            let is_int = |t: &Type| matches!(t, Type::Int(_) | Type::UInt(_));
            let left_tree = Self::is_int_literal_operator_tree(left);
            let right_tree = Self::is_int_literal_operator_tree(right);
            if right_tree && !left_tree && is_int(&left_ty) && left_ty != right_ty {
                if !self.promote_int_literal_operator_tree(right, &left_ty) {
                    return Type::Error;
                }
                (left_ty.clone(), left_ty)
            } else if left_tree && !right_tree && is_int(&right_ty) && left_ty != right_ty {
                if !self.promote_int_literal_operator_tree(left, &right_ty) {
                    return Type::Error;
                }
                (right_ty.clone(), right_ty)
            } else {
                (left_ty, right_ty)
            }
        } else {
            (left_ty, right_ty)
        };

        match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                // String concatenation: `String + String -> String`. Only
                // `+` is defined for strings; codegen (`compile_string_binop`)
                // and the interpreter (`eval_ops`) both allocate a fresh
                // String and copy both operands. `String + <non-String>`
                // (and `String - String` etc.) fall through to the
                // numeric/distinct paths below and are rejected there.
                if matches!(op, BinOp::Add)
                    && is_string_concat_operand(&left_ty)
                    && is_string_concat_operand(&right_ty)
                {
                    Type::Str
                } else if is_numeric(&left_ty) {
                    // Integer operands must match EXACTLY (same width and
                    // signedness) — design.md § Integer overflow: "mixed-
                    // signedness across lhs and rhs is a type error … cast
                    // explicitly with `as`", and mixed *width* likewise
                    // (`n + x` where `n: i64`, `x: i32` is a compile error).
                    // Narrow integer types are real fixed-width types, so
                    // `i64 + u8` does not silently widen — it is rejected here
                    // and the programmer writes `x as i64`. Q4 literal
                    // promotion above already unified any suffix-free literal
                    // operand, so a surviving mismatch is between two concrete
                    // types. Same-domain floats keep the looser
                    // `types_compatible` check, but a cross-DOMAIN mix (one
                    // integer operand, one float) is rejected: Kāra has no
                    // implicit int→float promotion in arithmetic (the
                    // interpreter errors on `Int * Float`, and codegen would
                    // SILENTLY MISCOMPILE it — `types_compatible(Int, Float)`
                    // is `true` for assignment/other contexts, so this arm
                    // must guard the domain split itself). Cast explicitly with
                    // `as` (B-2026-07-04-11).
                    let left_is_int = matches!(left_ty, Type::Int(_) | Type::UInt(_));
                    let right_is_int = matches!(right_ty, Type::Int(_) | Type::UInt(_));
                    let both_ints = left_is_int && right_is_int;
                    // design.md § Mixed-width operands: the narrower operand
                    // widens within its kind when the conversion is lossless,
                    // and the result has the other operand's type
                    // (B-2026-11-03-12). MIR lowering widens the operand.
                    let mut result = left_ty.clone();
                    if both_ints && left_ty != right_ty {
                        if int_cast_preserves_all_values(&left_ty, &right_ty) {
                            result = right_ty.clone();
                        } else if !int_cast_preserves_all_values(&right_ty, &left_ty) {
                            // Neither type holds every value of the other
                            // (`i32 + u32`, `u64 + i64`): the result would be
                            // a third type, so `as` chooses (B-2026-08-17-11
                            // named the widening repair when there was one;
                            // that case now widens implicitly).
                            let l_disp = type_display(&left_ty);
                            let r_disp = type_display(&right_ty);
                            let i64_ty = Type::Int(IntSize::I64);
                            let drop_cast = if left_ty == i64_ty {
                                self.usize_cast_of_an_i64(right)
                            } else if right_ty == i64_ty {
                                self.usize_cast_of_an_i64(left)
                            } else {
                                None
                            };
                            match drop_cast {
                                Some(fix) => self.type_error_with_fix_it(
                                    format!(
                                        "cannot mix integer types '{l_disp}' and \
                                         '{r_disp}' in arithmetic — sizes, lengths and \
                                         indices are `i64` in Kāra (`usize` is for \
                                         FFI), so {}",
                                        usize_cast_remedy(&fix)
                                    ),
                                    right.span,
                                    TypeErrorKind::TypeMismatch,
                                    fix,
                                ),
                                None => {
                                    // `let mut l = 0usize; .. r - l + 1` with `r`
                                    // from `0..s.len()`: the written `usize`
                                    // gets its fix to `i64` (kata 2024).
                                    self.note_pointer_int_mix(&left_ty, &right_ty);
                                    self.type_error(
                                        format!(
                                            "cannot mix integer types '{l_disp}' and \
                                         '{r_disp}' in arithmetic — they must match; \
                                         cast explicitly with `as`, choosing the \
                                         direction deliberately: neither type can \
                                         represent every value of the other"
                                        ),
                                        right.span,
                                        TypeErrorKind::TypeMismatch,
                                    )
                                }
                            }
                        }
                    } else if (left_is_int && matches!(right_ty, Type::Float(_)))
                        || (right_is_int && matches!(left_ty, Type::Float(_)))
                    {
                        // Exactly one operand is an integer, the other a float.
                        //
                        // B-2026-07-30-13 — this arm used to be keyed on
                        // `left_is_int != right_is_int`, which does NOT mean
                        // "one int, one float": the block is entered whenever
                        // the LEFT operand is numeric, so the other side can be
                        // ANY type. `s + q.pop_front()` (an `Option[i64]`, from
                        // the near-universal habit of forgetting `.unwrap()`)
                        // was therefore reported as "cannot mix integer and
                        // floating-point operands ('i64' and 'Option[i64]')" —
                        // naming a floating-point type that is not in the
                        // program and sending the reader to look for a cast that
                        // would not help. Require the other side to actually be
                        // a float; everything else falls to the mismatch arm
                        // below, which now carries an unwrap hint.
                        let int_side = if left_is_int { &left_ty } else { &right_ty };
                        let float_side = if left_is_int { &right_ty } else { &left_ty };
                        self.type_error(
                            format!(
                                "cannot mix integer and floating-point operands ('{}' and '{}') in \
                                 arithmetic — there is no implicit promotion; cast explicitly with \
                                 `as` (e.g. `{} as {}`)",
                                type_display(&left_ty),
                                type_display(&right_ty),
                                type_display(int_side),
                                type_display(float_side),
                            ),
                            right.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    } else if matches!(
                        (&left_ty, &right_ty),
                        (
                            Type::Float(super::FloatSize::F32),
                            Type::Float(super::FloatSize::F64)
                        ) | (
                            Type::Float(super::FloatSize::F64),
                            Type::Float(super::FloatSize::F32)
                        )
                    ) {
                        // `f32` widens to `f64` (design.md § Mixed-width
                        // operands; B-2026-11-03-12).
                        result = Type::Float(super::FloatSize::F64);
                    } else if matches!(left_ty, Type::Float(_))
                        && matches!(right_ty, Type::Float(_))
                        && left_ty != right_ty
                    {
                        // B-2026-08-14-13 — the FLOAT sibling of the
                        // mixed-integer rejection above. Two floats of
                        // different widths used to fall through to the
                        // `types_compatible` arm below, which answers `true`
                        // for any float pair, and the result took `left_ty` —
                        // so `a * b` was `f32` and `b * a` was `f64` for the
                        // same two bindings, and on the `f64` spelling the
                        // interpreter kept the double while the binary rounded
                        // to f32. An operand's POSITION decided the precision,
                        // and then the two backends disagreed about what that
                        // precision was.
                        //
                        // design.md settles the direction in two places: the
                        // literal-promotion rule exists to buy `arr + 1`
                        // "without opening the door to implicit widening
                        // between typed variables … There is no 'numerics
                        // dialect' where typed variables silently widen", and
                        // the mixed-precision section spells the ML pattern
                        // (store `bf16`, compute `f32`, store back) with an
                        // explicit `as` in BOTH directions. Literal promotion
                        // ran above, so a surviving mismatch is between two
                        // concrete typed expressions — which is exactly the
                        // case both passages name.
                        //
                        // Arithmetic only, matching the integer rule. A
                        // COMPARISON has no result width for operand order to
                        // decide, so mixing widths there is well-defined
                        // (the narrower widens losslessly) and stays legal —
                        // as it does for integers.
                        let (wide, narrow) =
                            if float_width_rank(&left_ty) > float_width_rank(&right_ty) {
                                (&left_ty, &right_ty)
                            } else {
                                (&right_ty, &left_ty)
                            };
                        self.type_error(
                            format!(
                                "cannot mix float types '{}' and '{}' in arithmetic — they must \
                                 match; cast explicitly with `as` (e.g. the '{}' operand as '{}' \
                                 to compute at the wider width, or the '{}' operand as '{}' to \
                                 compute at the narrower)",
                                type_display(&left_ty),
                                type_display(&right_ty),
                                type_display(narrow),
                                type_display(wide),
                                type_display(wide),
                                type_display(narrow),
                            ),
                            right.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    } else if !types_compatible(&left_ty, &right_ty) {
                        // `a - o ?? d` with `o` a wrapper: the `??` that holds
                        // this operation says what was meant (B-2026-12-04-10).
                        if matches!(op, BinOp::Mul)
                            && super::types::is_integer(&left_ty)
                            && matches!(&right_ty, Type::Named { name, .. } if name == "Vec")
                        {
                            // Count-left Python repetition `n * [value]`
                            // (B-2026-12-30-8), same guidance as `[value] * n`.
                            self.type_error(
                                "`n * [value]` is Python's list repetition, which Kāra \
                                 writes `Vec.filled(n, value)` for a single repeated \
                                 value (library/collections.md)"
                                    .to_string(),
                                right.span,
                                TypeErrorKind::InvalidBinaryOp,
                            );
                        } else if !self.nil_coalesce_operand_hit(span, &left_ty, &right_ty) {
                            self.type_error(
                                format!(
                                    "expected '{}', found '{}'{}",
                                    type_display(&left_ty),
                                    type_display(&right_ty),
                                    Self::wrapper_unwrap_hint(&left_ty, &right_ty)
                                ),
                                right.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                    self.lint_operand_casts(left, right, &left_ty, &right_ty);
                    result
                } else if self.distinct_type_has_arithmetic(&left_ty) {
                    // Arithmetic on a distinct type: both operands must be the same type.
                    if left_ty != right_ty {
                        self.type_error(
                            format!(
                                "arithmetic on distinct type '{}' requires both operands to have \
                                 the same type, found '{}'",
                                type_display(&left_ty),
                                type_display(&right_ty)
                            ),
                            right.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                    left_ty
                } else if self.type_param_has_numeric_bound(&left_ty) {
                    // Arithmetic on a `T: Numeric` generic parameter — the bound
                    // guarantees `T` is a primitive numeric type. Both operands
                    // must be the same parameter (no mixed-`T` arithmetic).
                    //
                    // `same_type_param` and not bare `!=`: the two spellings of
                    // one parameter are structurally unequal (B-2026-09-02-18).
                    if left_ty != right_ty && !self.same_type_param(&left_ty, &right_ty) {
                        self.type_error(
                            format!(
                                "arithmetic on a 'Numeric' type parameter requires both operands \
                                 to have the same type, found '{}' and '{}'",
                                type_display(&left_ty),
                                type_display(&right_ty)
                            ),
                            right.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                    left_ty
                } else if Self::arithmetic_operator_trait(op)
                    .is_some_and(|tr| self.type_param_has_trait_bound(&left_ty, tr))
                {
                    let tr = Self::arithmetic_operator_trait(op).unwrap_or("");
                    self.bounded_param_binary(tr, "arithmetic", &left_ty, &right_ty, right)
                } else if let Some((rhs, output, bare)) = Self::arithmetic_operator_trait(op)
                    .and_then(|tr| self.projection_operator_types(&left_ty, tr))
                {
                    // An operand of a projection a where clause bounds by the
                    // operator trait (`where I.Item: Add[Output = I.Item]`,
                    // design.md §9's own `total`): the bound's impl, as for a
                    // bounded parameter above (B-2026-11-13-48).
                    let tr = Self::arithmetic_operator_trait(op).unwrap_or("");
                    // `check_assignable` takes a projection on either side
                    // for anything, so one must be the same projection.
                    let rigid = matches!(rhs, Type::AssocProjection { .. })
                        || matches!(right_ty, Type::AssocProjection { .. });
                    if rigid && type_display(&rhs) != type_display(&right_ty) {
                        self.type_error(
                            format!(
                                "expected '{}', found '{}': the bound `{tr}` on '{}' names \
                                 the right-hand type",
                                type_display(&rhs),
                                type_display(&right_ty),
                                type_display(&left_ty)
                            ),
                            right.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return Type::Error;
                    }
                    if rhs != right_ty && !self.check_assignable(&rhs, &right_ty, right.span) {
                        return Type::Error;
                    }
                    match output {
                        Some(output) => output,
                        None => {
                            let shown = type_display(&left_ty);
                            let fix = bare.map(|at| FixIt {
                                span: Span {
                                    offset: at.offset + at.length,
                                    length: 0,
                                    ..at
                                },
                                replacement: format!("[Output = {shown}]"),
                            });
                            self.type_error_maybe_fix_it(
                                format!(
                                    "'{shown}' has an operator here only through its bound's \
                                     `Output` (design.md § Operator traits), which the bound does \
                                     not name: write `{tr}[Output = {shown}]` in the where clause"
                                ),
                                left.span,
                                TypeErrorKind::TypeMismatch,
                                fix,
                            );
                            Type::Error
                        }
                    }
                } else if let Some((param, fix)) = self.unfixed_operator_output(&left_ty, None) {
                    // `a + b + c` under `T: Add`: the first sum is a
                    // `T.Output`, which nothing says is a `T` again.
                    let say = Self::output_fix_hint(&param, fix.as_ref());
                    self.type_error_maybe_fix_it(
                        format!(
                            "'{}' has no operator here: it is the `Output` of an operator \
                             on '{param}', which the bound does not fix (design.md § \
                             Operator traits). A body that operates on the result again \
                             says it is '{param}': {say}",
                            type_display(&left_ty),
                        ),
                        left.span,
                        TypeErrorKind::TypeMismatch,
                        fix,
                    );
                    Type::Error
                } else {
                    let message = self.arithmetic_rejection_message(op, &left_ty, &right_ty);
                    // `s + t` with `s` a `String` is refused for its right
                    // operand, so the caret goes there (B-2026-11-26-84).
                    let blame = if matches!(op, BinOp::Add) && is_string_concat_operand(&left_ty) {
                        right.span
                    } else {
                        left.span
                    };
                    // Python's `"ab" * 3` is Kāra's `"ab".repeat(3)`
                    // (B-2026-11-22-36).
                    let text_left = is_string_concat_operand(&left_ty)
                        || matches!(&left_ty, Type::Named { name, args } if name == "StringSlice" && args.is_empty())
                        || matches!(&left_ty, Type::Ref(t) if matches!(t.as_ref(), Type::Named { name, .. } if name == "StringSlice"));
                    if matches!(op, BinOp::Mul) && text_left && super::types::is_integer(&right_ty)
                    {
                        let plain = |e: &Expr| {
                            matches!(
                                e.kind,
                                ExprKind::Identifier(_)
                                    | ExprKind::StringLit(_)
                                    | ExprKind::FieldAccess { .. }
                                    | ExprKind::Index { .. }
                                    | ExprKind::Call { .. }
                                    | ExprKind::MethodCall { .. }
                                    | ExprKind::Integer(..)
                            )
                        };
                        let l = crate::formatter::render_expr_one_line(left);
                        let l = if plain(left) { l } else { format!("({l})") };
                        let r = crate::formatter::render_expr_one_line(right);
                        let end = right.span.offset + right.span.length;
                        // A `MethodCall`'s span ends at its receiver: only
                        // operands whose text the spans cover take the edit.
                        let left_ends = left.span.offset + left.span.length <= right.span.offset
                            && !matches!(left.kind, ExprKind::MethodCall { .. });
                        let right_whole = !matches!(right.kind, ExprKind::MethodCall { .. });
                        // Compound assignment checks the implied binary
                        // operation, but replacing the whole statement by
                        // the repeat call discards its result (B-2026-12-25-1).
                        // Only duplicate an exact, simple binding, not an
                        // indexed/field place with potentially effectful
                        // evaluation, or a borrow whose assignment may differ.
                        let compound =
                            !left.id.is_dummy() && self.compound_assign_target == Some(left.id);
                        let simple_left = matches!(&left.kind, ExprKind::Identifier(name)
                            if left.span.length == name.len() && left_ty == Type::Str)
                            && self.written_start(left) == left.span.offset;
                        let simple_right = (matches!(&right.kind, ExprKind::Integer(..))
                            || matches!(&right.kind, ExprKind::Identifier(name)
                                if right.span.length == name.len()))
                            && self.written_start(right) == right.span.offset
                            && right.span.length == r.len()
                            && right_ty == Type::Int(IntSize::I64);
                        let message = if compound {
                            "`s *= n` is Python's in-place string repetition: Kāra writes \
                             `s = s.repeat(n)`; for a complex target, evaluate the place only once \
                             (library/strings.md)"
                        } else {
                            "`s * n` is Python's string repetition: Kāra repeats \
                             text with `s.repeat(n)` (library/strings.md)"
                        }
                        .to_string();
                        if left_ends && right_whole && (!compound || simple_left && simple_right) {
                            self.type_error_with_fix_it(
                                message,
                                left.span,
                                TypeErrorKind::InvalidBinaryOp,
                                super::FixIt {
                                    span: Span {
                                        length: end.saturating_sub(left.span.offset),
                                        ..left.span
                                    },
                                    replacement: if compound {
                                        format!("{l} = {l}.repeat({r})")
                                    } else {
                                        format!("{l}.repeat({r})")
                                    },
                                },
                            );
                        } else {
                            self.type_error(message, left.span, TypeErrorKind::InvalidBinaryOp);
                        }
                        return Type::Error;
                    }
                    if let Some(fix) = self.str_concat_left_fix(op, left, &left_ty, &right_ty) {
                        // `Str + s`: the view is on the left (B-2026-11-03-11).
                        self.type_error_with_fix_it(
                            format!(
                                "'+' on '{}' needs an owned 'String' on its left: a `Str` \
                                 is a view and `+` appends to an owned `String` (design.md \
                                 § Operator traits). Take an owned copy with `.to_string()`",
                                type_display(&left_ty)
                            ),
                            left.span,
                            TypeErrorKind::InvalidBinaryOp,
                            fix,
                        );
                        return Type::Error;
                    }
                    if let Some(edits) =
                        self.str_concat_ref_operand_fix(op, &left_ty, right, &right_ty)
                    {
                        // `s + ref w[i..]`, what `karac fix` writes for
                        // Rust's `s + &w[i..]`: the borrow goes and the view
                        // becomes an owned copy.
                        self.error_fix_diffs
                            .insert(SpanKey::from_span(&blame), edits);
                        let rust = match &right.kind {
                            ExprKind::Unary {
                                op: UnaryOp::Deref, ..
                            } => "so `s + *t` is `s + t.to_string()`",
                            _ => "so Rust's `s + &t` is `s + t.to_string()`",
                        };
                        self.type_error(
                            format!(
                                "{message}: a `Str` is a view and `+` appends an owned \
                                 `String`, {rust} (design.md § Operator traits)"
                            ),
                            blame,
                            TypeErrorKind::InvalidBinaryOp,
                        );
                        return Type::Error;
                    }
                    match self.str_concat_operand_fix(op, &left_ty, right, &right_ty) {
                        Some(fix) => self.type_error_with_fix_it(
                            format!(
                                "{message}: a `Str` is a view and `+` appends an owned \
                                 `String` (design.md § Operator traits). Take an owned copy \
                                 with `.to_string()`"
                            ),
                            blame,
                            TypeErrorKind::InvalidBinaryOp,
                            fix,
                        ),
                        None => self.type_error(message, blame, TypeErrorKind::InvalidBinaryOp),
                    }
                    Type::Error
                }
            }
            BinOp::Eq | BinOp::NotEq => {
                // A literal inside a constructor (`m.get(1) == Some(5)`) is
                // compared at its type now: the comparison reads the item
                // types, and an open variable would match a `ref` item
                // (B-2026-11-08-44).
                let left_ty = self.settle_nested_literals(&left_ty);
                let right_ty = self.settle_nested_literals(&right_ty);
                // Two values of one constructor, one still open
                // (`before == Some(c)` with `before: Option[?T]` a `fold`
                // accumulator's part), are one type: the comparison solves
                // it, as Rust's does (kata 2038).
                let (left_ty, right_ty) = self.unify_open_compare_operands(left_ty, right_ty);
                let (left_ty, right_ty) =
                    self.solve_open_compare_constructors((left, left_ty), (right, right_ty));
                // Comparison auto-derefs reference operands so a value can be
                // compared against a borrow of the same type (`String ==
                // ref String`); the comparison only reads through the borrow.
                let cmp_left = strip_refs_for_compare(&left_ty);
                let cmp_right = strip_refs_for_compare(&right_ty);
                if types_compatible(cmp_left, cmp_right) {
                    let (l, r) = (cmp_left.clone(), cmp_right.clone());
                    self.lint_compare_casts(left, right, &l, &r);
                }
                // `a == b` and `a != b` on a program type run its `eq`
                // (design.md § Operator traits), which the effect pass
                // charges (B-2026-11-23-10).
                if let Type::Named { name, .. } | Type::Shared(name) = cmp_left {
                    if self.env.structs.contains_key(name) || self.env.enums.contains_key(name) {
                        let callee = format!("{name}.eq");
                        self.record_operator_callee(span, callee);
                    }
                }
                // `meters == 3` under `impl PartialEq[i64] for Meters`
                // (B-2026-11-06-25).
                if let Type::Named { name, .. } | Type::Shared(name) = cmp_left {
                    if !types_compatible(cmp_left, cmp_right)
                        && self.env.cross_partial_eq_impl(name, cmp_right)
                    {
                        return Type::Bool;
                    }
                }
                if !types_compatible(cmp_left, cmp_right)
                    && !self.core_text_compare(cmp_left, cmp_right)
                    && !self.seq_compare(cmp_left, cmp_right)
                {
                    self.report_compare_mismatch((left, &left_ty), (right, &right_ty), *span);
                } else if self.reject_mixed_signedness_compare(
                    (left, cmp_left),
                    (right, cmp_right),
                    span,
                ) {
                } else if let Some(p) =
                    self.param_lacking_bound(cmp_left, &["PartialEq", "Numeric"])
                {
                    let what = if matches!(op, BinOp::Eq) {
                        "`==`"
                    } else {
                        "`!=`"
                    };
                    self.report_param_lacks_bound(&p, "PartialEq", what, *span);
                } else if !self.type_supports_partial_eq(cmp_left) {
                    // B-2026-08-25-30 — name the PARTIAL trait: the
                    // desugaring runs through `PartialEq` (the guard
                    // right above is `type_supports_partial_eq`), and
                    // `#[derive(PartialEq)]` ALONE compiles. Prescribing
                    // `Eq` was not merely imprecise — for a type with an
                    // `f32`/`f64` field it named a derive the language
                    // deliberately does not offer on floats (`NaN != NaN`
                    // breaks reflexivity), sending that reader to a dead
                    // end. design.md: the `Eq` marker "is never named by
                    // the desugaring".
                    // A derived generic type at an argument that lacks the
                    // trait names the unmet bound, not the derive it already
                    // has (B-2026-11-13-45).
                    let unmet_arg = match cmp_left {
                        Type::Named { name, args } if !args.is_empty() => {
                            let derived = |d: &std::collections::HashSet<String>| {
                                d.contains("PartialEq") || d.contains("Eq")
                            };
                            let has = self
                                .env
                                .structs
                                .get(name)
                                .map(|i| derived(&i.derived_traits))
                                .or_else(|| {
                                    self.env.enums.get(name).map(|i| derived(&i.derived_traits))
                                })
                                .unwrap_or(false);
                            has.then(|| {
                                args.iter()
                                    .find(|a| !self.type_supports_partial_eq(a))
                                    .cloned()
                            })
                            .flatten()
                        }
                        _ => None,
                    };
                    match self.comparison_impl_written_but_undispatched(cmp_left, true) {
                        Some(msg) => self.type_error(msg, *span, TypeErrorKind::InvalidBinaryOp),
                        None if unmet_arg.is_some() => {
                            let msg = format!(
                                "type '{}' does not implement PartialEq: its \
                                 #[derive(PartialEq)] holds only where '{}' implements PartialEq",
                                type_display(cmp_left),
                                type_display(unmet_arg.as_ref().unwrap_or(cmp_left))
                            );
                            // The derive on the argument the message names,
                            // where the program declares it and it compiles
                            // as written (B-2026-11-18-77).
                            let fix = unmet_arg
                                .as_ref()
                                .filter(|a| self.program_declares(a))
                                .and_then(|a| self.partial_eq_derive_fix(a));
                            match fix {
                                Some(fix) => self.type_error_with_fix_it(
                                    format!(
                                        "{msg}; add #[derive(PartialEq)] to '{}'",
                                        type_display(unmet_arg.as_ref().unwrap_or(cmp_left))
                                    ),
                                    *span,
                                    TypeErrorKind::InvalidBinaryOp,
                                    fix,
                                ),
                                None => self.type_error(msg, *span, TypeErrorKind::InvalidBinaryOp),
                            }
                        }
                        None if self.secret_withheld_hint(cmp_left, "PartialEq").is_some() => {
                            let hint = self
                                .secret_withheld_hint(cmp_left, "PartialEq")
                                .unwrap_or_default();
                            let msg = format!(
                                "type '{}' does not implement PartialEq, so == and != do not \
                                 apply to it: {hint}",
                                type_display(cmp_left)
                            );
                            self.type_error(msg, *span, TypeErrorKind::InvalidBinaryOp);
                            // `a == b` is `a.ct_eq(b)`, constant-time; `ct_eq` is
                            // on `Secret[String]` for now (B-2026-11-18-56).
                            let string_secret = matches!(
                                cmp_left,
                                Type::Named { args, .. }
                                    if matches!(args.as_slice(), [Type::Str])
                                        || matches!(args.as_slice(), [Type::Named { name, .. }] if name == "String")
                            );
                            let gap = right
                                .span
                                .offset
                                .checked_sub(left.span.offset + left.span.length);
                            if let (true, Some(gap)) =
                                (string_secret && types_compatible(cmp_left, cmp_right), gap)
                            {
                                let mut edits = Vec::new();
                                if matches!(op, BinOp::NotEq) {
                                    edits.push(crate::resolver::TextEdit {
                                        offset: left.span.offset,
                                        length: 0,
                                        replacement: "not ".to_string(),
                                    });
                                }
                                edits.push(crate::resolver::TextEdit {
                                    offset: left.span.offset + left.span.length,
                                    length: gap,
                                    replacement: ".ct_eq(".to_string(),
                                });
                                edits.push(crate::resolver::TextEdit {
                                    offset: right.span.offset + right.span.length,
                                    length: 0,
                                    replacement: ")".to_string(),
                                });
                                self.error_fix_diffs.insert(SpanKey::from_span(span), edits);
                            }
                        }
                        None if !self.program_declares(cmp_left) => {
                            // A library or built-in type takes no derive
                            // from the program (B-2026-11-08-82).
                            let msg = format!(
                                "type '{}' does not implement PartialEq, so == and != \
                                 do not apply to it",
                                type_display(cmp_left)
                            );
                            self.type_error(msg, *span, TypeErrorKind::InvalidBinaryOp)
                        }
                        // A `shared` handle (`a === b`, JavaScript's identity
                        // test, mends to `a == b`): identity and structure
                        // are both readings, and the source does not say
                        // which, so the refusal names both and applies
                        // neither (design.md § Shared types, B-2026-11-24-38).
                        None if self.is_shared_handle(cmp_left) => {
                            let side = |e: &Expr| {
                                let text = crate::formatter::render_expr_one_line(e);
                                match e.kind {
                                    ExprKind::Identifier(_)
                                    | ExprKind::FieldAccess { .. }
                                    | ExprKind::TupleIndex { .. }
                                    | ExprKind::MethodCall { .. }
                                    | ExprKind::Call { .. }
                                    | ExprKind::Index { .. } => text,
                                    _ => format!("({text})"),
                                }
                            };
                            let (l, r) =
                                (side(left), crate::formatter::render_expr_one_line(right));
                            let not = if matches!(op, BinOp::NotEq) {
                                "not "
                            } else {
                                ""
                            };
                            let shown = type_display(cmp_left);
                            let msg = format!(
                                "type '{shown}' is a `shared` handle with no `==` or `!=` \
                                 (design.md § Shared types): `{not}{l}.ref_eq({r})` asks whether \
                                 the two are one value, and `#[derive(PartialEq)]` on '{shown}' \
                                 compares their fields; the source does not say which is meant, \
                                 so write the one you mean"
                            );
                            self.type_error(msg, *span, TypeErrorKind::InvalidBinaryOp)
                        }
                        None => {
                            let msg = format!(
                                "type '{}' does not implement PartialEq; add \
                                 #[derive(PartialEq)] to use == or !=",
                                type_display(cmp_left)
                            );
                            // The derive the message names, as an edit `karac
                            // fix` applies, where it compiles as written
                            // (B-2026-11-03-10).
                            match self.partial_eq_derive_fix(cmp_left) {
                                Some(fix) => self.type_error_with_fix_it(
                                    msg,
                                    *span,
                                    TypeErrorKind::InvalidBinaryOp,
                                    fix,
                                ),
                                None => self.type_error(msg, *span, TypeErrorKind::InvalidBinaryOp),
                            }
                        }
                    }
                }
                Type::Bool
            }
            BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq => {
                // See `Eq` arm: a literal inside a constructor settles first.
                let left_ty = self.settle_nested_literals(&left_ty);
                let right_ty = self.settle_nested_literals(&right_ty);
                // See `Eq` arm: one open operand is solved by the other.
                let (left_ty, right_ty) = self.unify_open_compare_operands(left_ty, right_ty);
                let (left_ty, right_ty) =
                    self.solve_open_compare_constructors((left, left_ty), (right, right_ty));
                // See `Eq` arm: reference operands auto-deref for comparison.
                let cmp_left = strip_refs_for_compare(&left_ty);
                let cmp_right = strip_refs_for_compare(&right_ty);
                if types_compatible(cmp_left, cmp_right) {
                    let (l, r) = (cmp_left.clone(), cmp_right.clone());
                    self.lint_compare_casts(left, right, &l, &r);
                }
                if !types_compatible(cmp_left, cmp_right)
                    && !self.core_text_compare(cmp_left, cmp_right)
                {
                    self.report_compare_mismatch((left, &left_ty), (right, &right_ty), *span);
                } else if self.reject_mixed_signedness_compare(
                    (left, cmp_left),
                    (right, cmp_right),
                    span,
                ) {
                } else if let Some(p) =
                    self.param_lacking_bound(cmp_left, &["PartialOrd", "Numeric"])
                {
                    let what = match op {
                        BinOp::Lt => "`<`",
                        BinOp::LtEq => "`<=`",
                        BinOp::Gt => "`>`",
                        _ => "`>=`",
                    };
                    self.report_param_lacks_bound(&p, "PartialOrd", what, *span);
                } else if matches!(cmp_left, Type::Named { name, .. } if self.env.distinct_types.contains_key(name))
                    && !self.type_supports_partial_ord(cmp_left)
                    && !self.ordering_operator_dispatches(cmp_left)
                {
                    // Distinct types are opaque — ordering comparisons require
                    // an explicit `#[derive(Ord)]` (design.md § Distinct Types:
                    // "no comparison unless opted in"). Other named types keep
                    // their pre-existing comparison behavior.
                    self.report_partial_ord_missing(cmp_left, *span);
                } else if matches!(cmp_left, Type::Shared(name)
                        if self.env.structs.contains_key(name) || self.env.enums.contains_key(name))
                    && !self.ordering_operator_dispatches(cmp_left)
                {
                    // A `shared struct` / `shared enum` (B-2026-08-26-25). It was
                    // absent from BOTH branches of this gate — they match
                    // `Type::Named` and a shared type presents as
                    // `Type::Shared` — so `a < b` on one was admitted
                    // unconditionally, with NO derive and NO impl, and then
                    // failed on both backends: "operator 'Lt' is not defined for
                    // operands of type 'SharedStruct'" and "Binary op Lt: left
                    // operand has non-comparable type PointerType".
                    //
                    // Note this arm does NOT consult `type_supports_partial_ord`,
                    // which the sibling branch below does. That predicate accepts
                    // a `#[derive(Ord)]`, and a derived ordering on a shared type
                    // has no lowering on either backend — measured: the derive
                    // alone fails identically to no derive at all. Accepting on
                    // that basis would keep the divergence this arm exists to
                    // remove, so a shared operand needs a real comparator, which
                    // is exactly what `ordering_operator_dispatches` tests.
                    self.type_error(
                        format!(
                            "ordering operators on the shared type '{}' need a \
                             hand-written comparator; `#[derive(PartialOrd)]` does \
                             not order a shared type — add `impl PartialOrd for {} \
                             {{ fn partial_cmp(ref self, other: ref {}) -> \
                             Option[Ordering] {{ ... }} }}`",
                            type_display(cmp_left),
                            type_display(cmp_left),
                            type_display(cmp_left),
                        ),
                        *span,
                        TypeErrorKind::InvalidBinaryOp,
                    );
                } else if matches!(cmp_left, Type::Named { name, .. }
                        if self.env.structs.contains_key(name) || self.env.enums.contains_key(name))
                    && !self.type_supports_partial_ord(cmp_left)
                    && !self.ordering_operator_dispatches(cmp_left)
                {
                    // A user struct / enum orders with `<`, `<=`, `>`, `>=` only
                    // when it opts in via `#[derive(Ord)]` / `#[derive(PartialOrd)]`
                    // (or a user `impl`). Pre-fix these operators were silently
                    // admitted on ANY struct/enum (returning `Type::Bool`), then
                    // the interpreter / codegen had no lowering, so the program
                    // errored at run/build with a misleading "not defined"
                    // message. Now the derive requirement is a clean type error
                    // and derived types lower through the `karac_cmp`/`value_compare`
                    // declaration-order comparator (B-2026-07-03-7).
                    self.report_partial_ord_missing(cmp_left, *span);
                }
                Type::Bool
            }
            BinOp::And | BinOp::Or => {
                // `x || d` on an `Option`: JavaScript's default. Kāra's is
                // `x ?? d`, which differs where JavaScript's payload is
                // falsy (`0`, `""`), so it is told (B-2026-11-24-8).
                let optional = matches!(&left_ty, Type::Named { name, .. } if name == "Option" || name == "Result");
                if matches!(op, BinOp::Or) && optional && right_ty != Type::Bool {
                    self.type_error(
                        format!(
                            "logical operator requires 'bool', found '{}': `x || d` is \
                             JavaScript's default for an absent value, and Kāra's is `x ?? d`, \
                             which keeps a present `0` or `\"\"` where JavaScript's `||` would \
                             not",
                            type_display(&left_ty)
                        ),
                        left.span,
                        TypeErrorKind::InvalidBinaryOp,
                    );
                    return Type::Error;
                }
                if left_ty != Type::Bool {
                    self.type_error(
                        format!(
                            "logical operator requires 'bool', found '{}'",
                            type_display(&left_ty)
                        ),
                        left.span,
                        TypeErrorKind::InvalidBinaryOp,
                    );
                }
                if right_ty != Type::Bool {
                    self.type_error(
                        format!(
                            "logical operator requires 'bool', found '{}'",
                            type_display(&right_ty)
                        ),
                        right.span,
                        TypeErrorKind::InvalidBinaryOp,
                    );
                }
                Type::Bool
            }
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                if let Some((tr, _)) = Self::user_operator_trait(op)
                    .filter(|(tr, _)| self.type_param_has_trait_bound(&left_ty, tr))
                {
                    return self.bounded_param_binary(
                        tr,
                        "a bitwise operator",
                        &left_ty,
                        &right_ty,
                        right,
                    );
                }
                if !is_integer(&left_ty) {
                    // A type parameter has the operator through its trait's
                    // bound (B-2026-11-19-125), so say which bound.
                    let bound = self
                        .type_param_name(&left_ty)
                        .and(Self::user_operator_trait(op))
                        .map(|(tr, _)| {
                            format!(
                                "; a type parameter has it through the bound `{tr}` \
                                 (design.md § Operator traits)"
                            )
                        })
                        .unwrap_or_default();
                    // Python's set operators (B-2026-12-25-13).
                    let set_op = match (&left_ty, op) {
                        (Type::Named { name, .. }, BinOp::BitAnd)
                            if name == "Set" || name == "SortedSet" =>
                        {
                            "; a set intersection is `a.intersection(b)` \
                             (library/collections.md)"
                        }
                        (Type::Named { name, .. }, BinOp::BitOr)
                            if name == "Set" || name == "SortedSet" =>
                        {
                            "; a set union is `a.union(b)` (library/collections.md)"
                        }
                        _ => "",
                    };
                    self.type_error(
                        format!(
                            "bitwise operator requires integer type, found '{}'{bound}{set_op}",
                            type_display(&left_ty)
                        ),
                        left.span,
                        TypeErrorKind::InvalidBinaryOp,
                    );
                    return Type::Error;
                }
                // B-2026-10-15-53: `& | ^` take two operands of ONE integer
                // type, as the arithmetic operators do; any literal operand
                // was promoted to its peer above. `types_compatible` admits
                // any two integer types, so `u128 & i64` passed here and
                // the MIR validator refused the program at run.
                let mixed = matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
                    && matches!(left_ty, Type::Int(_) | Type::UInt(_))
                    && matches!(right_ty, Type::Int(_) | Type::UInt(_))
                    && left_ty != right_ty;
                // design.md § Mixed-width operands covers `& | ^`: the
                // narrower operand widens when that is lossless
                // (B-2026-11-03-12).
                if matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor) {
                    self.lint_operand_casts(left, right, &left_ty, &right_ty);
                }
                // A constant shift amount outside the left type's width is
                // the compile-time error constant overflow is, not the
                // run-time trap (B-2026-11-16-323). An unsuffixed literal
                // tree on its way to another integer type is judged at that
                // type, by `promote_int_literal_operator_tree`.
                if matches!(op, BinOp::Shl | BinOp::Shr)
                    && !(self.promoting_literal_tree && Self::is_int_literal_operator_tree(left))
                {
                    // A literal's type is settled when its body ends.
                    if let (Type::TypeVar(v), Some(n)) = (
                        self.resolved_now(strip_refs_for_compare(&left_ty)),
                        Self::const_shift_amount(right),
                    ) {
                        self.pending_const_shifts.push((v, n, *span));
                    } else if !self.check_const_shift_amount(right, &left_ty, span) {
                        return Type::Error;
                    }
                }
                if mixed && int_cast_preserves_all_values(&left_ty, &right_ty) {
                    return right_ty;
                }
                if mixed && int_cast_preserves_all_values(&right_ty, &left_ty) {
                    return left_ty;
                }
                if mixed {
                    // `x ^ grid[i][j] as usize` with `x` an `i64` (kata
                    // 3393): Rust's `usize` index habit, which the
                    // arithmetic arm already repairs (B-2026-10-25-10).
                    let i64_ty = Type::Int(IntSize::I64);
                    let drop_cast = if strip_refs_for_compare(&left_ty) == &i64_ty {
                        self.usize_cast_of_an_i64(right)
                    } else if strip_refs_for_compare(&right_ty) == &i64_ty {
                        self.usize_cast_of_an_i64(left)
                    } else {
                        None
                    };
                    match drop_cast {
                        Some(fix) => self.type_error_with_fix_it(
                            format!(
                                "cannot mix integer types '{}' and '{}' in a bitwise \
                                 operation — sizes, lengths and indices are `i64` in Kāra \
                                 (`usize` is for FFI), so {}",
                                type_display(&left_ty),
                                type_display(&right_ty),
                                usize_cast_remedy(&fix)
                            ),
                            right.span,
                            TypeErrorKind::TypeMismatch,
                            fix,
                        ),
                        None => self.type_error(
                            format!(
                                "cannot mix integer types '{}' and '{}' in a bitwise operation \
                                 — neither type can represent every value of the other; cast one \
                                 operand explicitly with `as`",
                                type_display(&left_ty),
                                type_display(&right_ty)
                            ),
                            right.span,
                            TypeErrorKind::TypeMismatch,
                        ),
                    }
                } else if !types_compatible(&left_ty, &right_ty) {
                    self.type_error(
                        format!(
                            "expected '{}', found '{}'",
                            type_display(&left_ty),
                            type_display(&right_ty)
                        ),
                        right.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                left_ty
            }
            BinOp::Range | BinOp::RangeInclusive => {
                if !types_compatible(&left_ty, &right_ty) {
                    self.type_error(
                        "range bounds must have same type".to_string(),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                Type::Named {
                    name: "Range".to_string(),
                    args: vec![left_ty],
                }
            }
        }
    }

    /// `lossless_cast` on an operator operand (design.md § `as` casts,
    /// § Mixed-width operands; B-2026-11-03-12): `u as i64 + w` with `w:
    /// i64` widens `u` implicitly. Only when the other operand is not a cast
    /// itself: in `(a as i64) * (b as i64)` deleting both would multiply in
    /// the narrow type.
    /// `false`, with the error, when `amount` is a constant shift amount
    /// that is negative or at least `ty`'s width (design.md § Division,
    /// remainder and shifts: such a shift traps, so a constant one is known
    /// to; B-2026-11-16-323). A pointer-width type is judged at its widest.
    pub(super) fn check_const_shift_amount(
        &mut self,
        amount: &Expr,
        ty: &Type,
        span: &Span,
    ) -> bool {
        match Self::const_shift_amount(amount) {
            Some(value) => self.check_shift_amount_value(value, ty, span),
            None => true,
        }
    }

    /// The value of a shift amount written as a constant: a literal of any
    /// suffix, its negation, or a shift-free unsuffixed literal tree.
    pub(super) fn const_shift_amount(amount: &Expr) -> Option<i128> {
        match &amount.kind {
            ExprKind::Integer(n, _) => Some(*n),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => match &operand.kind {
                ExprKind::Integer(n, _) => n.checked_neg(),
                _ => None,
            },
            _ => Self::int_literal_operator_tree_value(amount),
        }
    }

    /// [`Self::check_const_shift_amount`] once the amount is known.
    pub(super) fn check_shift_amount_value(&mut self, value: i128, ty: &Type, span: &Span) -> bool {
        let Some((_, width)) = int_width_range(ty) else {
            return true;
        };
        if (0..i128::from(width)).contains(&value) {
            return true;
        }
        self.type_error(
            format!(
                "this shift amount is {value}, which is out of range for '{}': a shift \
                 amount must be at least 0 and less than the type's width, {width}, or the \
                 shift traps; `wrapping_shl` / `wrapping_shr` mask the amount",
                type_display(ty)
            ),
            *span,
            TypeErrorKind::TypeMismatch,
        );
        false
    }

    fn lint_operand_casts(&mut self, left: &Expr, right: &Expr, left_ty: &Type, right_ty: &Type) {
        self.lint_operand_casts_in(left, right, left_ty, right_ty, false);
    }

    /// `lint_operand_casts` for a comparison (kata 2126: `m < a as i64`
    /// with `m: i64`, `a: i32`). A comparison refuses mixed signedness
    /// outright, so there only a cast within one signedness, or `f32` to
    /// `f64`, is one the operator would make itself.
    fn lint_compare_casts(&mut self, left: &Expr, right: &Expr, left_ty: &Type, right_ty: &Type) {
        self.lint_operand_casts_in(left, right, left_ty, right_ty, true);
    }

    fn lint_operand_casts_in(
        &mut self,
        left: &Expr,
        right: &Expr,
        left_ty: &Type,
        right_ty: &Type,
        compare: bool,
    ) {
        for (side, other, other_ty) in [(left, right, right_ty), (right, left, left_ty)] {
            let ExprKind::Cast { expr: inner, ty } = &side.kind else {
                continue;
            };
            // The other operand must fix its own type: an unsuffixed literal
            // there took the cast's type, so dropping the cast would retype
            // it and run the operation in the narrower type
            // (`old as i64 - 97` is not `old - 97`).
            if matches!(other.kind, ExprKind::Cast { .. }) || !operand_fixes_own_type(other) {
                continue;
            }
            let Some((from, to)) = self.operand_casts.get(&side.id).cloned() else {
                continue;
            };
            // `total += x as i64` with `x` the `ref i32` that `v.iter()`
            // yields: the cast reads through the reference, and the
            // operation does too, as `lint_unneeded_cast` peels it
            // (B-2026-11-25-19).
            let from = match resolve_type_var_top(&from, &self.env.substitutions) {
                Type::Ref(inner) => *inner,
                t => t,
            };
            if &to != other_ty {
                continue;
            }
            // An open literal operand (`base as i128` over `let base = 10`)
            // is judged once the body's literals have their types
            // (B-2026-11-26-1).
            if self.unbound_literal_var(&from).is_some() {
                self.open_number_casts.push((
                    side.clone(),
                    from,
                    to,
                    Some(other_ty.clone()),
                    super::OpenCastSite::Operand { compare },
                ));
                continue;
            }
            self.lint_operand_cast_widening(side, inner, ty, &from, &to, other_ty, compare);
        }
    }

    /// `lossless_cast` on a cast an operator's other operand widens to
    /// anyway (`lint_operand_casts_in`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lint_operand_cast_widening(
        &mut self,
        side: &Expr,
        inner: &Expr,
        ty: &TypeExpr,
        from: &Type,
        to: &Type,
        other_ty: &Type,
        compare: bool,
    ) {
        if compare
            && matches!(
                (from, to),
                (Type::Int(_), Type::UInt(_)) | (Type::UInt(_), Type::Int(_))
            )
        {
            return;
        }
        let widens_here = int_cast_preserves_all_values(from, to)
            || matches!(
                (from, to),
                (
                    Type::Float(super::FloatSize::F32),
                    Type::Float(super::FloatSize::F64)
                )
            );
        if widens_here {
            self.lint_unneeded_cast(side, inner, ty, from, to, Some(other_ty));
        }
    }

    /// B-2026-07-30-13 — the trailing hint on an arithmetic type mismatch whose
    /// wrong operand is an `Option`/`Result` WRAPPING a compatible payload, i.e.
    /// a forgotten `.unwrap()`. Empty for every other mismatch.
    ///
    /// `q.pop_front()` / `v.pop()` / `m.get(k)` all yield `Option[T]`, so
    /// `s = s + q.pop_front()` is the first thing most people write and the
    /// error lands on the arithmetic, several steps from the cause. Naming the
    /// wrapper and the payload turns "expected 'i64', found 'Option[i64]'" into
    /// something that says what to do about it.
    ///
    /// The canonical assignment / argument mismatch, `String.push`'s
    /// argument and the if/else and match branch joins take the same hint:
    /// `s.push(t.char_at(i))` and `let c: char = t.char_at(i)` are the
    /// same forgotten unwrap (B-2026-11-03-21).
    pub(super) fn wrapper_unwrap_hint(expected: &Type, found: &Type) -> String {
        let Type::Named { name, args } = found else {
            return String::new();
        };
        if !matches!(name.as_str(), "Option" | "Result") || args.is_empty() {
            return String::new();
        }
        // `v.first()` is an `Option[ref i64]`, and `.unwrap()` of it reads
        // as the `i64` a `let x: i64` wants.
        let payload = match &args[0] {
            Type::Ref(inner) if !types_compatible(expected, &args[0]) => inner.as_ref(),
            t => t,
        };
        // A `Never` payload is compatible with everything and unwraps to
        // nothing: an `Option[Never]` where an `Option[i64]` must be is an
        // invariance refusal (B-2026-11-19-67), not a forgotten unwrap.
        if matches!(payload, Type::Never) || !types_compatible(expected, payload) {
            return String::new();
        }
        format!(
            " — `{}` wraps the '{}'; unwrap it first \
             (`.unwrap()`, `.unwrap_or(<default>)`, or a `match`)",
            name,
            type_display(&args[0])
        )
    }

    /// [`Self::wrapper_unwrap_hint`] for two branches of one `if` or
    /// `match`, either of which may be the wrapped one.
    /// The message for branches with no join (design.md § Branch type
    /// joining, rule 4): `type mismatch in branches: expected <first>,
    /// found <other>`, then a note listing every branch's type, then the
    /// specific `hint` when one applies, or else the suggestion to annotate
    /// the expected type.
    pub(super) fn branch_mismatch_message(
        expected: &Type,
        found: &Type,
        branches: &[&Type],
        hint: &str,
    ) -> String {
        let listed: Vec<String> = branches
            .iter()
            .filter(|t| !matches!(t, Type::Never | Type::Error))
            .map(|t| format!("'{}'", type_display(t)))
            .collect();
        let suggestion = if hint.is_empty() {
            "; annotate the expected type (`let x: T = ...`), or make every branch that type"
        } else {
            hint
        };
        format!(
            "type mismatch in branches: expected '{}', found '{}'; note: the branches' types are {}{}",
            type_display(expected),
            type_display(found),
            listed.join(", "),
            suggestion
        )
    }

    /// design.md §8 Literals: a branch that reads a binding whose literal
    /// kept its default `i64` (`let mut weight = 0; weight += w` with `w:
    /// i32`) beside a narrower branch (`i32.MAX`) is the narrowing that a
    /// call argument is offered the binding's annotation for
    /// (B-2026-11-08-20); an `if` or `match` is offered it too (kata 1489,
    /// B-2026-12-04-50). The fix, its reason, and the type it gives the binding.
    pub(super) fn branch_literal_let_fix(
        &self,
        branches: &[(&Expr, &Type)],
    ) -> Option<(FixIt, String, Type)> {
        for (e, t) in branches {
            let mut e = *e;
            while let ExprKind::Block(b) = &e.kind {
                match b.final_expr.as_deref() {
                    Some(tail) if b.stmts.is_empty() => e = tail,
                    _ => break,
                }
            }
            let source = self.resolved_now(t);
            for (_, other) in branches {
                let target = self.resolved_now(other);
                if target == source {
                    continue;
                }
                if let Some((_, fix, why)) = self.literal_let_annotation(e, &source, &target) {
                    return Some((fix, why, target));
                }
            }
        }
        None
    }

    pub(super) fn branch_unwrap_hint(a: &Type, b: &Type) -> String {
        let hint = Self::wrapper_unwrap_hint(a, b);
        if hint.is_empty() {
            Self::wrapper_unwrap_hint(b, a)
        } else {
            hint
        }
    }

    /// `*g` with `g` a `MutexGuard[T]`: refused, with the two edits that
    /// make it `g.value` (drop the `*`, append `.value`). A guard has no
    /// `Deref`; its value is a field (design.md § No user `Deref`,
    /// B-2026-11-15-12).
    fn mutex_guard_deref_fix(&mut self, span: &Span, operand: &Expr) {
        let message = "unary '*' on a 'MutexGuard': a guard has no `Deref`, and its value \
                       is its `value` field, so `*g` is `g.value` \
                       (docs/library/concurrency.md § `Mutex[T]`)"
            .to_string();
        // Where `.value` goes: after the operand, when the operand ends
        // where a postfix can follow it.
        let Some(end) = to_string_fix(operand).map(|f| f.span.offset) else {
            self.type_error(message, *span, TypeErrorKind::InvalidUnaryOp);
            return;
        };
        self.error_fix_diffs.insert(
            SpanKey::from_span(span),
            vec![
                crate::resolver::TextEdit {
                    offset: span.offset,
                    length: operand.span.offset - span.offset,
                    replacement: String::new(),
                },
                crate::resolver::TextEdit {
                    offset: end,
                    length: 0,
                    replacement: ".value".to_string(),
                },
            ],
        );
        self.type_error(message, *span, TypeErrorKind::InvalidUnaryOp);
    }

    /// v2 core (strict commands): is `operand` a view the checker binds at
    /// its element type, so that `*operand` reads through a borrow?
    fn core_deref_of_view(&self, operand: &Expr) -> bool {
        if !self.cli_lint_overrides.strict_core {
            // The MIR pipeline binds a `Copy` part of a borrowed tuple by
            // value and reads `*w` of it as the binding (B-2026-10-12-9).
            // A part of such a binding (`*entry.0`) reads the same way
            // (B-2026-10-12-28).
            if !self.library_methods_from_source {
                return false;
            }
            let mut root = operand;
            while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
                &root.kind
            {
                root = object;
            }
            // A part of an item lent by `.iter()` reads the same way
            // (B-2026-11-20-63).
            let projected = !std::ptr::eq(root, operand);
            return matches!(&root.kind, ExprKind::Identifier(n)
                if self.local_scope.is_view(n) || (projected && self.local_scope.is_lent_item(n)));
        }
        match &operand.kind {
            ExprKind::Identifier(n) => self.local_scope.is_view(n),
            // A `ref self` / `mut ref self` receiver is a borrow too:
            // `*self * 2` in `impl Twice for i64` (B-2026-10-18-17).
            ExprKind::SelfValue => self.current_fn_ref_params.contains("self"),
            // `*p.0` on a view `p` (a `for p in m.iter()` item) reads the
            // part through the same borrow (B-2026-10-12-9).
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. } => {
                let mut root = operand;
                while let ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. } = &root.kind
                {
                    root = object;
                }
                matches!(&root.kind, ExprKind::Identifier(n) if self.local_scope.is_view(n))
            }
            _ => self.core_map_get_view(operand, true),
        }
    }

    /// `open`: whether the unary expression is where a later use may fix a
    /// literal (B-2026-11-07-3); a negated literal written into a known slot
    /// takes that slot's type on its own path, as before.
    pub(super) fn infer_unary(
        &mut self,
        op: &UnaryOp,
        operand: &Expr,
        span: &Span,
        open: bool,
    ) -> Type {
        let mut ty = if open {
            self.infer_expr_open(operand)
        } else {
            self.infer_expr(operand)
        };
        if ty == Type::Error {
            return Type::Error;
        }
        // A borrowed open literal (`p` from `[1, 2, 3].iter()`, a
        // `ref ?T` whose variable is the elements' literal) reads as its
        // value under the value operators, as a borrowed concrete scalar
        // does below: peel the borrow so the literal handling sees it.
        // Without this `~p`, `-p` and the `not p` fix all refuse the
        // `ref i64` they display (B-2026-12-05-5).
        if matches!(op, UnaryOp::Neg | UnaryOp::Not | UnaryOp::BitNot) {
            if let Type::Ref(inner) | Type::MutRef(inner) = &ty {
                if self.unbound_literal_var(inner).is_some() {
                    ty = (**inner).clone();
                }
            }
        }
        // A negated literal is still the literal's variable, and so is an
        // integer literal's complement (B-2026-11-07-3).
        if let Some((id, kind)) = self.unbound_literal_var(&ty) {
            match (op, kind) {
                (UnaryOp::Neg, _) | (UnaryOp::BitNot, super::inference::LiteralKind::Int) => {
                    return Type::TypeVar(id);
                }
                // A read through a view of an open number (`*v` of a
                // closure's `|(n, v)|` over `[("append", 2)].iter()`) is
                // that number, still open for the use that fixes it, as `v`
                // alone is (B-2026-11-18-72).
                (UnaryOp::Deref, _) if self.core_deref_of_view(operand) => {
                    return Type::TypeVar(id);
                }
                _ => {
                    ty = self.settle_literals(&ty);
                    self.record_expr_type(&operand.span, &ty);
                    self.record_node_type(operand.id, &ty);
                }
            }
        }
        if let Some(ty) = self.user_unary_operator_impl(op, &ty, span) {
            self.note_borrowed_operator_receiver(operand);
            return ty;
        }
        // A borrowed scalar reads as its value under the value operators
        // (B-2026-09-23-2), so `not flag` / `-x` / `~x` on a `ref` or
        // `mut ref` param type as they would on the bare scalar. `ref` and
        // `*` keep the borrow: they are ABOUT it.
        let ty = match op {
            UnaryOp::Neg => deref_numeric_scalar(ty),
            // `not` on a borrowed integer takes the `~` fix below, so its
            // borrow is peeled as a borrowed bool's is (B-2026-12-05-5).
            UnaryOp::Not => deref_integer_scalar(deref_bool_scalar(ty)),
            UnaryOp::BitNot => deref_integer_scalar(ty),
            _ => ty,
        };

        match op {
            // `ref expr` — a shared borrow in expression position. The result
            // type is `ref T` for an operand of type `T` (design.md
            // § "Binding-extension exception": `let r = ref f();` extends the
            // temporary's live range to the binding's).
            //
            // Borrowing an already-borrowed value is idempotent rather than an
            // error: `ref r` where `r: ref T` stays `ref T`. That keeps a
            // mechanically-applied fix-it (`ref v[i]` inserted by `karac fix`)
            // from becoming a `ref ref T` the rest of the checker has no rule
            // for. A `mut ref T` operand narrows to `ref T` — a shared reborrow
            // of a unique one, which is the safe direction.
            UnaryOp::Ref => {
                // v1 SCOPE: only `ref <seq>[i]` is available. That is the shape
                // the `E_INDEX_MOVE_NON_COPY` fix-it needs, and — decisively —
                // the one both backends can alias IDENTICALLY: the interpreter
                // holds the container's `Arc` plus an index, codegen holds a
                // pointer into the same buffer. Any other operand is rejected
                // HERE rather than left to the backends, because a shape one
                // backend aliases and the other snapshots would reintroduce the
                // run-vs-build divergence this whole line of work exists to
                // close (B-2026-08-26-21 / -36).
                //
                // The v2 core (`karac check`) takes any named place and its
                // projections (core-semantics.md §5.1: a `ref` local "bound to
                // … a projection of a named place"). That is a language rule,
                // and the limit above is the legacy backends'; the MIR backend
                // borrows any place.
                // B-2026-10-14-26 — the MIR pipeline's check takes it too.
                let core_place = (self.cli_lint_overrides.strict_core
                    || self.cli_lint_overrides.core_places
                    || self.library_methods_from_source)
                    && is_named_place_projection(operand);
                // `let r = ref make_value();` is the §5.5 error, not a 0.8
                // limit: the temporary is dropped at the `;` and there is no
                // lifetime extension. It gets that wording and the fix that
                // binds the temporary first (review-thread ruling 2026-11-16,
                // B-2026-11-16-305).
                if !matches!(operand.kind, ExprKind::Index { .. })
                    && !core_place
                    && self.core_expr_is_temp(operand)
                {
                    self.ref_of_temporary_error(operand, span);
                    return Type::Error;
                }
                if !matches!(operand.kind, ExprKind::Index { .. }) && !core_place {
                    self.type_error(
                        "error[E_REF_OPERAND_UNSUPPORTED]: only `ref <sequence>[i]` is \
                         supported in 0.8; borrowing this expression is not yet \
                         implemented"
                            .to_string(),
                        *span,
                        TypeErrorKind::RefOperandUnsupported,
                    );
                    return Type::Error;
                }
                // An SoA-laid-out container has no contiguous element to point
                // at: `layout entities: Vec[Entity] { group pos { x, y } … }`
                // stores one buffer per group, so `entities[i]` is MATERIALIZED
                // by reassembling those buffers rather than named in place.
                // There is no address a borrow could hold.
                //
                // Rejected here because codegen does not notice. It emitted a
                // borrow of the group base and read through it, which is
                // silently WRONG rather than a compile failure: against an
                // AoS baseline of `40 / 500 / 5000 / 3 30 300 3000` the
                // borrowed SoA read returned `145 / 200 / 2000 / 0 0 0 0`.
                // Only `test_e2e_soa_whole_element_matches_aos` caught it, and
                // only because it runs the same body under both layouts.
                let soa_by_type = matches!(
                    &ty,
                    Type::Named { name, args } if args.is_empty() && self.struct_has_soa_layout(name)
                );
                if let ExprKind::Index { object, .. } = &operand.kind {
                    // By NAME (`layout entities: …` indexed as `entities[i]`) or
                    // by TYPE — a parameter or returned collection carries its
                    // own binding name, so the name match alone would miss
                    // `fn f(es: Vec[Entity]) { let e = ref es[i]; }`, which has
                    // exactly the same non-contiguous storage.
                    if self.index_object_has_soa_layout(object) || soa_by_type {
                        self.type_error(
                            "error[E_REF_OPERAND_UNSUPPORTED]: cannot borrow an element \
                             of an SoA-laid-out container: its fields live in one buffer \
                             per `layout` group, so an element has no contiguous storage \
                             to borrow. Bind it by value — that materialises the struct \
                             — or read the field directly (`v[i].field`)"
                                .to_string(),
                            *span,
                            TypeErrorKind::RefOperandUnsupported,
                        );
                        return Type::Error;
                    }
                }
                match ty {
                    Type::Ref(_) => ty,
                    Type::MutRef(inner) => Type::Ref(inner),
                    other => Type::Ref(Box::new(other)),
                }
            }
            UnaryOp::Neg => {
                // Element-wise negation of a `Tensor[T, Shape]` — result is a
                // fresh tensor of the same shape (rank must be statically known,
                // like the binary path). The element type must be numeric.
                if let Some(args) = tensor_named_args(&ty) {
                    let args = args.to_vec();
                    let Some((elem, dims)) =
                        self.tensor_static_shape(&args, "unary '-' on a tensor", span)
                    else {
                        return Type::Error;
                    };
                    if !is_numeric(&elem) {
                        self.type_error(
                            format!(
                                "unary '-' on a tensor requires a numeric element type, \
                                 found '{}'",
                                type_display(&elem)
                            ),
                            *span,
                            TypeErrorKind::InvalidUnaryOp,
                        );
                        return Type::Error;
                    }
                    return Type::Named {
                        name: "Tensor".to_string(),
                        args: vec![elem, Type::Shape(dims)],
                    };
                }
                // Element-wise negation of a `Column[T]` — fresh Column[T],
                // nulls preserved. Numeric element required.
                if let Some(elem) = column_elem(&ty) {
                    let elem = elem.clone();
                    if !is_numeric(&elem) {
                        self.type_error(
                            format!(
                                "unary '-' on a column requires a numeric element type, \
                                 found '{}'",
                                type_display(&elem)
                            ),
                            *span,
                            TypeErrorKind::InvalidUnaryOp,
                        );
                        return Type::Error;
                    }
                    return Type::Named {
                        name: "Column".to_string(),
                        args: vec![elem],
                    };
                }
                if !is_numeric(&ty)
                    && !self.distinct_type_has_arithmetic(&ty)
                    && !self.type_param_has_numeric_bound(&ty)
                    && !self.type_param_has_trait_bound(&ty, "Neg")
                {
                    self.type_error(
                        format!(
                            "unary '-' requires numeric type, found '{}'",
                            type_display(&ty)
                        ),
                        *span,
                        TypeErrorKind::InvalidUnaryOp,
                    );
                    Type::Error
                } else if self.type_param_has_trait_bound(&ty, "Neg") {
                    // `-x` on a `T: Neg` is the bound's `Output`, as for a
                    // binary operator (B-2026-10-27-14).
                    self.bounded_operator_types(&ty, "Neg").1
                } else {
                    ty
                }
            }
            UnaryOp::Not => {
                let int_lanes = matches!(
                    &ty,
                    Type::Vector { element, .. }
                        if matches!(**element, Type::Int(_) | Type::UInt(_))
                );
                if ty != Type::Bool && (is_integer(&ty) || int_lanes) {
                    // B-2026-10-12-1: an integer complement is `~`. `karac fix`
                    // turns a Rust-style `!x` into `not x` before the operand's
                    // type is known, so this fix finishes that rewrite on the
                    // next pass, and covers a hand-written `not x` too. The
                    // edit takes the space after `not` with it, so `not j`
                    // becomes `~j`, as `karac fmt` prints it (B-2026-12-02-207).
                    let to_operand = self
                        .written_start(operand)
                        .saturating_sub(span.offset)
                        .max("not".len());
                    self.type_error_with_fix_it(
                        format!(
                            "unary 'not' requires 'bool', found '{}'; the bitwise \
                             complement of an integer is `~`",
                            type_display(&ty)
                        ),
                        *span,
                        TypeErrorKind::InvalidUnaryOp,
                        FixIt {
                            span: Span {
                                length: to_operand,
                                ..*span
                            },
                            replacement: "~".to_string(),
                        },
                    );
                    Type::Error
                } else if ty != Type::Bool {
                    self.type_error(
                        // B-2026-08-25-30 — spell the operator the way the
                        // user must write it. The PARSER rejects `!` with "the
                        // `!` operator is not used in Kara; use `not` instead",
                        // and the typechecker then described the operator they
                        // DID write correctly using the spelling the parser had
                        // just refused.
                        format!("unary 'not' requires 'bool', found '{}'", type_display(&ty)),
                        *span,
                        TypeErrorKind::InvalidUnaryOp,
                    );
                    Type::Error
                } else {
                    Type::Bool
                }
            }
            UnaryOp::BitNot => {
                // Also accept an integer-lane `Vector[T, N]` — `~v` complements
                // every lane (design.md § Portable SIMD). Float lanes have no
                // bitwise complement, so they stay rejected.
                let vec_int = matches!(
                    &ty,
                    Type::Vector { element, .. }
                        if matches!(**element, Type::Int(_) | Type::UInt(_))
                );
                if self.type_param_has_trait_bound(&ty, "Not") {
                    // `~x` on a `T: Not` is the bound's `Output`, as `-x` on a
                    // `T: Neg` is (B-2026-11-19-125).
                    self.bounded_operator_types(&ty, "Not").1
                } else if !is_integer(&ty) && !vec_int {
                    self.type_error(
                        format!(
                            "unary '~' requires an integer or integer-lane Vector type, \
                             found '{}'",
                            type_display(&ty)
                        ),
                        *span,
                        TypeErrorKind::InvalidUnaryOp,
                    );
                    Type::Error
                } else {
                    ty
                }
            }
            // `mut ref place` (core-semantics.md §5.1, B-2026-10-15-14): a
            // unique borrow of a named place and its projections, of type
            // `mut ref T`. Whether the place is writable is §5.9's question,
            // answered by the core write walk; whether it is `let mut`, the
            // ownership checker's. Only the v2 core has it.
            UnaryOp::MutRef => {
                let core = self.cli_lint_overrides.strict_core || self.library_methods_from_source;
                if !core || !is_named_place_projection(operand) {
                    let mut msg = "error[E_REF_OPERAND_UNSUPPORTED]: `mut ref` borrows a place: a \
                                   local, `self`, or a field or element of one (core-semantics.md \
                                   §5.1)"
                        .to_string();
                    // Rust's cursor step, `c = &mut c.as_mut().unwrap().f`,
                    // is §5.3's cursor walk here (B-2026-11-20-12).
                    if let Some((c, f, _)) = super::rust_cursor_walk::cursor_operand(operand) {
                        let n = if c == "n" { "node" } else { "n" };
                        msg.push_str(&format!(
                            "; a cursor steps through the `Some` it holds: `while let Some({n}) = \
                             {c} {{ {c} = mut ref {n}.{f}; }}` (core-semantics.md §5.3)"
                        ));
                        if let Some(edits) = self.cursor_walk_rewrite(span) {
                            msg.push_str(", which `karac fix` writes for this loop");
                            self.error_fix_diffs.insert(SpanKey::from_span(span), edits);
                        }
                    }
                    self.type_error(msg, *span, TypeErrorKind::RefOperandUnsupported);
                    return Type::Error;
                }
                match ty {
                    Type::Error => Type::Error,
                    Type::Ref(inner) | Type::MutRef(inner) => Type::MutRef(inner),
                    t => Type::MutRef(Box::new(t)),
                }
            }
            UnaryOp::Deref => match ty {
                Type::Ref(inner) | Type::MutRef(inner) => *inner,
                // Raw-pointer dereference (`*const T` / `*mut T`) typechecks
                // to the pointee type. The operation itself is *unsafe* — the
                // `unsafe_op_in_unsafe_fn` lint (`src/unsafe_lint.rs`) rejects
                // it outside an `unsafe { }` block. Soundness lives at the
                // lint layer, not the type layer, so callers can still reason
                // about the deref's result type.
                Type::Pointer { inner, .. } => *inner,
                // A library method's receiver is typed at its value type, so
                // `*self = Some(v)` in a `mut ref self` method (the MIR
                // pipeline's `Option.get_or_insert`) writes through it.
                other
                    if self.library_methods_from_source
                        && !self.cli_lint_overrides.strict_core
                        && matches!(operand.kind, ExprKind::SelfValue)
                        && self.current_fn_ref_params.contains("self") =>
                {
                    other
                }
                // v2 core: a view (a bare `for` element, a `ref` or map-payload
                // binding) is a `ref` the checker binds at its element type,
                // so `*p` reads through it. A non-`Copy` value would move out
                // of the borrow; `p` already reads it in place.
                other if self.core_deref_of_view(operand) => {
                    // B-2026-10-14-22: a `shared` handle is copied by any read
                    // (core-semantics §6.1, the count goes up), so `*n` through
                    // a view of one moves nothing out of the borrow.
                    if !self.is_copy_type_during_check(&other)
                        && !self.is_shared_handle(&other)
                        && !self
                            .borrowed_deref_operands
                            .contains(&SpanKey::from_span(span))
                    {
                        self.warn_deref_moves_out_of_borrow(span);
                    }
                    other
                }
                // The item of a refused `flatten` has no type; the refusal
                // already said what to write.
                Type::TypeVar(_) if self.flatten_hinted => Type::Error,
                // Rust's `*guard = v` / `mut *guard`: a guard has no `Deref`
                // (design.md § No user `Deref`); its value is the `value`
                // field, so `*g` is `g.value`. Typed as the guarded value, so
                // the rest of the expression checks against it.
                Type::Named { name, mut args }
                    if name == "MutexGuard"
                        && args.len() == 1
                        && operand.span.offset > span.offset =>
                {
                    self.mutex_guard_deref_fix(span, operand);
                    args.pop().unwrap_or(Type::Error)
                }
                _ => {
                    let message = format!(
                        "unary '*' requires 'ref T', 'mut ref T', or a raw pointer \
                         ('*const T' / '*mut T'), found '{}'",
                        type_display(&ty)
                    );
                    // A `Copy` value is already the value: `*c` on a `char`
                    // parameter (a predicate over `chars()`, core-semantics.md
                    // §5.10) means `c`. The fix drops the `*`. So it does for
                    // any value compared with `==`, `<` and the rest, which
                    // borrow both operands and move neither (`el.id == *a`
                    // with `a: (i64, String)`, B-2026-11-03-25).
                    let copied = self.is_copy_type_during_check(&ty);
                    let compared = self
                        .borrowed_deref_operands
                        .contains(&SpanKey::from_span(span));
                    // A dereferenced assignment through an inferred copy of
                    // a Map Entry is different from redundant `*c` in a
                    // value read: dropping the star makes the statement a
                    // local write rather than updating the map. Do not
                    // choose the intended destination for Mend.
                    if self.entry_copy_write_target == Some(SpanKey::from_span(span)) {
                        if let ExprKind::Identifier(name) = &operand.kind {
                            if self.local_scope.is_entry_copy(name) {
                                self.type_error_with_help(
                                    format!("{message}; `{name}` copies the map entry value"),
                                    *span,
                                    TypeErrorKind::InvalidUnaryOp,
                                    format!("to update the map, bind the entry with `let {name} = ...` and write through `*{name}`, or annotate `let mut {name}: mut ref T`; for a local copy, write `{name}` without the star"),
                                );
                                return Type::Error;
                            }
                        }
                    }
                    if (copied || compared) && operand.span.offset > span.offset {
                        let star = Span {
                            length: operand.span.offset - span.offset,
                            ..*span
                        };
                        let why = if copied {
                            format!("a '{}' is copied", type_display(&ty))
                        } else {
                            "a comparison borrows its operands".to_string()
                        };
                        self.type_error_with_fix_it(
                            format!("{message}; {why}, so drop the `*`"),
                            *span,
                            TypeErrorKind::InvalidUnaryOp,
                            super::FixIt {
                                span: star,
                                replacement: String::new(),
                            },
                        );
                        return Type::Error;
                    }
                    self.type_error(message, *span, TypeErrorKind::InvalidUnaryOp);
                    Type::Error
                }
            },
        }
    }

    /// `let q = *p;` with `p` a view the library types as a real `ref` (an
    /// item of `v.iter()`, a map payload): binding a non-`Copy` value moves
    /// it out of the borrow, as the native check's view arm reports.
    pub(super) fn reject_deref_move_of_lent_item(&mut self, value: &Expr) {
        if !self.cli_lint_overrides.strict_core || !self.library_methods_from_source {
            return;
        }
        let ExprKind::Unary {
            op: UnaryOp::Deref,
            operand,
        } = &value.kind
        else {
            return;
        };
        let ExprKind::Identifier(n) = &operand.kind else {
            return;
        };
        if !self.local_scope.is_view(n) {
            return;
        }
        let Some(Type::Ref(inner) | Type::MutRef(inner)) = self
            .expr_types
            .get(&SpanKey::from_span(&operand.span))
            .map(|t| resolve_type_var_top(t, &self.env.substitutions))
        else {
            return;
        };
        if self.is_copy_type_during_check(&inner) || self.is_shared_handle(&inner) {
            return;
        }
        // Reported already by the view arm.
        if self.errors.iter().any(|e| {
            e.span == value.span && e.lint_name.as_deref() == Some("borrow_projection_copy")
        }) {
            return;
        }
        self.warn_deref_moves_out_of_borrow(&value.span);
    }

    /// v2 core: `*p` of a non-`Copy` value moves it out of the borrow `p`
    /// lends; `p` already reads it in place.
    pub(super) fn warn_deref_moves_out_of_borrow(&mut self, span: &Span) {
        let fix = crate::typechecker::FixIt {
            span: Span { length: 1, ..*span },
            replacement: String::new(),
        };
        self.type_lint_warning_with_fix(
            "cannot move a non-`Copy` value out of a borrow with `*`: the binding already \
             reads the value in place, so drop the `*` (or write `.clone()` for a copy)"
                .to_string(),
            *span,
            TypeErrorKind::InvalidUnaryOp,
            "borrow_projection_copy",
            Some(fix),
        );
    }

    // ── Pipe Desugaring ──────────────────────────────────────────

    /// `left |> right`: there is no pipe operator (design.md §3), and the
    /// parser refused this one, so nothing reaches here from a program that
    /// gets this far; both sides are still visited for the side tables.
    pub(super) fn infer_pipe(&mut self, left: &Expr, right: &Expr, _span: &Span) -> Type {
        self.infer_expr(left);
        if !matches!(right.kind, ExprKind::PipePlaceholder) {
            self.infer_expr(right);
        }
        Type::Error
    }

    // ── ?? operator ─────────────────────────────────────────────

    /// Typecheck `left ?? right` (design.md line 782): the operand must be an
    /// `Option[T]` or a `Result[T, E]`, the fallback must be assignable to
    /// `T`, and the expression's type is `T` — the wrapper is stripped.
    ///
    /// B-2026-08-17-27 — two defects lived here. `Result` was never handled,
    /// so `parse(s) ?? -1` fell to a bare `Type::Error`; and because a
    /// *reported* error returns `Type::Error` too, that fallthrough was
    /// SILENT — `karac check` said "All checks passed" and left the two
    /// evaluators to improvise. Same shape as the index rule's silent tail
    /// (B-2026-08-17-10): the fix is to make every rejected operand say so.
    ///
    /// The evaluators lower `??` to `left.unwrap_or(right)`, which is the same
    /// operation and is already hardened. That lowering reads the payload type
    /// from `method_unwrap_inner_types`, so this records the entry under the
    /// key the desugared call will present.
    /// B-2026-10-29-10, B-2026-10-28-32 — `n ?? d` where `n` is a borrowed
    /// `Option` or `Result` (a `ref` parameter, a bare `for` element, a
    /// field behind a borrow) yields its payload by value, which moves a
    /// non-`Copy` payload out of the borrow (core-semantics §3.7). Reported
    /// at the operand with `.clone()` as the fix, so the check refuses what
    /// the build would.
    ///
    /// A payload that is a `shared` handle or a handle aggregate is not
    /// moved: reading it counts its handles and leaves the place usable
    /// (core-semantics §6.1), so `h.d ?? x` with `d: Option[Node]` reached
    /// through a borrowed `h` is accepted, as a bare `d: Option[Node]`
    /// parameter already is (B-2026-11-01-15).
    fn reject_nil_coalesce_out_of_borrow(&mut self, left: &Expr, wrapper: &Type, payload: &Type) {
        let payload = resolve_type_var_top(payload, &self.env.substitutions);
        if matches!(payload, Type::TypeVar(_) | Type::Error)
            || self.index_read_part_counts_or_copies(&payload)
        {
            return;
        }
        let message = format!(
            "'??' on a borrowed '{}' would move its '{}' out of the borrow: \
             take a copy with `.clone()` first (core-semantics §3.7)",
            type_display(wrapper),
            type_display(&payload),
        );
        self.reject_out_of_borrow_operand(
            left,
            wrapper,
            message,
            TypeErrorKind::NilCoalesceNotWrapped,
        );
    }

    /// Refuse `left`, a borrowed `Option` / `Result` operand of `??` or `?`,
    /// with `message`, offering `.clone()` after it when the operand is a
    /// postfix expression and the wrapper can be cloned.
    fn reject_out_of_borrow_operand(
        &mut self,
        left: &Expr,
        wrapper: &Type,
        message: String,
        kind: TypeErrorKind,
    ) {
        let postfix = matches!(
            left.kind,
            ExprKind::Identifier(_)
                | ExprKind::SelfValue
                | ExprKind::FieldAccess { .. }
                | ExprKind::TupleIndex { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::Call { .. }
                | ExprKind::Index { .. }
        );
        if postfix && self.env.type_supports_clone(wrapper) {
            let at = &left.span;
            let fix = FixIt {
                span: Span {
                    offset: at.offset + at.length,
                    length: 0,
                    line: at.line,
                    column: at.column,
                },
                replacement: ".clone()".to_string(),
            };
            self.type_error_with_fix_it(message, left.span, kind, fix);
        } else {
            self.type_error(message, left.span, kind);
        }
    }

    pub(super) fn infer_nil_coalesce(&mut self, left: &Expr, right: &Expr, span: &Span) -> Type {
        // `a > o ?? d` is `(a > o) ?? d`: `??` binds loosest of all
        // (design.md § `?` and `??`). A comparison whose right side is the
        // wrapper meant `a > (o ?? d)`; say so once, with that edit, rather
        // than a mismatch and a `??` over a `bool` whose help is to drop the
        // fallback (B-2026-11-20-147).
        // So does an arithmetic one, `p - after.last() ?? 0`, meaning
        // `p - (after.last() ?? 0)` (kata 1475, B-2026-12-04-10).
        let compared = match &left.kind {
            ExprKind::Binary {
                op:
                    op @ (BinOp::Eq
                    | BinOp::NotEq
                    | BinOp::Lt
                    | BinOp::LtEq
                    | BinOp::Gt
                    | BinOp::GtEq
                    | BinOp::Add
                    | BinOp::Sub
                    | BinOp::Mul
                    | BinOp::Div
                    | BinOp::Mod),
                right: wrapped,
                ..
            } => Some((op.clone(), wrapped)),
            _ => None,
        };
        let saved = self.nil_coalesce_compare.take();
        if compared.is_some() {
            self.nil_coalesce_compare = Some((SpanKey::from_span(&left.span), false));
        }
        let l_ty = self.infer_expr(left);
        let hit = std::mem::replace(&mut self.nil_coalesce_compare, saved).is_some_and(|(_, h)| h);
        if let (true, Some((op, wrapped))) = (hit, compared) {
            self.infer_expr(right);
            let sym = match op {
                BinOp::Eq => "==",
                BinOp::NotEq => "!=",
                BinOp::Lt => "<",
                BinOp::LtEq => "<=",
                BinOp::Gt => ">",
                BinOp::GtEq => ">=",
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                _ => "%",
            };
            let arithmetic = matches!(
                op,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
            );
            self.error_fix_diffs.insert(
                SpanKey::from_span(span),
                vec![
                    crate::resolver::TextEdit {
                        offset: wrapped.span.offset,
                        length: 0,
                        replacement: "(".to_string(),
                    },
                    crate::resolver::TextEdit {
                        offset: span.offset + span.length,
                        length: 0,
                        replacement: ")".to_string(),
                    },
                ],
            );
            let (does, with) = if arithmetic {
                ("takes the wrapper itself as a number", "use")
            } else {
                ("compares the wrapper itself", "compare")
            };
            self.type_error(
                format!(
                    "`??` binds more loosely than `{sym}`: `a {sym} b ?? c` is \
                     `(a {sym} b) ?? c`, which {does}; write `a {sym} (b ?? c)` to \
                     {with} the value it holds"
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return if arithmetic { Type::Error } else { Type::Bool };
        }
        let l_ty = resolve_type_var_top(&l_ty, &self.env.substitutions);
        // design.md § `*` and `ref` in expressions: a `ref` of a wrapper is
        // read as the wrapper, an operator operand included, so `v ?? 0`
        // over `values.iter()` is `*v ?? 0` (B-2026-10-14-40). Its payload
        // is copied out of the borrow, so it must be `Copy` (checked below).
        let v2 = self.cli_lint_overrides.strict_core || self.library_methods_from_source;
        let (l_ty, borrowed) = match &l_ty {
            Type::Ref(inner) | Type::MutRef(inner)
                if v2
                    && matches!(&**inner, Type::Named { name, .. } if name == "Option" || name == "Result") =>
            {
                ((**inner).clone(), true)
            }
            _ => {
                let view =
                    self.cli_lint_overrides.strict_core && self.core_receiver_is_borrowed(left);
                (l_ty, view)
            }
        };

        // `Option[T]` -> (T, no error payload); `Result[T, E]` -> (T, E).
        let wrapped = match &l_ty {
            Type::Named { name, args } if name == "Option" && args.len() == 1 => {
                Some((args[0].clone(), None))
            }
            Type::Named { name, args } if name == "Result" && args.len() == 2 => {
                Some((args[0].clone(), Some(args[1].clone())))
            }
            _ => None,
        };

        let Some((payload, err_ty)) = wrapped else {
            // Still type the fallback: it may hold errors of its own, and
            // reporting only the operand would send the author back for a
            // second round on the same line.
            self.infer_expr(right);
            // An operand that is already `Error`, or still an unsolved
            // metavar, has nothing to say here — the first would double-report
            // and the second is not yet knowable.
            // `p?.x ?? d`: TypeScript's optional chaining. Kāra's `?` returns
            // from the function at a `None`, so the default is never reached
            // (B-2026-11-24-8).
            let chained = match &left.kind {
                ExprKind::FieldAccess { object, .. } | ExprKind::MethodCall { object, .. } => {
                    matches!(object.kind, ExprKind::Question(_))
                }
                _ => false,
            };
            if chained && l_ty != Type::Error {
                self.type_error(
                    "`p?.x ?? d` is TypeScript's optional chaining: in Kāra, `p?` returns from \
                     the function when `p` is `None`, so `??` has no absent value to replace; \
                     the field or the default is `match p { Some(v) => v.x, None => d }`, \
                     or `p.map(|v| v.x) ?? d`"
                        .to_string(),
                    *span,
                    TypeErrorKind::NilCoalesceNotWrapped,
                );
                return Type::Error;
            }
            if l_ty != Type::Error && !matches!(l_ty, Type::TypeVar(_)) {
                self.type_error(
                    format!(
                        "'??' requires an `Option` or a `Result` on the left, found '{}'\n  \
                         '??' supplies the value to use when a wrapped value is absent, so it\n  \
                         needs a wrapper to unwrap: it yields the payload of a `Some`/`Ok` and\n  \
                         the right-hand fallback for a `None`/`Err`.\n  \
                         help: an unwrapped value needs no fallback — drop the '?? ...'",
                        type_display(&l_ty)
                    ),
                    *span,
                    TypeErrorKind::NilCoalesceNotWrapped,
                );
            }
            return Type::Error;
        };

        if borrowed {
            self.reject_nil_coalesce_out_of_borrow(left, &l_ty, &payload);
        }

        // `a ?? b == c` is `a ?? (b == c)`: `??` binds loosest of all
        // (design.md § `?` and `??`). When the payload is no `bool`, the
        // comparison cannot be the fallback, and the author meant
        // `(a ?? b) == c`. Say so once, with that edit, and type it that way,
        // rather than three mismatches that never name the precedence
        // (B-2026-11-09-94).
        if let ExprKind::Binary {
            op: op @ (BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq),
            left: fallback,
            right: other,
        } = &right.kind
        {
            let payload_now = resolve_type_var_top(&payload, &self.env.substitutions);
            let payload_view = match &payload_now {
                Type::Ref(v) | Type::MutRef(v) => (**v).clone(),
                t => t.clone(),
            };
            if payload_view != Type::Bool
                && payload_view != Type::Error
                && !matches!(payload_view, Type::TypeVar(_))
            {
                let fb_ty = if super::exprs::is_str_view(&payload_view)
                    && matches!(fallback.kind, ExprKind::StringLit(_))
                {
                    self.check_expr(fallback, &payload)
                } else {
                    self.infer_expr(fallback)
                };
                self.infer_expr(other);
                if fb_ty != Type::Error {
                    self.check_assignable(&payload, &fb_ty, fallback.span);
                }
                let sym = match op {
                    BinOp::Eq => "==",
                    BinOp::NotEq => "!=",
                    BinOp::Lt => "<",
                    BinOp::LtEq => "<=",
                    BinOp::Gt => ">",
                    _ => ">=",
                };
                let close = fallback.span.offset + fallback.span.length;
                self.error_fix_diffs.insert(
                    SpanKey::from_span(span),
                    vec![
                        crate::resolver::TextEdit {
                            offset: left.span.offset,
                            length: 0,
                            replacement: "(".to_string(),
                        },
                        crate::resolver::TextEdit {
                            offset: close,
                            length: 0,
                            replacement: ")".to_string(),
                        },
                    ],
                );
                self.type_error(
                    format!(
                        "`??` binds more loosely than `{sym}`: `a ?? b {sym} c` is \
                         `a ?? (b {sym} c)`, whose `bool` fallback cannot stand in for \
                         the '{}' it unwraps; write `(a ?? b) {sym} c` to compare the value",
                        type_display(&payload_view)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Bool;
            }
        }

        // A string literal is a `Str` where a `Str` is expected (design.md §
        // String literals), and the fallback of an `Option[Str]` is one:
        // `parent(p) ?? ""`.
        // An empty list inside a fallback tuple or constructor also needs
        // its slot, which is already known from the wrapper's payload
        // (B-2026-12-21-1). Keep synthesis for other fallback expressions.
        let payload_now = resolve_type_var_top(&payload, &self.env.substitutions);
        // `Map.get` yields `Option[ref V]`: a direct empty list fallback
        // gets its element type from `V`, just as an explicitly typed
        // owned fallback does (B-2026-12-25-8). Seed the literal's slot
        // from the referent; the final assignment and borrow/lifetime
        // checks still use the original payload type.
        let borrowed_slot = match &payload_now {
            Type::Ref(inner) | Type::MutRef(inner)
                if super::exprs::is_collection_literal(right) =>
            {
                Some(resolve_type_var_top(inner, &self.env.substitutions))
            }
            _ => None,
        };
        let empty_slot = borrowed_slot.as_ref().unwrap_or(&payload_now);
        let r_ty = if super::exprs::is_str_view(&payload_now)
            && matches!(right.kind, ExprKind::StringLit(_))
        {
            self.check_expr(right, &payload)
        } else if super::exprs::nested_empty_literal_needs_slot(right, empty_slot) {
            self.check_expr(right, empty_slot)
        } else {
            self.infer_expr(right)
        };
        // `Option[ref V] ?? v` with a `Copy` `V` reads the value: the default
        // is a `V` and so is the result (design.md, `?` and `??`).
        let payload = match &payload {
            Type::Ref(v) | Type::MutRef(v)
                if self.library_methods_from_source
                    && err_ty.is_none()
                    && !matches!(r_ty, Type::Ref(_) | Type::MutRef(_))
                    && self.is_copy_type_during_check(v) =>
            {
                (**v).clone()
            }
            _ => payload,
        };
        if r_ty != Type::Error {
            self.check_assignable(&payload, &r_ty, right.span);
            // `m.get(k) ?? 0 + 1` meant `(m.get(k) ?? 0) + 1`
            // (B-2026-12-02-205).
            self.lint_nil_coalesce_arithmetic(left, right, &payload, span);
        }

        // Feed the evaluators' `unwrap_or` lowering. The key must match what
        // `ast::desugar_nil_coalesce` builds: the `??` span as the receiver
        // span, the fallback's span standing in for the args-close span.
        let key = SpanKey::from_span(span);
        let payload_resolved = resolve_type_var_top(&payload, &self.env.substitutions);
        self.method_unwrap_inner_types
            .insert(key, Self::type_to_type_expr(&payload_resolved));
        if let Some(e) = err_ty {
            let e_resolved = resolve_type_var_top(&e, &self.env.substitutions);
            self.method_unwrap_err_types
                .insert(key, Self::type_to_type_expr(&e_resolved));
        }

        payload
    }

    // ── ?. optional chaining ────────────────────────────────────

    /// Typecheck `a?.f` / `a?.m(args)` (design.md line 782): the operand must
    /// be an `Option[T]`; the member is resolved against `T`; and the result
    /// is `Option[U]` where `U` is the member's type with any outer `Option`
    /// STRIPPED.
    ///
    /// B-2026-08-17-28 — this rule did not exist. The arm read
    /// `Type::Error // Needs advanced option handling, stubbed for now`, and
    /// because a *reported* error returns `Type::Error` too, the stub was
    /// SILENT: `karac check` passed on every `?.` program and handed an
    /// untyped expression to the evaluators, which then disagreed three
    /// different ways. Same shape as the index rule's silent tail
    /// (B-2026-08-17-10) and `??`'s missing `Result` arm (B-2026-08-17-27) —
    /// the third rule found returning `Type::Error` without saying anything.
    ///
    /// FLATTENING IS THE WHOLE POINT, and design.md's own example is what
    /// forces it: `user.address?.city?.name` can only chain if `address?.city`
    /// is `Option[City]` rather than `Option[Option[City]]`, since the next
    /// `?.` has to project from a `City`. Every language with `?.` flattens
    /// for this reason.
    ///
    /// The member is resolved by binding the payload to a scope-local
    /// synthetic name and typing the ordinary field access / method call
    /// against it. That reuses field resolution, method dispatch, generic
    /// instantiation and their diagnostics wholesale, rather than
    /// reimplementing member lookup here — and it is what makes `c?.label()`
    /// resolve exactly as `c.label()` does.
    pub(super) fn infer_optional_chain(
        &mut self,
        object: &Expr,
        member: &str,
        args: &Option<Vec<CallArg>>,
        span: &Span,
    ) -> Type {
        let obj_ty = resolve_type_var_top(&self.infer_expr(object), &self.env.substitutions);
        // A borrow projects through, exactly as field access does.
        let peeled = match &obj_ty {
            Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
            _ => obj_ty.clone(),
        };

        let payload = match &peeled {
            Type::Named { name, args: targs } if name == "Option" && targs.len() == 1 => {
                targs[0].clone()
            }
            _ => {
                // Still type any arguments, so their own errors are reported
                // in the same pass rather than on a second round-trip.
                if let Some(call_args) = args {
                    for a in call_args {
                        self.infer_expr(&a.value);
                    }
                }
                if peeled != Type::Error && !matches!(peeled, Type::TypeVar(_)) {
                    self.type_error(
                        format!(
                            "'?.' requires an `Option` on the left, found '{}'\n  \
                             '?.' is the short-circuiting form of member access: it yields `None`\n  \
                             when the receiver is absent, so it needs a receiver that can BE absent.\n  \
                             help: '{}' is always present — use '.' instead of '?.'",
                            type_display(&peeled),
                            type_display(&peeled)
                        ),
                        *span,
                        TypeErrorKind::OptionalChainNotOption,
                    );
                }
                return Type::Error;
            }
        };

        // Resolve the member against the PAYLOAD, through a synthetic binding
        // so the ordinary rules apply. The name cannot collide with anything
        // the author wrote — it is not lexable as a Kara identifier.
        const RECV: &str = "__optional_chain_recv";
        self.local_scope.push();
        self.local_scope.insert(RECV.to_string(), payload.clone());
        let recv_expr = Expr {
            id: crate::ids::NodeId::DUMMY,
            span: object.span,
            kind: ExprKind::Identifier(RECV.to_string()),
        };
        let projected = match args {
            None => self.infer_field_access(&recv_expr, member, span),
            Some(call_args) => self.infer_method_call(&recv_expr, member, call_args, span, span),
        };
        self.local_scope.pop();

        if projected == Type::Error {
            return Type::Error;
        }

        // Flatten: an already-`Option` member IS the chain's result.
        let projected = resolve_type_var_top(&projected, &self.env.substitutions);
        let inner = match &projected {
            Type::Named { name, args: targs } if name == "Option" && targs.len() == 1 => {
                targs[0].clone()
            }
            other => other.clone(),
        };

        // Hand codegen the two facts it cannot recover from LLVM types: the
        // payload, which types the synthesized `Some(<binding>)` pattern, and
        // the member's type BEFORE flattening, which decides whether the arm
        // body wraps (`Some(x.f)`) or passes through (`x.f`). See
        // `compile_optional_chain`.
        let payload_resolved = resolve_type_var_top(&payload, &self.env.substitutions);
        // KEYED BY (span, member), not by span alone. The parser gives every
        // postfix node in a chain the RECEIVER's span, so both `?.` nodes of
        // `u.address?.city?.name` carry the same one — keying on it alone made
        // the outer record overwrite the inner, and codegen then typed the
        // inner arm's binding as `City` and refused to resolve `.city` on it.
        //
        // The member name separates them for every chain whose consecutive
        // members differ, which is all of them in practice. A repeat
        // (`x?.next?.next`) would still collide, so a conflicting re-insert
        // REMOVES the entry rather than overwriting it: codegen then declines
        // loudly ("no recorded lowering") instead of silently compiling one
        // level against the other's types.
        let key = (SpanKey::from_span(span), member.to_string());
        let facts = (
            Self::type_to_type_expr(&payload_resolved),
            Self::type_to_type_expr(&projected),
        );
        // `TypeExpr` has no `PartialEq`; compare the rendered forms, which is
        // what the ambiguity test actually needs (two chain levels agreeing on
        // both types are interchangeable for the lowering).
        let shape = |f: &(TypeExpr, TypeExpr)| format!("{:?}|{:?}", f.0.kind, f.1.kind);
        match self.optional_chain_lowering.get(&key) {
            Some(existing) if shape(existing) != shape(&facts) => {
                self.optional_chain_lowering.remove(&key);
            }
            _ => {
                self.optional_chain_lowering.insert(key, facts);
            }
        }

        Type::Named {
            name: "Option".to_string(),
            args: vec![inner],
        }
    }

    // ── ? operator ──────────────────────────────────────────────

    /// Type-check `inner?`: validate that the operand is `Result[T, E1]` or
    /// `Option[T]`, that the enclosing function returns a compatible variant,
    /// and (for Result) that error types match exactly or convert via `From`.
    /// Returns the unwrapped success type (`T`).
    pub(super) fn infer_question(&mut self, inner: &Expr, span: &Span) -> Type {
        // `with_provider[R](p, || Ok(v))?` in a function returning
        // `Result[_, E]`: the closure's open `Err` side is the function's
        // `E`, which `?` hands it to (B-2026-11-23-20). A closure's own `?`
        // answers to that closure, so only a function's body seeds it.
        let outer_wp = self.pending_wp_expected.take();
        if self.closure_return_types.is_empty() && super::exprs::is_with_provider_call(inner) {
            if let Some(Type::Named { name, args }) = self
                .current_return_type
                .clone()
                .map(|t| self.resolved_now(&t))
            {
                if name == "Result" && args.len() == 2 {
                    let payload = self.env.fresh_type_var();
                    self.pending_wp_expected = Some((
                        SpanKey::from_span(&inner.span),
                        Type::Named {
                            name,
                            args: vec![payload, args[1].clone()],
                        },
                    ));
                }
            }
        }
        let inner_ty = self.infer_expr(inner);
        self.pending_wp_expected = outer_wp;
        if inner_ty == Type::Error {
            return Type::Error;
        }
        // B-2026-11-09-43 — `text?` on a bare `text: Option[String]`
        // parameter, which reads as `ref Option[String]` under D5: `?`
        // yields the payload by value and propagates the error by value,
        // so it moves both out of the borrow (core-semantics §3.7). As
        // with `??` (B-2026-10-28-32), the refusal says so and offers
        // `.clone()` on the operand, instead of "requires `Result` or
        // `Option`" about a value that is one.
        let resolved = resolve_type_var_top(&inner_ty, &self.env.substitutions);
        if let Type::Ref(wrapper) | Type::MutRef(wrapper) = &resolved {
            if let Type::Named { name, args } = &**wrapper {
                if name == "Option" || name == "Result" {
                    let moved: Vec<Type> = args
                        .iter()
                        .map(|t| resolve_type_var_top(t, &self.env.substitutions))
                        .filter(|t| {
                            !matches!(t, Type::TypeVar(_) | Type::Error)
                                && !self.index_read_part_counts_or_copies(t)
                        })
                        .collect();
                    // A `Copy` (or counted) payload and error are read
                    // out of the borrow, as `??` reads them.
                    if moved.is_empty() {
                        return self.resolve_question((**wrapper).clone(), span);
                    }
                    let what = if name == "Option" {
                        "payload"
                    } else {
                        "value or error"
                    };
                    let mut shown: Vec<String> = moved.iter().map(type_display).collect();
                    shown.dedup();
                    let detail = if shown.is_empty() {
                        String::new()
                    } else {
                        format!(" ('{}')", shown.join("', '"))
                    };
                    self.reject_out_of_borrow_operand(
                        inner,
                        wrapper,
                        format!(
                            "'?' on a borrowed '{}' would move its {what}{detail} out of the \
                             borrow: take a copy with `.clone()` first (core-semantics §3.7)",
                            type_display(wrapper),
                        ),
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
            }
        }
        self.resolve_question(inner_ty, span)
    }

    /// The error-propagation half of the `?` operator, factored out of
    /// [`infer_question`] so a check-mode caller can feed an already-pinned
    /// operand type. Given the `?` operand's `Result`/`Option` type, validates
    /// it against the enclosing function's return type (recording any
    /// cross-error `impl From` conversion in `question_conversions`) and
    /// returns the unwrapped `Ok`/`Some` payload type. Used by `check_expr`'s
    /// fallible-constructor `?`-form arm (`let v: Vec[T] =
    /// Vec.try_with_capacity(n)?`), where inferring the operand first would
    /// mint an unpinnable fresh element typevar (phase-8-stdlib-floor item 8).
    pub(super) fn resolve_question(&mut self, inner_ty: Type, span: &Span) -> Type {
        let (inner_name, inner_args) = match &inner_ty {
            Type::Named { name, args } => (name.clone(), args.clone()),
            _ => {
                self.type_error(
                    format!(
                        "'?' operator requires `Result` or `Option`, found '{}'",
                        type_display(&inner_ty)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
        };

        // Record the unwrapped Ok/Some payload type for codegen (B-2026-07-13-19).
        // Every success arm below returns `inner_args[0]` — the payload — for both
        // `Result[T, E]` and `Option[T]`, so a single recording here is the `?`
        // result type. Written under a DEDICATED key so codegen never confuses a
        // genuine nested `Option[T]`/`Result[T,E]` payload with a mistakenly
        // recorded wrapper (the span-collision `enum_inst_type_exprs` hazard).
        if !inner_args.is_empty() {
            self.question_ok_payload_types.insert(
                SpanKey::from_span(span),
                Self::type_to_type_expr(&inner_args[0]),
            );
        }

        // Closure-scoped `?` (B-2026-07-31-19): inside a closure literal
        // body, `?` on Err returns `Err(e)` FROM THE CLOSURE (the body is
        // `Fn() -> T`; the interpreter's closure boundary catches the
        // propagation), so the demand is recorded on the innermost closure
        // frame for post-body solving instead of being checked against the
        // enclosing FN's return type. Cross-error `From` conversions are
        // not applied at closure `?` sites — the solver requires exact
        // Err-type agreement.
        if let Some(frame) = self.closure_return_types.last_mut() {
            match inner_name.as_str() {
                "Result" if inner_args.len() == 2 => {
                    let e = inner_args[1].clone();
                    frame.question_errs.push(e);
                    return inner_args[0].clone();
                }
                "Option" if !inner_args.is_empty() => {
                    frame.question_option = true;
                    return inner_args[0].clone();
                }
                _ => {
                    self.type_error(
                        format!("'?' operator requires `Result` or `Option`, found '{inner_name}'"),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
            }
        }

        let return_ty = match self.current_return_type.clone() {
            Some(t) => t,
            None => {
                self.type_error(
                    "'?' operator used outside a function body".to_string(),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
        };
        let (ret_name, ret_args) = match &return_ty {
            Type::Named { name, args } => (name.clone(), args.clone()),
            _ => {
                // A `?` in a function returning `()`: say how to make it
                // one that can pass the error up; for `main`,
                // `check_function` attaches that edit (B-2026-11-07-43).
                let remedy = if return_ty != Type::Unit {
                    String::new()
                } else if self.current_fn_core_key.as_deref() == Some("main") {
                    // What the fix makes of it: an error that converts to
                    // `AnyError` (any `Error`) declares that; another error
                    // declares its own type, which `main` may return as
                    // well; an `Option` has no `Result` to pass up, so it is
                    // unwrapped as the Rust it came from would have been.
                    let err = match inner_name.as_str() {
                        "Result" if inner_args.len() == 2 => {
                            let e = resolve_type_vars(
                                &inner_args[1],
                                &self.env.substitutions,
                                &HashMap::new(),
                                &self.env.const_substitutions,
                                &HashMap::new(),
                            );
                            let to_any = matches!(&e, Type::Named { name, .. } if name == "AnyError")
                                || self.env.find_from_impl(&e, "AnyError", &[]).is_some();
                            Some((e, to_any))
                        }
                        _ => None,
                    };
                    let remedy = match &err {
                        Some((_, true)) => ": `main` returns `()`; to use `?` here, declare \
                             `fn main() -> Result[(), AnyError]` and end it with `Ok(())`"
                            .to_string(),
                        Some((e, false)) => format!(
                            ": `main` returns `()`; to use `?` here, declare \
                             `fn main() -> Result[(), {}]` and end it with `Ok(())`",
                            type_display(e)
                        ),
                        None => ": `main` returns `()` and cannot return an `Option`; \
                             `.unwrap()` stops the program on `None` instead"
                            .to_string(),
                    };
                    self.unit_main_questions.push((*span, err));
                    remedy
                } else {
                    ": to pass the error up, declare the function's return type as \
                     `Result[T, E]` (or `Option[T]`) and return its value in `Ok(..)`; \
                     or handle it here with `match`"
                        .to_string()
                };
                self.type_error(
                    format!(
                        "'?' requires the enclosing function to return `Result` or `Option`, \
                         found '{}'{remedy}",
                        type_display(&return_ty)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
        };

        match (inner_name.as_str(), ret_name.as_str()) {
            ("Option", "Option") if inner_args.len() == 1 && ret_args.len() == 1 => {
                inner_args[0].clone()
            }
            ("Result", "Result") if inner_args.len() == 2 && ret_args.len() == 2 => {
                let inner_err = &inner_args[1];
                let ret_err = &ret_args[1];
                if inner_err == ret_err {
                    return inner_args[0].clone();
                }
                // `Err(1)?` in a function returning `Result[T, i32]`: the
                // literal is the error the function returns, so its type
                // fixes it (design.md §8 Literals, B-2026-11-08-44).
                if let Some((id, kind)) = self.unbound_literal_var(inner_err) {
                    if super::inference::literal_takes(kind, ret_err) {
                        self.env.substitutions.insert(id, ret_err.clone());
                        return inner_args[0].clone();
                    }
                }
                // Cross-error type: require `impl From[InnerErr] for RetErr`.
                let target_name = match ret_err {
                    Type::Named { name, .. } => name.clone(),
                    // `Ok(1)?`: nothing fixes the operand's error type, so
                    // it is an unsolved parameter, not a conversion to
                    // refuse (design.md § Type inference, B-2026-11-03-7).
                    _ if matches!(inner_err, Type::TypeParam(p)
                        if !self.type_param_in_scope(p)) =>
                    {
                        let shown = type_display(&inner_ty);
                        self.type_error(
                            format!(
                                "cannot infer type parameter '{}' of `{shown}`, this `?` \
                                 operand's type: nothing in the body fixes it (design.md \
                                 § Type inference); annotate the operand \
                                 (`let r: {} = ..; r?`)",
                                type_display(inner_err),
                                type_display(&Type::Named {
                                    name: "Result".to_string(),
                                    args: vec![inner_args[0].clone(), ret_err.clone()],
                                }),
                            ),
                            *span,
                            TypeErrorKind::CannotInferTypeParam,
                        );
                        return Type::Error;
                    }
                    _ => {
                        self.type_error(
                            format!(
                                "'?' cannot propagate error '{}' as '{}': target is not a named type",
                                type_display(inner_err),
                                type_display(ret_err)
                            ),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return Type::Error;
                    }
                };
                // Record the RESOLVED impl's dispatch segment, not the bare
                // target: two `impl From[X] for T` share the name `T.from`, and
                // handing the backends that name is what let them each pick a
                // different one (B-2026-08-27-1).
                let from_impl_span = self
                    .env
                    .find_from_impl(inner_err, &target_name, &[])
                    .map(|imp| imp.target_span);
                if let Some(target_span) = from_impl_span {
                    let seg = self.resolved_impl_dispatch_segment(target_span, &target_name);
                    self.question_conversions
                        .insert(SpanKey::from_span(span), seg);
                    // The conversion is a real call for effects (design.md
                    // §10, Results and propagation): `?` is an operator on
                    // a program impl, charged as one (B-2026-11-04-18).
                    self.record_operator_callee(span, format!("{target_name}.from"));
                    self.user_operator_calls
                        .insert(SpanKey::from_span(span), format!("{target_name}.from"));
                    return inner_args[0].clone();
                }
                // A blanket conversion the source lacks a bound of: name the
                // bound (`?` into an `AnyError` takes any `Error`).
                if let Some(bounds) = self.env.blanket_from_bounds(&target_name) {
                    self.type_error(
                        format!(
                            "'?' cannot convert error '{}' to '{}': '{}' does not implement `{}`, \
                             which `{}`'s `From` asks of the error it converts",
                            type_display(inner_err),
                            type_display(ret_err),
                            type_display(inner_err),
                            bounds.join(" + "),
                            target_name
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                self.type_error(
                    format!(
                        "'?' cannot convert error '{}' to '{}': no `impl From[{}] for {}` in scope",
                        type_display(inner_err),
                        type_display(ret_err),
                        type_display(inner_err),
                        target_name
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                Type::Error
            }
            // `?` on a `Result` in a function returning an `Option`
            // (B-2026-10-12-6, `i64.parse(s)?`): `.ok()?` drops the error.
            ("Result", "Option") => {
                let at = span.offset + span.length.saturating_sub(1);
                self.type_error_with_fix_it(
                    format!(
                        "'?' cannot mix `Result` and `Option`: operand is '{}', function \
                         returns '{}'; `.ok()?` turns the `Result` into an `Option` first",
                        type_display(&inner_ty),
                        type_display(&return_ty)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                    FixIt {
                        span: Span {
                            offset: at,
                            length: 0,
                            ..*span
                        },
                        replacement: ".ok()".to_string(),
                    },
                );
                Type::Error
            }
            ("Option", "Result") => {
                self.type_error(
                    format!(
                        "'?' cannot mix `Result` and `Option`: operand is '{}', function returns '{}'",
                        type_display(&inner_ty),
                        type_display(&return_ty)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                Type::Error
            }
            _ => {
                self.type_error(
                    format!(
                        "'?' requires operand and return type to be `Result` or `Option`, found '{}' and '{}'",
                        type_display(&inner_ty),
                        type_display(&return_ty)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                Type::Error
            }
        }
    }
    /// Whether an index expression's object is a collection carrying a
    /// `layout` block — i.e. one stored as struct-of-arrays.
    ///
    /// A layout is declared against the collection BINDING
    /// (`layout entities: Vec[Entity] { group pos { x, y } ... }`), so the
    /// object's root identifier is the name to match.
    pub(super) fn index_object_has_soa_layout(&self, object: &Expr) -> bool {
        let mut e = object;
        loop {
            match &e.kind {
                ExprKind::Identifier(n) => {
                    return self
                        .program
                        .items
                        .iter()
                        .any(|it| matches!(it, Item::LayoutDef(l) if l.name == *n));
                }
                ExprKind::FieldAccess { object, .. } | ExprKind::Index { object, .. } => {
                    e = object;
                }
                _ => return false,
            }
        }
    }

    /// Whether any `layout` block groups `Vec[<struct_name>]`.
    pub(super) fn struct_has_soa_layout(&self, struct_name: &str) -> bool {
        self.program.items.iter().any(|it| {
            let Item::LayoutDef(l) = it else { return false };
            let crate::ast::TypeKind::Path(p) = &l.collection_type.kind else {
                return false;
            };
            p.segments.len() == 1
                && p.segments[0] == "Vec"
                && p.generic_args.as_ref().is_some_and(|ga| {
                    ga.iter().any(|arg| match arg {
                        crate::ast::GenericArg::Type(t) => match &t.kind {
                            crate::ast::TypeKind::Path(ep) => {
                                ep.segments.len() == 1 && ep.segments[0] == *struct_name
                            }
                            _ => false,
                        },
                        _ => false,
                    })
                })
        })
    }
}

/// A named place or a projection of one: `x`, `self`, `x.f`, `x.0`,
/// `x[i]`, and any chain of those.
pub(super) fn is_named_place_projection(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Identifier(_) | ExprKind::SelfValue => true,
        ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. }
        | ExprKind::Index { object, .. } => is_named_place_projection(object),
        _ => false,
    }
}

/// A `Str` (a string view), or a borrow of one.
fn is_str_view(t: &Type) -> bool {
    let is_str = |t: &Type| matches!(t, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
    match t {
        Type::Ref(inner) => is_str(inner),
        t => is_str(t),
    }
}

/// The edit that appends `.to_string()` to `e`, where `e`'s end is known.
fn to_string_fix(e: &Expr) -> Option<FixIt> {
    let end = match &e.kind {
        ExprKind::MethodCall {
            args_close_span, ..
        } => args_close_span.offset + args_close_span.length,
        ExprKind::Identifier(_)
        | ExprKind::FieldAccess { .. }
        | ExprKind::Index { .. }
        | ExprKind::TupleIndex { .. }
        | ExprKind::Call { .. } => e.span.offset + e.span.length,
        _ => return None,
    };
    Some(FixIt {
        span: Span {
            offset: end,
            length: 0,
            ..e.span
        },
        replacement: ".to_string()".to_string(),
    })
}

/// B-2026-11-03-12 — whether `e`'s type is fixed by `e` itself rather than by
/// the context it sits in. An unsuffixed literal (or an `if` / `match` /
/// block whose arms are literals) adapts to the other operand, so a cast on
/// that other operand is what typed it. Conservative: anything unlisted
/// counts as context-typed, which only costs a missed lint.
fn operand_fixes_own_type(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Integer(_, suffix) => suffix.is_some(),
        ExprKind::Float(_, suffix) => suffix.is_some(),
        ExprKind::ByteLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::Identifier(_)
        | ExprKind::Path { .. }
        | ExprKind::SelfValue
        | ExprKind::FieldAccess { .. }
        | ExprKind::TupleIndex { .. }
        | ExprKind::Index { .. }
        | ExprKind::Call { .. }
        | ExprKind::Cast { .. } => true,
        ExprKind::MethodCall { object, .. } => operand_fixes_own_type(object),
        ExprKind::Unary { operand, .. } => operand_fixes_own_type(operand),
        ExprKind::Binary { op, left, right } => match op {
            BinOp::Shl | BinOp::Shr => operand_fixes_own_type(left),
            _ => operand_fixes_own_type(left) || operand_fixes_own_type(right),
        },
        _ => false,
    }
}

/// An unsuffixed numeric literal, negated or not, or an operator tree of
/// them: the literal is written where it is used (B-2026-11-07-3).
fn is_literal_tree(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Integer(_, None) | ExprKind::Float(_, None) => true,
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => is_literal_tree(operand),
        ExprKind::Binary { left, right, .. } => is_literal_tree(left) && is_literal_tree(right),
        _ => false,
    }
}

impl super::TypeChecker<'_> {
    /// A `ref` of a temporary (design.md § References; core-semantics.md
    /// §5.5): `let v_src = <temp>;` goes before the statement, and the
    /// borrow is taken of that binding.
    fn ref_of_temporary_error(&mut self, operand: &Expr, span: &Span) {
        let message = "a reference to a temporary outlives its statement \
             (core-semantics.md §5.5): `ref` borrows a temporary that is dropped at \
             the `;`, and there is no temporary lifetime extension. Bind the \
             temporary to a variable first"
            .to_string();
        // Run-fatal, as the operand refusal it replaces is: `karac run`
        // must not execute it (E0283).
        self.type_error(message, *span, TypeErrorKind::RefOperandUnsupported);
        let Some(stmt) = self.current_stmt else {
            return;
        };
        if stmt.offset > operand.span.offset {
            return;
        }
        let text = crate::formatter::render_expr(operand);
        if text.contains('\n') {
            return;
        }
        let stem = match &operand.kind {
            ExprKind::Call { callee, .. } => match &callee.kind {
                ExprKind::Identifier(n) => Some(n.clone()),
                ExprKind::Path { segments, .. } => segments.last().cloned(),
                _ => None,
            },
            ExprKind::MethodCall { method, .. } => Some(method.clone()),
            _ => None,
        };
        // A method call's own span is its receiver's; it ends at its `)`.
        let end = match &operand.kind {
            ExprKind::MethodCall {
                args_close_span, ..
            } if args_close_span.length > 0 => args_close_span.offset + args_close_span.length,
            _ => operand.span.offset + operand.span.length,
        };
        // `make_value()` binds `value`, `s.to_uppercase()` binds `uppercase`.
        let fresh = match stem {
            Some(s) => ["make_", "get_", "to_", "new_", "build_", "create_"]
                .iter()
                .find_map(|p| s.strip_prefix(p).filter(|r| !r.is_empty()))
                .map_or_else(|| format!("{s}_value"), str::to_string),
            None => "value".to_string(),
        };
        self.error_fix_diffs.insert(
            SpanKey::from_span(span),
            vec![
                crate::resolver::TextEdit {
                    offset: stmt.offset,
                    length: 0,
                    replacement: format!(
                        "let {fresh} = {text};\n{}",
                        " ".repeat(stmt.column.saturating_sub(1))
                    ),
                },
                crate::resolver::TextEdit {
                    offset: span.offset,
                    length: end.saturating_sub(span.offset),
                    replacement: format!("ref {fresh}"),
                },
            ],
        );
    }
}

impl super::TypeChecker<'_> {
    /// `<` / `<=` / `>` / `>=` on a struct, enum or distinct type with no
    /// ordering. The `#[derive(PartialOrd)]` the message names is attached as
    /// the edit `karac fix` applies, where it compiles as written, as `==`'s
    /// `PartialEq` derive is (B-2026-11-16-301).
    fn report_partial_ord_missing(&mut self, cmp_left: &Type, span: Span) {
        // B-2026-08-25-30 — the `PartialOrd` sibling of the `PartialEq`
        // correction: the guard is `type_supports_partial_ord` and
        // `#[derive(PartialOrd)]` alone compiles, on a struct/enum and on a
        // distinct type alike.
        if let Some(msg) = self
            .comparison_impl_written_but_undispatched(cmp_left, false)
            .or_else(|| self.ordering_unsupported_because_generic(cmp_left))
        {
            self.type_error(msg, span, TypeErrorKind::InvalidBinaryOp);
            return;
        }
        if !self.program_declares(cmp_left) {
            // A library or built-in type takes no derive from the program
            // (B-2026-11-08-82).
            let msg = format!(
                "type '{}' does not implement PartialOrd, so <, <=, > and >= do not apply to it",
                type_display(cmp_left)
            );
            self.type_error(msg, span, TypeErrorKind::InvalidBinaryOp);
            return;
        }
        let msg = format!(
            "type '{}' does not implement PartialOrd; add #[derive(PartialOrd)] to use <, <=, >, or >=",
            type_display(cmp_left)
        );
        match self.partial_ord_derive_fix(cmp_left) {
            Some(fix) => {
                self.type_error_with_fix_it(msg, span, TypeErrorKind::InvalidBinaryOp, fix)
            }
            None => self.type_error(msg, span, TypeErrorKind::InvalidBinaryOp),
        }
    }
}
