//! `nil_coalesce_arithmetic`: `m.get(k) ?? 0 + 1`, the count idiom written
//! as Python's `d.get(k, 0) + 1`. `??` binds loosest of all (design.md § `?`
//! and `??`), so it is `m.get(k) ?? (0 + 1)`: the `+ 1` lands on the
//! fallback, every present key keeps its value, and the program checks clean
//! and counts 1 forever (B-2026-12-02-205, kata 2902).
//!
//! The lint fires when the wrapper's payload is a number and the fallback is
//! an unparenthesized `+ - * / %` whose leftmost operand is a number
//! literal: the shape where the arithmetic reads as applying to the
//! unwrapped value. A `??` whose fallback starts with a name or a call is
//! left alone. The fix closes the parentheses after that operand,
//! `(m.get(k) ?? 0) + 1`; parentheses written around the fallback,
//! `a ?? (b + c)`, keep the other reading and silence it.

use super::types::is_numeric;
use super::types::Type;
use crate::ast::{BinOp, Expr, ExprKind, UnaryOp};
use crate::resolver::{SpanKey, TextEdit};
use crate::token::Span;

impl<'a> super::TypeChecker<'a> {
    /// Report `left ?? right` (spanning `span`) when `right` is arithmetic
    /// the author meant to apply to the unwrapped `payload`.
    pub(super) fn lint_nil_coalesce_arithmetic(
        &mut self,
        left: &Expr,
        right: &Expr,
        payload: &Type,
        span: &Span,
    ) {
        let parenthesized = |e: &Expr| {
            self.program
                .paren_starts
                .contains_key(&SpanKey::from_span(&e.span))
        };
        let arith = |op: &BinOp| match op {
            BinOp::Add => Some("+"),
            BinOp::Sub => Some("-"),
            BinOp::Mul => Some("*"),
            BinOp::Div => Some("/"),
            BinOp::Mod => Some("%"),
            _ => None,
        };
        if parenthesized(right) {
            return;
        }
        // The operand `??` takes as its fallback is the leftmost leaf of the
        // arithmetic, `0` in `0 + 1 * 2` and in `0 * 2 + 1`; the operator
        // named is the one written right after it.
        let mut first = right;
        let mut sym = None;
        while let ExprKind::Binary { op, left: l, .. } = &first.kind {
            let Some(s) = arith(op) else { break };
            if parenthesized(first) && !std::ptr::eq(first, right) {
                return;
            }
            sym = Some(s);
            first = l;
        }
        let Some(sym) = sym else { return };
        if parenthesized(first) {
            return;
        }
        // A literal: the default a count or a sum starts from. A name there
        // (`a ?? n + 1`) can as well be a fallback computed from `n`, so it
        // is left alone.
        let plain = match &first.kind {
            ExprKind::Integer(..) | ExprKind::Float(..) => true,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => matches!(operand.kind, ExprKind::Integer(..) | ExprKind::Float(..)),
            _ => false,
        };
        // `a ?? 0 - 7` is how a negative fallback is written out (kata 285's
        // differential: Python's `c if c is not None else -7`), not a
        // subtraction from the value.
        let zero_minus = sym == "-" && matches!(first.kind, ExprKind::Integer(0, _));
        if !plain || zero_minus {
            return;
        }
        let payload = super::inference::resolve_type_var_top(payload, &self.env.substitutions);
        let payload = match &payload {
            Type::Ref(v) | Type::MutRef(v) => (**v).clone(),
            t => t.clone(),
        };
        if !is_numeric(&payload) {
            return;
        }
        let open = self.written_start(left);
        let close = first.span.offset + first.span.length;
        self.error_fix_diffs.insert(
            SpanKey::from_span(span),
            vec![
                TextEdit {
                    offset: open,
                    length: 0,
                    replacement: "(".to_string(),
                },
                TextEdit {
                    offset: close,
                    length: 0,
                    replacement: ")".to_string(),
                },
            ],
        );
        // Assignment forms infer the right-hand side more than once, so
        // this same `??` site can be visited repeatedly (B-2027-01-01-3).
        // The fix edits above are keyed by span and idempotent; the
        // diagnostic is not, so emit it only for the first visit. Under
        // `allow`/`expect` no entry is recorded and a repeat visit stays
        // silent through the same level handling.
        let already_reported = self.warnings.iter().chain(self.errors.iter()).any(|entry| {
            entry.lint_name.as_deref() == Some("nil_coalesce_arithmetic")
                && entry.span.offset == span.offset
                && entry.span.length == span.length
        });
        if already_reported {
            return;
        }
        self.type_lint_warning(
            format!(
                "`??` binds more loosely than `{sym}`: `a ?? b {sym} c` is \
                 `a ?? (b {sym} c)`, so the `{sym}` applies only to the fallback, \
                 not to the value `a` holds; write `(a ?? b) {sym} c` to apply it \
                 to the result, or `a ?? (b {sym} c)` to keep this reading"
            ),
            *span,
            super::TypeErrorKind::StyleLint,
            "nil_coalesce_arithmetic",
        );
    }
}
