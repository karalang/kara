//! Pattern checking, refutability, exhaustiveness, and the
//! pattern-aware control-flow forms (`if let`, `match`).
//!
//! Houses `check_pattern_against` (structural pattern checker with
//! scrutinee-mode propagation), `bind_pattern_types` (binding
//! collector), `is_irrefutable_pattern` / `is_irrefutable_param_pattern`
//! / `check_param_irrefutable` (refutability checks),
//! `check_exhaustiveness` (the match-arm coverage algorithm), and the
//! top-level `check_if_against` / `check_if_let_against` /
//! `check_match_against` / `infer_match` drivers.

use crate::ast::*;
use crate::resolver::SpanKey;
use crate::token::Span;
use std::collections::HashMap;

use super::inference::{find_unbound_type_param, resolve_type_vars, substitute_type_params};
use super::types::{
    strip_refinement, type_display, ConstArg, ConstVarId, DimArg, FloatSize, IntSize,
    ScrutineeMode, SubstValue, Type, TypeVarId, UIntSize, VariantTypeInfo,
};
use super::TypeErrorKind;

/// Canonical surface name for a sub-64-bit integer / `char` payload
/// binding, or `None` for everything else (width-64 ints, floats,
/// aggregates, named types). Recorded in `pattern_binding_types` so
/// codegen's `reconstruct_payload_value` narrows the i64 payload word
/// back to the binding's real width — the integer analogue of the
/// `bool` → i1 narrowing. Width-64 ints (`i64`/`u64`/`usize`) and the
/// 128-bit widths are intentionally excluded: the former need no trunc
/// from the i64 word, and the latter aren't single-word payloads.
fn narrow_int_surface_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Int(IntSize::I8) => Some("i8".to_string()),
        Type::Int(IntSize::I16) => Some("i16".to_string()),
        Type::Int(IntSize::I32) => Some("i32".to_string()),
        Type::UInt(UIntSize::U8) => Some("u8".to_string()),
        Type::UInt(UIntSize::U16) => Some("u16".to_string()),
        Type::UInt(UIntSize::U32) => Some("u32".to_string()),
        Type::Char => Some("char".to_string()),
        _ => None,
    }
}

/// Surface name for a float-typed pattern binding. Recorded so codegen
/// bitcasts the i64 payload word back to the float and tracks the binding as
/// float (not i64) — without it, enum float payloads (`Option[f64]`, the
/// lexer's `Token::Float(f64, …)`) bind/print as raw integer bits.
fn float_surface_name(ty: &Type) -> Option<String> {
    match ty {
        // f16/bf16 included (B-2026-07-20-12): without a recorded surface
        // name, an f16 enum-payload binding stayed a raw i64 word at codegen
        // and arithmetic on it read the bit pattern as an integer VALUE.
        Type::Float(FloatSize::F16) => Some("f16".to_string()),
        Type::Float(FloatSize::BF16) => Some("bf16".to_string()),
        Type::Float(FloatSize::F32) => Some("f32".to_string()),
        Type::Float(FloatSize::F64) => Some("f64".to_string()),
        _ => None,
    }
}

/// Map an integer-literal suffix to its concrete `Type` for range-bound
/// type-matching. `None` (no suffix) returns `None` so the bound's width
/// defers to the other bound / scrutinee.
fn int_suffix_to_type(sfx: &Option<crate::token::IntSuffix>) -> Option<Type> {
    use crate::token::IntSuffix as S;
    Some(match sfx.as_ref()? {
        S::I8 => Type::Int(IntSize::I8),
        S::I16 => Type::Int(IntSize::I16),
        S::I32 => Type::Int(IntSize::I32),
        S::I64 => Type::Int(IntSize::I64),
        S::I128 => Type::Int(IntSize::I128),
        S::U8 => Type::UInt(UIntSize::U8),
        S::U16 => Type::UInt(UIntSize::U16),
        S::U32 => Type::UInt(UIntSize::U32),
        S::U64 => Type::UInt(UIntSize::U64),
        S::U128 => Type::UInt(UIntSize::U128),
        S::Usize => Type::UInt(UIntSize::Usize),
        S::Isize => Type::Int(IntSize::Isize),
    })
}

/// True when two resolved range bounds have incompatible types: a
/// char-vs-integer family mismatch, or two *explicitly*-typed integer
/// bounds of differing width. A suffix-less integer literal
/// (`explicit == false`) adopts the other bound's width and never
/// conflicts. Each tuple is `(value, type, explicit_width)` as produced
/// by `resolve_range_bound_value`.
fn range_bounds_type_conflict(a: &(i128, Type, bool), b: &(i128, Type, bool)) -> bool {
    let a_char = matches!(a.1, Type::Char);
    let b_char = matches!(b.1, Type::Char);
    if a_char != b_char {
        return true; // char vs integer
    }
    if a_char {
        return false; // both char
    }
    // Both integer: conflict only when both carry an explicit width and
    // those widths differ.
    a.2 && b.2 && a.1 != b.1
}

impl<'a> super::TypeChecker<'a> {
    /// Check-mode form of `if`. Threads `expected` into both branches so
    /// closures and other check-sensitive shapes inside arms see the
    /// target type. The condition is still synthesized + asserted Bool.
    /// When the `else` branch is missing, the expected type must accept
    /// `Unit` (the synth path's behavior); we delegate to
    /// `check_assignable` for that diagnostic so the message is uniform
    /// with non-branching cases.
    /// The type of a branching expression whose arms were each checked
    /// against the expected type: the join of the arms that do not diverge.
    /// The join and not the first arm, because an arm can satisfy a
    /// partly-unknown expectation without pinning it: `None` against
    /// `Option[U]` leaves `U` open where a later `Some(w)` fills it.
    ///
    /// Arms that joined only by each widening to a concrete expectation
    /// (`if c < 128 { c } else { 65533 }` against `i64`, `c: u8`) have the
    /// expectation's type: the first arm's `u8` made the `if` a `u8` that
    /// the `65533` was stored into, and it ran as 253 (B-2026-11-12-6).
    fn join_checked_arms(&self, arms: impl IntoIterator<Item = Type>, expected: &Type) -> Type {
        let mut out: Option<Type> = None;
        for t in arms.into_iter().filter(|t| *t != Type::Never) {
            out = Some(match out {
                None => t,
                Some(acc) => match self.join_branch_types(&acc, &t) {
                    Some(joined) => joined,
                    None if super::exprs::expectation_is_concrete(expected) => expected.clone(),
                    None => acc,
                },
            });
        }
        out.unwrap_or(Type::Never)
    }

    pub(super) fn check_if_against(
        &mut self,
        condition: &Expr,
        then_block: &Block,
        else_branch: Option<&Expr>,
        expected: &Type,
        span: &Span,
    ) -> Type {
        // B-2026-09-23-2: a borrowed bool reads as its value here.
        let cond_ty = super::expr_ops::deref_bool_scalar(self.infer_expr(condition));
        if cond_ty != Type::Bool && cond_ty != Type::Error {
            self.condition_not_bool("condition", &cond_ty, condition.span);
        }
        let then_ty = self.check_block_against(then_block, expected);
        if let Some(else_expr) = else_branch {
            let else_ty = self.check_expr(else_expr, expected);
            // Each branch's check_expr already reported a TypeMismatch
            // against `expected` if it didn't comply; no need to re-check
            // cross-branch compatibility (it's transitive through expected).
            // Pick a non-Never type as the recorded result.
            let result_ty = self.join_checked_arms([then_ty, else_ty], expected);
            self.record_expr_type(span, &result_ty);
            result_ty
        } else {
            // No else: the if returns Unit. Surface the standard
            // assignability diagnostic if the caller expected non-Unit.
            self.check_assignable(expected, &Type::Unit, *span);
            self.record_expr_type(span, &Type::Unit);
            Type::Unit
        }
    }

    /// Check-mode form of `if let`. Same shape as `check_if_against`
    /// but binds the pattern's variables in the then-block scope before
    /// checking it. Pattern type-checking against the value's type is
    /// deferred to the synthesis-mode `infer_expr` arm — we mirror its
    /// current behavior (synth value, no pattern type check) so this
    /// slice doesn't change diagnostics around irrefutable-let.
    pub(super) fn check_if_let_against(
        &mut self,
        pattern: &Pattern,
        value: &Expr,
        then_block: &Block,
        else_branch: Option<&Expr>,
        expected: &Type,
        span: &Span,
    ) -> Type {
        let scrut_ty = self.infer_expr(value);
        // Mirror `infer_if_let`'s pattern binding so the then-block sees
        // the pattern's bindings with their scrutinee-derived types.
        let (mode, dispatch_ty) = ScrutineeMode::classify(&scrut_ty);
        let dispatch_ty = dispatch_ty.clone();
        self.local_scope.push();
        // B-2026-09-13-14 — publish the then-block for the duration of the
        // pattern check, exactly as `infer_if_let` does. The mirror this
        // function's comment above claims was incomplete: a consumption-gated
        // pattern rule asks "what does the binding's SCOPE do with it", and
        // for an `if let` that scope is the then-block, reachable only through
        // this channel. Without it `partial_move_of_drop_enum` fell to its
        // no-scope-to-consult leg, which answers "consumed" unconditionally —
        // so `if let E.A(r) = self { return r.id; }` read as a payload MOVE
        // when it is a scalar field READ, and the identical `match` and
        // `while let` spellings (whose sites do set this) were correctly
        // silent. CHECK position is the one that mattered: a method whose body
        // is `if let … else …` against a declared return type lands here, and
        // that is the mainstream spelling, which is why the infer-side fix
        // alone left the misfire in place.
        let prev_blk = self
            .current_arm_body_block
            .replace(std::rc::Rc::new(then_block.clone()));
        // B-2026-09-16-24 — see `reject_partial_move_variant_pattern`.
        let scrut_bp = self.projection_rooted_in_borrow(value);
        let scrut_core = self.scrutinee_core_borrowed(value);
        let scrut_ms = self.lib_mut_self_scrutinee(value);
        let scrut_cv = self.lib_clone_view_scrutinee(value);
        let prev_cv = std::mem::replace(&mut self.current_scrutinee_clone_view, scrut_cv);
        let prev_ms = std::mem::replace(&mut self.current_scrutinee_mut_self, scrut_ms);
        let prev_core = std::mem::replace(&mut self.current_scrutinee_core_borrowed, scrut_core);
        let prev_bp = std::mem::replace(&mut self.current_scrutinee_borrow_projection, scrut_bp);
        self.check_scrutinee_pattern(pattern, &dispatch_ty, mode, value);
        self.warn_irrefutable_let(pattern, &dispatch_ty, LetForm::If);
        self.current_scrutinee_borrow_projection = prev_bp;
        self.current_scrutinee_core_borrowed = prev_core;
        self.current_scrutinee_mut_self = prev_ms;
        self.current_scrutinee_clone_view = prev_cv;
        self.current_arm_body_block = prev_blk;
        // B-2026-09-06-14 — see `arm_materializes_scrutinee_copy`.
        if self.block_materializes_scrutinee_copy(pattern, then_block) {
            self.warn_scrutinee_projection_copy(value, &scrut_ty);
        }
        let then_ty = self.check_block_against(then_block, expected);
        self.local_scope.pop();
        if let Some(else_expr) = else_branch {
            let else_ty = self.check_expr(else_expr, expected);
            let result_ty = self.join_checked_arms([then_ty, else_ty], expected);
            self.record_expr_type(span, &result_ty);
            result_ty
        } else {
            self.check_assignable(expected, &Type::Unit, *span);
            self.record_expr_type(span, &Type::Unit);
            Type::Unit
        }
    }

    /// Check-mode form of `match`. Each arm body is checked against
    /// `expected`. Mirrors `infer_match` for scrutinee/guard/pattern
    /// machinery and exhaustiveness; only the arm-body inference is
    /// replaced with check-mode dispatch. Per-arm assignability
    /// diagnostics from `check_expr` replace the synth path's aggregate
    /// `BranchTypeMismatch` (more specific — points at the offending
    /// arm rather than the whole match).
    pub(super) fn check_match_against(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        expected: &Type,
        span: &Span,
    ) -> Type {
        let scrut_ty = self.infer_expr(scrutinee);
        let scrut_ty = self.freshen_scrutinee(scrutinee, scrut_ty);
        let scrut_ty = self.scrutinee_typed_by_arm_variants(scrut_ty, arms);
        let (mode, dispatch_ty) = ScrutineeMode::classify(&scrut_ty);
        let dispatch_ty = dispatch_ty.clone();
        // B-2026-08-31-3 — the CHECK-position twin of `infer_match`'s gate, and
        // it is not optional: a `match` in TAIL position (the last statement of
        // a function, an arm body, a `let` initializer) comes through here and
        // never touches `infer_match` at all. The rule fired on
        // `match v[0] { .. } println("end");` and stayed silent on the same
        // program with the trailing `println` removed, which is exactly this
        // split and nothing about the shape being checked.
        let scrut_borrows_an_element =
            self.index_read_names_a_borrowed_element(scrutinee, &dispatch_ty);
        let mut arm_types: Vec<Type> = Vec::new();
        let mut scrutinee_mismatch = false;
        let mut materializes = false;
        for arm in arms {
            self.local_scope.push();
            let errs_before = self.errors.len();
            let prev_arm_body = self
                .current_arm_body
                .replace(std::rc::Rc::new(arm.body.clone()));
            // B-2026-09-16-24 — see `reject_partial_move_variant_pattern`.
            let scrut_bp = self.projection_rooted_in_borrow(scrutinee);
            let scrut_core = self.scrutinee_core_borrowed(scrutinee);
            let scrut_ms = self.lib_mut_self_scrutinee(scrutinee);
            let scrut_cv = self.lib_clone_view_scrutinee(scrutinee);
            let prev_cv = std::mem::replace(&mut self.current_scrutinee_clone_view, scrut_cv);
            let prev_ms = std::mem::replace(&mut self.current_scrutinee_mut_self, scrut_ms);
            let prev_core =
                std::mem::replace(&mut self.current_scrutinee_core_borrowed, scrut_core);
            let prev_bp =
                std::mem::replace(&mut self.current_scrutinee_borrow_projection, scrut_bp);
            self.check_scrutinee_pattern(&arm.pattern, &dispatch_ty, mode, scrutinee);
            self.current_scrutinee_borrow_projection = prev_bp;
            self.current_scrutinee_core_borrowed = prev_core;
            self.current_scrutinee_mut_self = prev_ms;
            self.current_scrutinee_clone_view = prev_cv;
            self.current_arm_body = prev_arm_body;
            materializes |= self.arm_materializes_scrutinee_copy(arm);
            scrutinee_mismatch |= self.errors[errs_before..]
                .iter()
                .any(|e| e.kind == TypeErrorKind::PatternScrutineeMismatch);
            if let Some(guard) = &arm.guard {
                // B-2026-09-23-2: a borrowed bool reads as its value here.
                let guard_ty = super::expr_ops::deref_bool_scalar(self.infer_expr(guard));
                if guard_ty != Type::Bool && guard_ty != Type::Error {
                    self.condition_not_bool("match guard", &guard_ty, guard.span);
                }
            }
            let arm_ty = self.check_expr(&arm.body, expected);
            // B-2026-09-03-20 — a BARE arm body (`0 => w.r`) is the match's
            // value without ever being a block, so `check_block_against`'s tail
            // hook never sees it. The braced spelling reaches this same site
            // with a Block body and is covered there instead; both are the same
            // value position and must answer alike.
            self.warn_partial_move_of_drop_struct(&arm.body, expected);
            self.note_view_tail(&arm.body);
            // v2 core §3.7: a bare arm body that hands back a `ref`
            // binding moves out of a borrow (a braced body's tail is checked
            // by the block).
            if self.cli_lint_overrides.strict_core && !matches!(arm.body.kind, ExprKind::Block(_)) {
                self.warn_borrow_projection_copy(&arm.body, expected);
            }
            self.note_ref_result(&arm.body);
            if scrut_borrows_an_element {
                self.reject_consuming_arm_binding_out_of_index(&dispatch_ty, arm);
            }
            arm_types.push(arm_ty);
            self.local_scope.pop();
        }
        // B-2026-09-06-14 — see `arm_materializes_scrutinee_copy`.
        if materializes {
            self.warn_scrutinee_projection_copy(scrutinee, &scrut_ty);
        }
        // A variant-pattern/scrutinee mismatch already poisons the match; the
        // scrutinee isn't the enum the arms destructure, so a follow-on
        // "non-exhaustive match" would be redundant and misleading
        // (B-2026-07-17-6).
        //
        // `dispatch_ty`, NOT `scrut_ty` — the same peeled type the arms above
        // were checked against (B-2026-08-15-11). See `infer_match`'s twin.
        if !scrutinee_mismatch {
            // Resolved after the arms: an arm's tuple pattern may have typed
            // a payload the scrutinee left open (`Some((first, _))` over a
            // `fold` seeded with `None`, kata 3115, B-2026-12-04-76).
            let dispatch_ty = self.resolved_now(&dispatch_ty);
            self.check_exhaustiveness(&dispatch_ty, arms, *span);
        }
        let result_ty = self.join_checked_arms(arm_types, expected);
        self.record_expr_type(span, &result_ty);
        result_ty
    }

    /// B-2026-08-31-3 — reject an arm binding that is CONSUMED out of a `v[i]`
    /// scrutinee.
    ///
    /// design.md § The index operator: "`v[i]` evaluates to `ref T` ... an index
    /// expression *produces a borrow*, not a value", and § Match Arm Binding
    /// Modes: "If the scrutinee is a `ref T` borrow ... **no arm binding may
    /// consume a field**." Put together, `match v[0] { E.A(r) => eat(r) }` moves
    /// the element's payload out of a container that still owns it -- the same
    /// program `let t = v[0]` is already rejected for, one level up.
    ///
    /// WHY REJECT RATHER THAN PICK A BACKEND. Both backends accepted it and
    /// improvised: the compiled ones treat the arm binding as a move and run the
    /// payload's `Drop` body TWICE (once in the callee, once in the container's
    /// element walk at the vector's death), the interpreter hands the callee a
    /// view and runs it once. That is not a defect to arbitrate -- it is
    /// design.md's own argument for the sibling rule, verbatim: "That
    /// disagreement was not a backend defect to arbitrate -- it was a program
    /// the language never sanctioned, and each backend had filled the gap in
    /// good faith."
    ///
    /// The gate is [`TypeChecker::index_read_names_a_borrowed_element`], shared
    /// with `reject_index_move_non_copy`, so every exemption that rule carries
    /// -- a range slice, an SoA layout, a `shared` handle, a function value, a
    /// `Copy` element -- is an exemption here. A shape that is not a move one
    /// level up is not a move here either.
    ///
    /// CONSUMPTION is `binding_use::binding_only_read_through`'s complement: a
    /// binding is fine while every occurrence is a projection, a method
    /// receiver, or a write through one of those, and is consumed the moment it
    /// appears as a bare value -- a call argument, a `let` right-hand side, an
    /// aggregate element, a returned or tail value. A binding used only as a
    /// NESTED match scrutinee is admitted too: that is a read, and its own arms
    /// answer this question for themselves.
    ///
    /// The fix-its are the ones that exist. Reading in place needs no change;
    /// taking the element OUT of the container first (`v.remove(i)`, `v.pop()`)
    /// makes the move legal by making the container smaller; and `.clone()` is
    /// offered only when the element type has one, following the sibling's rule
    /// that a fix-it which does not exist is not a fix-it.
    /// B-2026-08-31-3 — the arm bindings that are CONSUMED, per design.md's
    /// use-predicate table.
    ///
    /// Free rather than a method so its callee-mode oracle borrows the
    /// signature map alone; the caller needs `&mut self` for the diagnostics it
    /// emits afterwards.
    fn consuming_arm_bindings(
        functions: &rustc_hash::FxHashMap<String, super::env::FunctionSig>,
        arm: &MatchArm,
    ) -> Vec<String> {
        let borrows = |callee: &Expr, idx: usize| -> bool {
            let ExprKind::Identifier(fname) = &callee.kind else {
                return true;
            };
            match functions.get(fname.as_str()) {
                Some(sig) => sig
                    .params
                    .get(idx)
                    .is_none_or(|p| matches!(p, Type::Ref(_) | Type::MutRef(_))),
                None => true,
            }
        };
        crate::cfg::pattern_bindings(&arm.pattern)
            .into_iter()
            .filter(|name| name != "_")
            .filter(|name| {
                !crate::binding_use::binding_only_read_through_borrow_aware(
                    name, &arm.body, &borrows,
                ) && !crate::binding_use::binding_only_nested_match_scrutinee(name, &arm.body)
            })
            .collect()
    }

    fn reject_consuming_arm_binding_out_of_index(&mut self, scrut_ty: &Type, arm: &MatchArm) {
        // v2 core §4.6 (B-2026-10-15-7): over a borrowed place every
        // non-`Copy` binding is a `ref`, decided by the pattern and never by
        // how the arm uses it, and a move of one is the core's own
        // "it borrows its value" error. This use classifier counted `==` and
        // format holes as consumption.
        if self.cli_lint_overrides.strict_core {
            return;
        }
        // The scrutinee's clone-ability, because `v[i].clone()` is the fix-it
        // being offered -- the binding's own type is not what the programmer
        // would write `.clone()` on.
        let clone_hint = if self.type_supports_clone(scrut_ty) {
            ", or match on an independent copy (`v[i].clone()`)"
        } else {
            " (no `.clone()` is offered: this element type does not have one)"
        };
        // design.md's use-predicate table, not the mode-BLIND walk: "`f(v)`
        // where `f`'s parameter is declared `ref` or `mut ref` | read". Without
        // it `println(s)` -- the single most common thing an arm does with a
        // payload -- reads as a consume and the rule rejects correct code.
        //
        // A callee this cannot resolve answers "borrows", so the rule stays
        // silent on any shape it cannot see through. That is the safe direction
        // for a hard error: an under-fire leaves today's divergence in place,
        // an over-fire rejects a working program.
        //
        // Computed by a FREE function taking only the signature map, so the
        // oracle closure never captures `self` — a `&dyn Fn` that did would tie
        // its lifetime to the `&mut self` the diagnostics below need.
        let offenders = Self::consuming_arm_bindings(&self.env.functions, arm);
        for name in offenders {
            // The BINDING's type, not the scrutinee's. Consuming a `Copy`
            // payload out of a borrowed enum copies it and leaves the container
            // whole -- `match program[pc] { Push(n) => stack.push(n) }` over
            // `Push(i64)` moves nothing. Gating on the scrutinee alone rejected
            // that, and `examples/vm.kara` caught it on the first run.
            let Some(binding_ty) = self.local_scope.lookup(&name).cloned() else {
                continue;
            };
            if !self.type_cannot_leave_a_borrowed_place(&binding_ty) {
                continue;
            }
            self.type_error(
                format!(
                    "error[E_INDEX_MOVE_NON_COPY]: cannot move out of an index \
                     expression: this arm consumes `{name}`, which names a value inside \
                     `v[i]` -- and `v[i]` evaluates to `ref T`, so consuming it moves the \
                     element out of a container that cannot represent the hole. Read \
                     `{name}` in place, or take the element out of the container first \
                     (`v.remove(i)`, `v.pop()`){clone_hint}"
                ),
                arm.pattern.span,
                TypeErrorKind::IndexMoveNonCopy,
            );
        }
    }

    /// B-2026-09-06-14 — the `match` spelling of the read W0299
    /// `borrow_projection_copy` reports on `let e = h.e`. A scrutinee that
    /// projects off a borrow binds VIEWS in a read-only arm (measured: one
    /// `Drop` body on every backend for `E.A(r) => { return r.id; }`), and
    /// the copy the warning describes happens where an arm MATERIALIZES a
    /// binding — moves it whole (`let m = r`, `return r`, `v.push(r)`), moves
    /// a non-`Copy` projection of it, or passes it by value to a function —
    /// at which point the copy is an independent owner whose bodies run a
    /// second time. So the warning is per ARM, decided with the arm's
    /// bindings in scope so their types are known (`consume_class::
    /// binding_materialized` carries the typed `Copy` test), and emitted once
    /// per `match`. Called from BOTH `infer_match` and `check_match_against`:
    /// a `match` in tail position comes through the check-position twin and
    /// never touches `infer_match` — the B-2026-08-31-3 split, which is where
    /// the first draft of this went silent.
    pub(super) fn arm_materializes_scrutinee_copy(&self, arm: &MatchArm) -> bool {
        let copy_read = |e: &Expr| self.place_read_is_copy(e);
        arm.pattern.binding_names().iter().any(|n| {
            crate::consume_class::binding_materialized(n, &arm.body, &copy_read)
                || arm
                    .guard
                    .as_ref()
                    .is_some_and(|g| crate::consume_class::binding_materialized(n, g, &copy_read))
        })
    }

    /// `if let` / `while let` sibling of
    /// [`Self::arm_materializes_scrutinee_copy`]: one pattern, one block, the
    /// bindings in scope.
    pub(super) fn block_materializes_scrutinee_copy(
        &self,
        pattern: &Pattern,
        block: &Block,
    ) -> bool {
        let copy_read = |e: &Expr| self.place_read_is_copy(e);
        pattern
            .binding_names()
            .iter()
            .any(|n| crate::consume_class::binding_materialized_block(n, block, &copy_read))
    }

    /// Is reading the place `e` (a pattern binding, or a field / tuple
    /// projection chain rooted at one) a plain copy of a word rather than a
    /// materialization — `Copy`-typed, an RC retain, a borrow, a function
    /// value? Answers `false` when the place's type cannot be read off the
    /// binding's scope entry, so an unknown shape falls back to the
    /// classifier's own verdict.
    fn place_read_is_copy(&self, e: &Expr) -> bool {
        let Some(ty) = self.place_type_rooted_at_binding(e) else {
            return false;
        };
        self.is_copy_type_during_check(&ty)
            || self.copy_is_only_an_rc_retain(&ty)
            || matches!(ty, Type::Ref(_) | Type::MutRef(_) | Type::Function { .. })
    }

    /// The type of a place expression rooted at an in-scope binding, read off
    /// the scope entry and the struct table — no inference, no diagnostics.
    /// `None` for any shape this does not model (a call, an index, an
    /// unknown field).
    fn place_type_rooted_at_binding(&self, e: &Expr) -> Option<Type> {
        match &e.kind {
            ExprKind::Identifier(n) => self.local_scope.lookup(n.as_str()).cloned(),
            ExprKind::FieldAccess { object, field } => {
                let obj_ty = self.place_type_rooted_at_binding(object)?;
                let struct_name = match &obj_ty {
                    Type::Named { name, .. } | Type::Shared(name) => name.as_str(),
                    Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                        Type::Named { name, .. } | Type::Shared(name) => name.as_str(),
                        _ => return None,
                    },
                    _ => return None,
                };
                let info = self.env.structs.get(struct_name)?;
                let (_, field_ty, _) = info.fields.iter().find(|(n, _, _)| n == field)?;
                Some(self.field_type_with_receiver_args(&obj_ty, info, field_ty))
            }
            ExprKind::TupleIndex { object, index } => {
                match self.place_type_rooted_at_binding(object)? {
                    Type::Tuple(items) => items.get(*index as usize).cloned(),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// B-2026-10-01-53. A generic call whose type argument no argument fixes
    /// (`Result.Ok(a)` leaves `E` open) returns that argument as the
    /// uninstantiated `TypeParam("E")`, so the unbound-param diagnostic can
    /// name it at a `let`. As a `match` scrutinee that diagnostic never fires,
    /// and the arms are what solve it: `Err(e) => e` beside `Ok(v) => v` makes
    /// `E` the `Ok` payload's type. Left as a `TypeParam`, the `Err` binding
    /// had no solvable type, recorded no layout, and codegen bound `e` as one
    /// `i64` word. Replace each type param that is not in scope with a fresh
    /// variable, so the arms solve it and `finalize_typevar_pattern_bindings`
    /// records what they solved. Only an enum scrutinee is touched, and an
    /// in-scope param of the enclosing fn is never renamed.
    /// [`Self::freshen_unsolved_scrutinee_params`], with the freshened type
    /// recorded for typed HIR: the arms solve what they can of it
    /// (`Err(e) => e`), and what they leave unsolved is unconstrained.
    pub(super) fn freshen_scrutinee(&mut self, scrutinee: &Expr, ty: Type) -> Type {
        let fresh = self.freshen_unsolved_scrutinee_params(ty.clone());
        if fresh != ty {
            self.record_node_type(scrutinee.id, &fresh);
        }
        fresh
    }

    fn freshen_unsolved_scrutinee_params(&mut self, ty: Type) -> Type {
        let (ty, fresh) = self.freshen_open_enum_params(ty);
        self.freshened_scrutinee_vars.extend(fresh);
        ty
    }

    /// An enum value's type with each of the enum's own parameters that
    /// nothing decided (`Err(3)`'s `Result[T, i64]`, a bare `None`'s
    /// `Option[T]`) made a fresh variable, and those variables. A parameter
    /// of the enclosing item is never renamed.
    pub(super) fn freshen_open_enum_params(
        &mut self,
        ty: Type,
    ) -> (Type, Vec<super::types::TypeVarId>) {
        let mut made = Vec::new();
        let Type::Named { name, .. } = &ty else {
            return (ty, made);
        };
        if !self.env.enums.contains_key(name) {
            return (ty, made);
        }
        let in_scope: std::collections::HashSet<String> =
            self.enclosing_bounds.keys().cloned().collect();
        let mut ty = ty;
        loop {
            let in_scope_refs: std::collections::HashSet<&str> =
                in_scope.iter().map(String::as_str).collect();
            let Some(param) = find_unbound_type_param(&ty, &in_scope_refs).map(str::to_string)
            else {
                return (ty, made);
            };
            // A param seen only as a projection's receiver (`Self` in a
            // trait default body's `Option[Self.Item]`) is not freshened:
            // substituting a variable there renames the projection's
            // receiver to that variable, which the next round finds
            // unbound in turn, and the loop never ends.
            if !param_occurs_bare(&ty, &param) {
                return (ty, made);
            }
            let var = self.env.fresh_type_var();
            if let Type::TypeVar(id) = var {
                made.push(id);
            }
            let subs: HashMap<String, SubstValue> =
                std::iter::once((param, SubstValue::Type(var))).collect();
            let next = substitute_type_params(&ty, &subs);
            // A param the substitution cannot reach (inside a projection)
            // would loop forever; leave the type as it was.
            if next == ty {
                return (ty, made);
            }
            ty = next;
        }
    }

    /// A scrutinee nothing has typed yet (a `fold` accumulator seeded with
    /// `None`, typed by the closure's own result) takes the enum its arms'
    /// variants name, as Rust's inference does from a pattern: `None =>`
    /// over it makes it `Option[T]` with `T` fresh. Left open, a bare `None`
    /// read as a Type-class binding (E0128) and the match did not lower
    /// (kata 3115, B-2026-12-04-76). The enum is taken only when the arms
    /// name exactly one (a dotted root, or the one enum declaring the
    /// variant; `Option` / `Result` for their own variants).
    fn scrutinee_typed_by_arm_variants(&mut self, scrut_ty: Type, arms: &[MatchArm]) -> Type {
        fn variant_names(p: &Pattern, out: &mut Vec<(Option<String>, String)>) {
            match &p.kind {
                PatternKind::Binding(name) => {
                    let (root, v) = match name.rsplit_once('.') {
                        Some((r, v)) => (Some(r.to_string()), v.to_string()),
                        None => (None, name.clone()),
                    };
                    if crate::lexer::classify_ident(&v) == crate::lexer::IdentClass::Type {
                        out.push((root, v));
                    }
                }
                PatternKind::TupleVariant { path, .. } => {
                    if let Some(v) = path.last() {
                        let root = (path.len() > 1).then(|| path[..path.len() - 1].join("."));
                        out.push((root, v.clone()));
                    }
                }
                PatternKind::Or(alts) => alts.iter().for_each(|a| variant_names(a, out)),
                _ => {}
            }
        }
        let Type::TypeVar(id) = self.resolved_now(&scrut_ty) else {
            return scrut_ty;
        };
        if super::inference::literal_var_kind(id).is_some() {
            return scrut_ty;
        }
        let mut named = Vec::new();
        for arm in arms {
            variant_names(&arm.pattern, &mut named);
        }
        let mut chosen: Option<String> = None;
        for (root, v) in named {
            let declares = |e: &str| {
                self.env
                    .enums
                    .get(e)
                    .is_some_and(|info| info.variants.iter().any(|(vn, _)| *vn == v))
            };
            let pick = match root {
                Some(r) => declares(&r).then_some(r),
                None => {
                    let mut all: Vec<&String> =
                        self.env.enums.keys().filter(|e| declares(e)).collect();
                    let prelude = match v.as_str() {
                        "Some" | "None" => Some("Option"),
                        "Ok" | "Err" => Some("Result"),
                        _ => None,
                    };
                    match prelude {
                        Some(p) if all.iter().any(|e| *e == p) => Some(p.to_string()),
                        _ if all.len() == 1 => all.pop().cloned(),
                        _ => None,
                    }
                }
            };
            match (&chosen, pick) {
                (_, None) => return scrut_ty,
                (None, Some(p)) => chosen = Some(p),
                (Some(c), Some(p)) if *c == p => {}
                _ => return scrut_ty,
            }
        }
        let Some(enum_name) = chosen else {
            return scrut_ty;
        };
        let params = self.env.enums[&enum_name].generic_params.clone();
        let open = Type::Named {
            name: enum_name,
            args: params.into_iter().map(Type::TypeParam).collect(),
        };
        let (ty, fresh) = self.freshen_open_enum_params(open);
        self.freshened_scrutinee_vars.extend(fresh);
        super::inference::unify_types(
            &scrut_ty,
            &ty,
            &mut self.env.substitutions,
            &mut self.env.const_substitutions,
        );
        ty
    }

    pub(super) fn infer_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], span: &Span) -> Type {
        // Read here and cleared, so a `match` in the scrutinee or an arm is
        // not taken for this one.
        let open_arms = std::mem::take(&mut self.open_match_arms);
        let scrut_ty = self.infer_expr(scrutinee);
        let scrut_ty = self.freshen_scrutinee(scrutinee, scrut_ty);
        let scrut_ty = self.scrutinee_typed_by_arm_variants(scrut_ty, arms);
        let (mode, dispatch_ty) = ScrutineeMode::classify(&scrut_ty);
        let dispatch_ty = dispatch_ty.clone();
        // B-2026-08-31-3 — a `v[i]` scrutinee is a BORROW of an element the
        // container still owns, so no arm binding may be consumed out of it.
        // Computed once, before the arm loop, because it is a property of the
        // scrutinee alone.
        //
        // `dispatch_ty`, NOT `scrut_ty`, for the reason B-2026-08-15-11 gives
        // one gate over: `v[i]` infers as `ref E`, a REFERENCE is `Copy`, and
        // the gate's own `Copy` exemption then answered "nothing moves here"
        // for every index scrutinee there is. Peeling is not a relaxation —
        // borrowing a value does not change what its arms can do with it, and
        // the peeled type is what every arm was checked against.
        let scrut_borrows_an_element =
            self.index_read_names_a_borrowed_element(scrutinee, &dispatch_ty);
        let mut scrutinee_mismatch = false;

        // B-2026-10-19-25, B-2026-10-21-82: on the MIR pipeline an arm whose
        // value is a bare `collect()` or an empty `[]` takes its type from a
        // sibling arm, so it is checked after the others.
        let mir = self.library_methods_from_source;
        let mut order: Vec<usize> = (0..arms.len()).collect();
        if mir {
            order.sort_by_key(|&i| super::exprs::tail_waits_for_sibling(&arms[i].body));
        }
        let mut typed: Vec<Option<Type>> = vec![None; arms.len()];
        let mut materializes = false;
        for &i in &order {
            let arm = &arms[i];
            self.local_scope.push();
            let errs_before = self.errors.len();
            let prev_arm_body = self
                .current_arm_body
                .replace(std::rc::Rc::new(arm.body.clone()));
            // B-2026-09-16-24 — see `reject_partial_move_variant_pattern`.
            let scrut_bp = self.projection_rooted_in_borrow(scrutinee);
            let scrut_core = self.scrutinee_core_borrowed(scrutinee);
            let scrut_ms = self.lib_mut_self_scrutinee(scrutinee);
            let scrut_cv = self.lib_clone_view_scrutinee(scrutinee);
            let prev_cv = std::mem::replace(&mut self.current_scrutinee_clone_view, scrut_cv);
            let prev_ms = std::mem::replace(&mut self.current_scrutinee_mut_self, scrut_ms);
            let prev_core =
                std::mem::replace(&mut self.current_scrutinee_core_borrowed, scrut_core);
            let prev_bp =
                std::mem::replace(&mut self.current_scrutinee_borrow_projection, scrut_bp);
            self.check_scrutinee_pattern(&arm.pattern, &dispatch_ty, mode, scrutinee);
            self.current_scrutinee_borrow_projection = prev_bp;
            self.current_scrutinee_core_borrowed = prev_core;
            self.current_scrutinee_mut_self = prev_ms;
            self.current_scrutinee_clone_view = prev_cv;
            self.current_arm_body = prev_arm_body;
            materializes |= self.arm_materializes_scrutinee_copy(arm);
            scrutinee_mismatch |= self.errors[errs_before..]
                .iter()
                .any(|e| e.kind == TypeErrorKind::PatternScrutineeMismatch);
            if let Some(guard) = &arm.guard {
                // B-2026-09-23-2: a borrowed bool reads as its value here.
                let guard_ty = super::expr_ops::deref_bool_scalar(self.infer_expr(guard));
                if guard_ty != Type::Bool && guard_ty != Type::Error {
                    self.condition_not_bool("match guard", &guard_ty, guard.span);
                }
            }
            // B-2026-09-25-8 — an earlier `Array` arm is a later bare
            // literal arm's expectation; see `sibling_array_expectation`.
            let sibling = typed
                .iter()
                .flatten()
                .find_map(|t| super::exprs::sibling_array_expectation(&arm.body, t))
                .or_else(|| {
                    if !(mir && super::exprs::tail_waits_for_sibling(&arm.body)) {
                        return None;
                    }
                    typed
                        .iter()
                        .flatten()
                        .find(|t| **t != Type::Never && super::exprs::expectation_is_concrete(t))
                        .cloned()
                });
            // An arm ending in a tuple of literals leaves its numbers open
            // for the join, as an `if`'s branch does (B-2026-11-27-17).
            let open_id = match open_arms {
                true => Some(arm.body.id),
                false => Self::literal_tuple_tail(&arm.body).map(|t| t.id),
            };
            let saved_open = open_id.map(|id| self.open_literal_expr.replace(id));
            let arm_ty = match sibling {
                Some(expected) => self.check_expr(&arm.body, &expected),
                None => self.infer_expr(&arm.body),
            };
            if let Some(saved) = saved_open {
                self.open_literal_expr = saved;
            }
            // The synth-mode twin of the check-mode arm hook above.
            self.warn_partial_move_of_drop_struct(&arm.body, &arm_ty);
            self.note_view_tail(&arm.body);
            // v2 core §3.7: a bare arm body that hands back a `ref`
            // binding moves out of a borrow (a braced body's tail is checked
            // by the block).
            if self.cli_lint_overrides.strict_core && !matches!(arm.body.kind, ExprKind::Block(_)) {
                self.warn_borrow_projection_copy(&arm.body, &arm_ty);
            }
            self.note_ref_result(&arm.body);
            if scrut_borrows_an_element {
                self.reject_consuming_arm_binding_out_of_index(&dispatch_ty, arm);
            }
            typed[i] = Some(arm_ty);
            self.local_scope.pop();
        }
        let mut arm_types: Vec<Type> = typed.into_iter().flatten().collect();
        // B-2026-09-06-14 — see `arm_materializes_scrutinee_copy`.
        if materializes {
            self.warn_scrutinee_projection_copy(scrutinee, &scrut_ty);
        }

        // Check exhaustiveness for enum types — but not when a variant
        // pattern already mismatched the scrutinee type, which poisons the
        // match and would make a "non-exhaustive" tail redundant
        // (B-2026-07-17-6).
        //
        // `dispatch_ty`, NOT `scrut_ty` (B-2026-08-15-11). The two differ by
        // exactly one layer of `ref` / `mut ref`, and handing the UNPEELED type
        // to the gate turned exhaustiveness OFF for every `match` on a borrowed
        // scrutinee: `is_handled_scrutinee` denylists `Type::Ref` / `MutRef`,
        // so `check_match_exhaustive` returned `Skipped` and a missing arm was
        // not a compile error. `fn f(m: ref M) -> i64 { match m { A => 1 } }`
        // over a three-variant enum passed `karac check` and then SEGFAULTED
        // under AOT, spun forever under the JIT, and tripped the interpreter's
        // own "the typechecker should have rejected this" assert — three
        // different wrong answers to a question the typechecker owns. An EMPTY
        // `match m { }` passed too, which is what showed the gate was not
        // running at all rather than miscounting arms.
        //
        // Peeling is not a relaxation of the check, it is the whole check:
        // borrowing a value does not change which variants it can hold, and
        // every arm above was already checked against `dispatch_ty`. Passing
        // the same type here is what makes the two halves agree. Everything
        // downstream of the gate — the unreachable-arm lint, the
        // `#[non_exhaustive]` cross-package wildcard rule, the witness wording
        // and its machine-applicable fix-it — keys on the scrutinee type too,
        // so all of them were equally dark on a borrowed scrutinee and all of
        // them come back with this.
        if !scrutinee_mismatch {
            // Resolved after the arms: an arm's tuple pattern may have typed
            // a payload the scrutinee left open (`Some((first, _))` over a
            // `fold` seeded with `None`, kata 3115, B-2026-12-04-76).
            let dispatch_ty = self.resolved_now(&dispatch_ty);
            self.check_exhaustiveness(&dispatch_ty, arms, *span);
        }

        let bodies: Vec<Option<&Expr>> = arms.iter().map(|a| Some(&a.body)).collect();
        self.view_string_literal_branches(&bodies, &mut arm_types);

        // Fold the (non-Never, non-Error) arm types into their least-upper-
        // bound. Refinement arms widen to their shared base (design.md
        // § Refinement Types > LUB rule 4) via `join_branch_types`; for
        // non-refinement arms the fold returns the first arm unchanged, so a
        // homogeneous match keeps its previous result type. On the first
        // incompatible arm, emit a single `BranchTypeMismatch` and stop
        // widening (the running `result_ty` is the recovery type).
        // B-2026-10-15-52: an arm that is an unsuffixed literal takes the
        // numeric type of the first arm that is not one, whichever comes
        // first: `match k { 0 => 0, _ => y }` with `y: u128` is a `u128`.
        // An arm that is a `ref` to a number (`Some(g) => g` over
        // `v.last()`) joins at the number (core semantics §5.10), so the
        // literals take that (kata 1111).
        let peer = arms.iter().zip(&arm_types).find_map(|(arm, t)| {
            let t = self.ref_number(t).unwrap_or_else(|| t.clone());
            (matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_))
                && !Self::is_literal_tree(&arm.body, &t))
            .then_some(t)
        });
        if let Some(peer) = peer {
            for (arm, t) in arms.iter().zip(arm_types.iter_mut()) {
                if *t == peer {
                    continue;
                }
                if let Some(lit) = Self::literal_taking_branch_type(&arm.body, &peer)
                    .filter(|l| Self::literal_tree_fits(l, &peer))
                {
                    self.record_promoted_literal(lit, &peer);
                    if !std::ptr::eq(lit, &arm.body) {
                        self.record_expr_type(&arm.body.span, &peer);
                    }
                    *t = peer.clone();
                } else if Self::literal_tree_fits(&arm.body, &peer) {
                    // An arm that is an `if` or `match` of literals
                    // (B-2026-11-06-15).
                    self.promote_literal_tree(&arm.body, &peer);
                    *t = peer.clone();
                }
            }
        }
        let mut result_ty = arm_types
            .iter()
            .find(|t| **t != Type::Never)
            .cloned()
            .unwrap_or(Type::Never);
        let mut reported = false;

        for (i, arm_ty) in arm_types.iter().enumerate() {
            if *arm_ty == Type::Never || *arm_ty == Type::Error || result_ty == Type::Error {
                continue;
            }
            // B-2026-10-01-53 — an arm typed by a freshened scrutinee param
            // takes the other arms' type (see `freshen_unsolved_scrutinee_params`).
            if self.solve_freshened_scrutinee_var(arm_ty, &result_ty) {
                continue;
            }
            if self.solve_freshened_scrutinee_var(&result_ty, arm_ty) {
                result_ty = arm_ty.clone();
                continue;
            }
            if let Some(joined) = self.unify_literal_branches(&result_ty, arm_ty) {
                result_ty = joined;
                continue;
            }
            match self.join_branch_types(&result_ty, arm_ty) {
                Some(joined) => result_ty = joined,
                None => {
                    if !reported {
                        // A borrowed arm beside owned ones moves out of a
                        // borrow (core semantics §3.7): say so, and clone.
                        let branches: Vec<(&Expr, &Type)> =
                            arms.iter().map(|a| &a.body).zip(arm_types.iter()).collect();
                        let as_str = self.ref_string_branch_edits(&branches);
                        // A `ref String` arm among string literals takes the
                        // join's error and its `.as_str()` edit instead.
                        let borrowed = match as_str {
                            Some(_) => None,
                            None => self.reject_borrowed_arm_among_owned(
                                &result_ty, arm_ty, i, arms, &arm_types, scrutinee,
                            ),
                        };
                        if let Some(owned) = borrowed {
                            result_ty = owned;
                            reported = true;
                            continue;
                        }
                        // One arm a block of statements, `()`, and another
                        // a call whose value nothing wants (`Map.insert`'s
                        // `Option`): the edit discards that value as the
                        // block arm does, `None => { m.insert(k, v); }`
                        // (kata 1632). Offered only when the `()` arm comes
                        // first, so the match reads as a statement.
                        let discard = (as_str.is_none() && result_ty == Type::Unit)
                            .then(|| {
                                arms.iter()
                                    .zip(arm_types.iter())
                                    .filter(|(a, t)| {
                                        !matches!(t, Type::Unit | Type::Never | Type::Error)
                                            && matches!(
                                                a.body.kind,
                                                ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                                            )
                                    })
                                    .flat_map(|(a, _)| {
                                        let b = &a.body.span;
                                        [
                                            crate::resolver::TextEdit {
                                                offset: b.offset,
                                                length: 0,
                                                replacement: "{ ".to_string(),
                                            },
                                            crate::resolver::TextEdit {
                                                offset: b.offset + b.length,
                                                length: 0,
                                                replacement: "; }".to_string(),
                                            },
                                        ]
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .filter(|e| !e.is_empty());
                        let hint = match (&as_str, &discard) {
                            (Some(_), _) => super::exprs::REF_STRING_BRANCH_HINT.to_string(),
                            (None, Some(_)) => "; the match's value is not used, so the arm \
                                 can discard its call's value as a block: `{ call; }`"
                                .to_string(),
                            (None, None) => Self::branch_unwrap_hint(&result_ty, arm_ty),
                        };
                        let literal_let = (as_str.is_none() && discard.is_none())
                            .then(|| self.branch_literal_let_fix(&branches))
                            .flatten();
                        if let Some((fix, why, target)) = literal_let {
                            self.literal_chain_fix(span, &fix, &target);
                            self.type_error_with_fix_it(
                                format!(
                                    "type mismatch in branches: expected '{}', found '{}': {why}",
                                    type_display(&result_ty),
                                    type_display(arm_ty),
                                ),
                                *span,
                                TypeErrorKind::BranchTypeMismatch,
                                fix,
                            );
                            reported = true;
                            continue;
                        }
                        self.type_error(
                            Self::branch_mismatch_message(
                                &result_ty,
                                arm_ty,
                                &arm_types.iter().collect::<Vec<_>>(),
                                &hint,
                            ),
                            *span,
                            TypeErrorKind::BranchTypeMismatch,
                        );
                        if let Some(edits) = as_str.or(discard) {
                            self.error_fix_diffs.insert(SpanKey::from_span(span), edits);
                        }
                        reported = true;
                    }
                }
            }
        }

        result_ty
    }

    /// One arm hands back a `ref T` (a `Map.get` payload, a bare `for`
    /// element) where the other arms are an owned, non-`Copy` `T`: the match
    /// would move the borrowed value out. Reports it at the borrowed arm,
    /// with `.clone()` when `T` has one, and returns the owned type. When the
    /// scrutinee is a closure's annotated bare parameter, the borrow is that
    /// parameter's, and the fix is its `own`, as for a closure that gives the
    /// parameter itself away (B-2026-10-28-24).
    fn reject_borrowed_arm_among_owned(
        &mut self,
        result_ty: &Type,
        arm_ty: &Type,
        i: usize,
        arms: &[MatchArm],
        arm_types: &[Type],
        scrutinee: &Expr,
    ) -> Option<Type> {
        let peel = |t: &Type| match t {
            Type::Ref(t) | Type::MutRef(t) => Some((**t).clone()),
            _ => None,
        };
        let (owned, at) = match (peel(result_ty), peel(arm_ty)) {
            (None, Some(inner)) if inner == *result_ty => (inner, i),
            (Some(inner), None) if inner == *arm_ty => {
                (inner, arm_types.iter().position(|t| t == result_ty)?)
            }
            _ => return None,
        };
        if self.is_copy_type_during_check(&owned) {
            return None;
        }
        let body = &arms.get(at)?.body;
        let has_clone = self.type_supports_clone(&owned);
        let what = match &body.kind {
            ExprKind::Identifier(n) => format!("cannot move '{n}': it borrows its value"),
            _ => "cannot move a non-`Copy` value out of a borrowed place".to_string(),
        };
        let closure_param = match &scrutinee.kind {
            ExprKind::Identifier(p) if self.closure_d5_params.contains(p) => self
                .current_fn_d5_params
                .get(p)
                .copied()
                .zip(match self.local_scope.lookup(p) {
                    Some(Type::Ref(t)) => Some(type_display(t)),
                    _ => None,
                })
                .map(|(at, t)| (p.clone(), at, t)),
            _ => None,
        };
        if let Some((p, at, t)) = closure_param {
            self.type_error_with_fix_it(
                format!(
                    "{what}, and the other arms of this `match` are an owned '{}': an \
                     annotated bare closure parameter borrows (design.md § Parameter \
                     modes). Take `{p}` by value with `|{p}: own {t}|`{}",
                    type_display(&owned),
                    if has_clone {
                        ", or write `.clone()` to take a copy"
                    } else {
                        ""
                    }
                ),
                body.span,
                TypeErrorKind::BranchTypeMismatch,
                crate::typechecker::FixIt {
                    span: at,
                    replacement: "own ".to_string(),
                },
            );
            return Some(owned);
        }
        // A block, `if` or `match` arm yields its value from its tails, so the
        // copy goes there: `.clone()` after the arm's block does not parse
        // (B-2026-10-20-36), and each tail that lends carries its own fix.
        let compound = matches!(
            body.kind,
            ExprKind::Block(..) | ExprKind::If { .. } | ExprKind::Match { .. }
        );
        let message = format!(
            "{what}, and the other arms of this `match` are an owned '{}'{}",
            type_display(&owned),
            if has_clone && compound {
                ". Write `.clone()` on each value this arm yields to take a copy"
            } else if has_clone {
                ". Write `.clone()` to take a copy"
            } else {
                ". This type has no `.clone()`: return a borrow from every arm, or use \
                 the value in place"
            }
        );
        if has_clone && !compound {
            let end = Span {
                offset: body.span.offset + body.span.length,
                length: 0,
                ..body.span
            };
            self.type_error_with_fix_it(
                message,
                body.span,
                TypeErrorKind::BranchTypeMismatch,
                crate::typechecker::FixIt {
                    span: end,
                    replacement: ".clone()".to_string(),
                },
            );
        } else {
            self.type_error(message, body.span, TypeErrorKind::BranchTypeMismatch);
        }
        Some(owned)
    }

    /// Validate a slice/array pattern against the scrutinee type and
    /// return `(element_type, rest_binding_type)` — the per-element type
    /// used to recurse into prefix/suffix sub-patterns, and the type the
    /// `..name` rest binding should receive. Emits per-case diagnostics
    /// (arity overflow, under-coverage without `..`, non-literal `Array`
    /// size, `String` redirect, unsupported scrutinee shape). Returns
    /// `(Type::Error, Type::Error)` on rejection so callers can still
    /// recurse cleanly without crashing. Sub-item 2 of the slice/array-
    /// patterns entry (phase 5.2).
    fn slice_pattern_types(
        &mut self,
        prefix: &[Pattern],
        rest: &Option<RestPattern>,
        suffix: &[Pattern],
        scrutinee_type: &Type,
        span: &Span,
    ) -> (Type, Type) {
        let head = prefix.len();
        let tail = suffix.len();
        let used = head + tail;
        match scrutinee_type {
            Type::Error => (Type::Error, Type::Error),
            Type::Array { element, size } => match size.as_usize() {
                Some(n) => {
                    if used > n {
                        self.type_error(
                            format!(
                                "slice pattern has {used} element{} but \
                                 `Array[_, {n}]` has length {n}; remove \
                                 element patterns or add a `..` marker",
                                if used == 1 { "" } else { "s" },
                            ),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return (Type::Error, Type::Error);
                    }
                    if rest.is_none() && used != n {
                        self.type_error(
                            format!(
                                "slice pattern covers {used} of {n} \
                                 positions on `Array[_, {n}]`; add a `..` \
                                 marker if the remaining positions should \
                                 match anything"
                            ),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return ((**element).clone(), Type::Error);
                    }
                    let remainder = (n - used) as i64;
                    let rest_ty = Type::Array {
                        element: element.clone(),
                        size: ConstArg::Literal(remainder),
                    };
                    ((**element).clone(), rest_ty)
                }
                None => {
                    self.type_error(
                        "slice patterns on `Array[T, N]` require `N` to be \
                         a compile-time literal; const-parameter array \
                         sizes are not yet supported in pattern position"
                            .to_string(),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    ((**element).clone(), Type::Error)
                }
            },
            Type::Slice { element, mutable } => {
                let rest_ty = Type::Slice {
                    element: element.clone(),
                    mutable: *mutable,
                };
                ((**element).clone(), rest_ty)
            }
            Type::Named { name, args } if name == "Vec" => {
                let element = args.first().cloned().unwrap_or(Type::Error);
                let rest_ty = Type::Slice {
                    element: Box::new(element.clone()),
                    mutable: false,
                };
                (element, rest_ty)
            }
            Type::Str => {
                self.type_error(
                    "slice patterns do not apply to `String` — UTF-8 is \
                     variable-width per code point, so byte-level positional \
                     patterns would produce invalid boundaries. To match on \
                     string content, convert to `Slice[u8]` with `.bytes()` \
                     or `Iterator[char]` with `.chars()` first"
                        .to_string(),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                (Type::Error, Type::Error)
            }
            _ => {
                self.type_error(
                    format!(
                        "slice patterns apply to `Array[T, N]`, `Vec[T]`, \
                         and `Slice[T]`; cannot match a value of type `{}`",
                        type_display(scrutinee_type)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                (Type::Error, Type::Error)
            }
        }
    }

    /// Walk `pattern` against the scrutinee's structural type `expected`
    /// under `mode` (Owned / Ref / MutRef), binding any introduced names
    /// into `self.local_scope`. The mode is the **match scrutinee's**
    /// borrow form, captured at the match entry by
    /// `ScrutineeMode::classify` after stripping one outer `ref` /
    /// `mut ref` (so the variant / struct / tuple dispatch below keeps
    /// matching the unwrapped shape). `mode` propagates transitively
    /// into every sub-pattern; each leaf binding's type is wrapped via
    /// `ScrutineeMode::wrap_binding_ty` so a `ref T` scrutinee yields
    /// `ref FieldType` bindings — design.md § Match Arm Binding Modes.
    /// Owned scrutinees keep the prior behaviour exactly (no wrap).
    /// Mirror `bind_pattern_types`'s side-table writes so codegen can
    /// reconstitute struct payloads and dispatch methods/fields on
    /// pattern bindings. Shared by the `Binding` leaf arm and the
    /// `AtBinding` outer-alias arm of `check_pattern_against` (the
    /// alias has the scrutinee's type at its position — without this,
    /// `x @ Foo { … }` left `x` untyped in codegen's `var_type_names`
    /// and `x.field` silently read 0).
    ///
    /// `Type::Str` registers `"String"` parallel to how
    /// `Type::Named { name: "Vec" }` registers `"Vec"` — required by
    /// the tuple-payload destructure path (`pattern_payload_word_count`)
    /// for variant-payload tuples containing String elements (Theme 5,
    /// 2026-05-10). `Type::Shared(name)` registers under its bare
    /// struct name so codegen's `shared_type_for_expr` lookup finds the
    /// heap layout for `node.field` access after a `Some(node)` pattern
    /// binding. A refinement records its *base*'s surface name (codegen
    /// dispatches a refined value as its base, phase-9 step 5a) —
    /// `local_scope` keeps the real refinement type for type-checking.
    pub(super) fn record_pattern_binding_surface_types(
        &mut self,
        pattern: &Pattern,
        expected: &Type,
    ) {
        let expected = strip_refinement(expected);
        // B-2026-10-01-53: an unsolved type variable has no surface name yet;
        // park the binding and record it once the body has solved it.
        if matches!(expected, Type::TypeVar(_)) && matches!(pattern.kind, PatternKind::Binding(_)) {
            self.pending_typevar_pattern_bindings
                .push((pattern.clone(), expected.clone()));
            return;
        }
        // Peel an immutable/exclusive borrow: a `ref T` / `mut ref T` payload
        // binding (e.g. `Some(w)` from `Vec.first()` / `Vec.get(i)`, now typed
        // `Option[ref T]`) reconstructs at codegen as the inner *value* T — a
        // by-value aliasing borrow whose borrow-ness is carried by cleanup
        // suppression (`scrutinee_is_borrow_call`), not by the recorded layout
        // name. Record the inner T's surface name + element side-tables so the
        // binding gets T's true word-count/dispatch; without this it falls to
        // the 1-word default and a `ref String` truncates to a single word.
        if let Type::Ref(inner) | Type::MutRef(inner) = expected {
            self.record_pattern_binding_surface_types(pattern, inner);
            return;
        }
        if let Type::Named {
            name: type_name, ..
        } = expected
        {
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), type_name.clone());
        } else if matches!(expected, Type::Str) {
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), "String".to_string());
        } else if let Type::Shared(type_name) = expected {
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), type_name.clone());
        } else if matches!(expected, Type::Array { .. } | Type::Vector { .. }) {
            // B-2026-08-31-18. Neither is a `Type::Named`, so nothing recorded
            // a surface name for an array- or vector-typed payload binding and
            // codegen's `pattern_payload_word_count` fell to its 1-word
            // default: `match e { E.V(w) => .. }` over a `Vector[i64, 4]`
            // payload bound the FIRST WORD as an i64 (printing `1` where the
            // interpreter printed the whole vector), and for a boxed payload it
            // bound the box pointer. The name pairs with the full `TypeExpr`
            // recorded by `record_pattern_inner_type`, which is what supplies
            // the width and the LLVM type.
            let name = if matches!(expected, Type::Array { .. }) {
                "Array"
            } else {
                "Vector"
            };
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), name.to_string());
        } else if matches!(expected, Type::Bool) {
            // Match-arm parallel to the `bind_pattern_types` bool
            // case — see that site for the trunc-narrowing
            // motivation.
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), "bool".to_string());
        } else if matches!(expected, Type::Pointer { .. }) {
            // Match-arm parallel to the `bind_pattern_types`
            // pointer case — record `*const T` / `*mut T`.
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), type_display(expected));
        } else if let Some(narrow) = narrow_int_surface_name(expected) {
            // Match-arm parallel to the `bind_pattern_types`
            // narrow-int case — record `u8` / `i32` / `char` /
            // … so codegen narrows the i64 payload word back to
            // the binding's real width (e.g. `Vec[u8].pop()`'s
            // `Some(b) => b == other_u8`).
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), narrow);
        } else if let Some(fname) = float_surface_name(expected) {
            // Float payload binding (`Some(x)` over `Option[f64]`, the lexer's
            // `Token::Float(f64, …)`): record `f64` / `f32` so codegen bitcasts
            // the payload word back to the float and dispatches float-typed
            // (println, arithmetic) rather than reading the raw i64 bits.
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), fname);
        }
        // PB sibling slice (2026-05-09): mirror
        // `bind_pattern_types`'s sibling-table write so direct
        // method dispatch on a pattern-bound `Vec[T]` / `Slice[T]`
        // payload (the canonical match-arm shape) routes through
        // the right element-typed path.
        self.record_pattern_inner_type(pattern, expected);
    }

    /// Emit `E_AT_BINDING_DOUBLE_CONSUME` for `inner_name` against the
    /// nearest enclosing consuming `@`-binding outer, if any. No-op when
    /// no consuming outer is on the stack (the top-level `@` itself, or
    /// borrow-mode subtrees, never conflict). Wording per the phase-8
    /// `@`-binding entry slice 4 / design.md § @ Bindings "Owned
    /// scrutinee".
    fn report_at_binding_double_consume(&mut self, inner_name: &str, inner_span: &Span) {
        let Some((outer, _)) = self.owned_at_binding_outers.last() else {
            return;
        };
        let outer = outer.clone();
        self.type_error(
            format!(
                "error[E_AT_BINDING_DOUBLE_CONSUME]: cannot bind both \
                 '{outer}' and '{inner_name}' as owned — '{outer}' would \
                 consume the whole value while '{inner_name}' would consume \
                 a field; use 'ref {outer}' to borrow, or omit one of the \
                 two bindings"
            ),
            *inner_span,
            TypeErrorKind::AtBindingDoubleConsume,
        );
    }

    pub(super) fn check_pattern_against(
        &mut self,
        pattern: &Pattern,
        expected: &Type,
        mode: ScrutineeMode,
    ) {
        // B-2026-09-23-39 — a DESTRUCTURING pattern against a borrow
        // (`Some(B.S(w))` over `v.get(i)`'s `Option[ref B]`) destructures the
        // pointee, and its leaves borrow from it: the same rule
        // `ScrutineeMode::classify` applies to a top-level `ref` scrutinee,
        // one level down. The arms below only matched a bare `Type::Named` /
        // `Type::Tuple`, so a `ref B` fell to the variant arm's recovery path,
        // which binds every leaf to `Type::Error`: `w` then unified with
        // anything, `held = w` type-checked, and codegen, with no type for
        // `w`, bound one word of the String — printing its data pointer as
        // an integer, moving out an empty String, and finding no `len`.
        // A `Binding` keeps the borrow whole, so it is not peeled here.
        if let Type::Ref(inner) | Type::MutRef(inner) = expected {
            if matches!(
                pattern.kind,
                PatternKind::TupleVariant { .. }
                    | PatternKind::Struct { .. }
                    | PatternKind::Tuple(_)
            ) {
                let inner_mode = match (mode, expected) {
                    (ScrutineeMode::Ref, _) | (_, Type::Ref(_)) => ScrutineeMode::Ref,
                    _ => ScrutineeMode::MutRef,
                };
                self.check_pattern_against(pattern, inner, inner_mode);
                return;
            }
        }
        match &pattern.kind {
            // B-2026-09-19-30 — a WILDCARD leaf's type, recorded SOLELY so
            // codegen can SIZE it. `_` binds nothing, so this arm walked past
            // with `expected` in hand and recorded nothing, and codegen's
            // `pattern_payload_word_count` fell through to its 1-word default.
            // That width is what the debox predicate
            // (`want > field_words.len()` in `reconstruct_payload_value`)
            // tests, so one under-counted leaf made a heap-BOXED payload look
            // inline: the arm rebuilt the tuple out of the ENVELOPE words
            // instead of loading through the box, and handed the named sibling
            // the box pointer — or a zero from past the end of the payload
            // area — as its value. `Some((_, b)) => b` over `Option[(H, i64)]`
            // returned 0 where `Some((a, b)) => b` returned 9, the same
            // program with one leaf renamed, and nothing in the output said so.
            //
            // Recorded here rather than in `bind_pattern_types`, whose
            // `TupleVariant` arm recurses with `Type::Error` and so never
            // learns a payload leaf's type. Recorded into
            // `pattern_binding_inner_types` rather than a map of its own
            // because a wildcard's span cannot collide with a binding's, every
            // consumer looks that table up BY the span of the pattern it is
            // asking about, and the monomorph swap already carries it — so a
            // generic payload's wildcard is substituted along with everything
            // else for free. `pattern_binding_types` is deliberately NOT
            // written: a `_` is not a binding, and an entry there would make
            // codegen's Binding arms treat it as one.
            PatternKind::Wildcard => {
                if !matches!(expected, Type::Error) {
                    self.pattern_binding_inner_types.insert(
                        SpanKey::from_span(&pattern.span),
                        Self::type_to_type_expr(expected),
                    );
                }
            }
            PatternKind::Binding(name) => {
                // A unit-variant pattern (`E.A`, or bare `A`) of a
                // `#[deprecated]` variant warns (B-2026-11-04-80).
                {
                    let mut peeled = expected;
                    while let Type::Ref(inner) | Type::MutRef(inner) = peeled {
                        peeled = inner;
                    }
                    if let Type::Named { name: en, .. } = peeled {
                        let (root, v) = match name.rsplit_once('.') {
                            Some((r, v)) => (Some(r), v),
                            None => (None, name.as_str()),
                        };
                        let declares = self
                            .env
                            .enums
                            .get(en)
                            .is_some_and(|e| e.variants.iter().any(|(vn, _)| vn == v));
                        if declares && root.is_none_or(|r| r == en) {
                            let (en, v) = (en.clone(), v.to_string());
                            self.check_deprecated_variant_use(&en, &v, &pattern.span);
                        }
                    }
                }
                // A bare name that the scrutinee's enum declares is that
                // variant (design.md § Enums), whatever else the name means in
                // scope: a prelude type (`Fn`), or nothing at all (a library
                // enum's `NotFound`). Record which variant, since the resolver
                // made it a binding (B-2026-10-22-31).
                let mut peeled = expected;
                while let Type::Ref(inner) | Type::MutRef(inner) = peeled {
                    peeled = inner;
                }
                if let Type::Named {
                    name: enum_name, ..
                } = peeled
                {
                    let declares = self
                        .env
                        .enums
                        .get(enum_name)
                        .is_some_and(|e| e.variants.iter().any(|(vn, _)| vn == name));
                    if declares {
                        self.variant_patterns
                            .insert(pattern.id, (enum_name.clone(), name.clone()));
                        // It's a unit variant match, not a variable binding
                        if std::ptr::eq(peeled, expected) {
                            return;
                        }
                    }
                }
                // A dotted name (`Color.Red`) or a bare PascalCase name that
                // is a known unit variant of some enum (`None`, a user
                // `enum Color { Red }`'s `Red`) is a unit-variant *pattern*,
                // not a fresh binding — the interpreter's structural matcher
                // (pattern_match.rs) classifies it exactly this way and would
                // ICE if no arm matched. Kāra's case-class invariant makes
                // value bindings snake_case and variant names PascalCase, so
                // this never steals a genuine binding. When the scrutinee
                // provably cannot own the variant, emit the same scrutinee-
                // type mismatch as the constructor form and stop — do NOT fall
                // through to treat it as a catch-all binding, which is exactly
                // what made `match x:i64 { None => .. }` pass check and then
                // ICE (B-2026-07-17-6). The bare unit-variant *match* against
                // the correct enum was already handled by the early return
                // above; here `variant_pattern_scrutinee_mismatch` returns
                // false for a scrutinee that does own the variant, so a
                // dotted `Color.Red` against a `Color` scrutinee falls through
                // untouched.
                if name.contains('.') {
                    let path: Vec<String> = name.split('.').map(str::to_string).collect();
                    if self.report_wrong_variant_root(&path, expected, pattern.span) {
                        return;
                    }
                }
                // B-2026-11-19-60: a unit struct's bare name is matched as
                // `Name {}`, not read as a variant of an enum it is not.
                if !name.contains('.') && self.bare_unit_struct(name) {
                    self.refuse_bare_unit_struct(name, &pattern.span, true);
                    return;
                }
                let variant_name = name.rsplit('.').next().unwrap_or(name);
                let is_variant_pattern = name.contains('.')
                    || (variant_name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_uppercase())
                        && self.is_known_unit_variant(variant_name));
                if is_variant_pattern
                    && self.variant_pattern_scrutinee_mismatch(expected, variant_name)
                {
                    self.emit_pattern_scrutinee_mismatch(
                        name,
                        variant_name,
                        expected,
                        &pattern.span,
                    );
                    return;
                }
                // v2 core: a binding is Value class (design.md CN-2), so a
                // bare Type-class name over an enum that does not declare it
                // is a misspelt or foreign variant, not a catch-all binding
                // (B-2026-10-22-31). Not over a scrutinee whose type is
                // already an error, where a known variant (`None`) cannot be
                // checked against it and is no binding either.
                if self.cli_lint_overrides.strict_core
                    && !name.contains('.')
                    && crate::lexer::classify_ident(name) == crate::lexer::IdentClass::Type
                    && !self.variant_patterns.contains_key(&pattern.id)
                    && !(is_variant_pattern && *peeled == Type::Error)
                {
                    if let Type::Named {
                        name: enum_name, ..
                    } = peeled
                    {
                        if let Some(info) = self.env.enums.get(enum_name) {
                            let variants: Vec<&str> =
                                info.variants.iter().map(|(v, _)| v.as_str()).collect();
                            let message = format!(
                                "`{enum_name}` has no variant `{name}`: a bare name \
                                 in a pattern that starts with a capital letter is a \
                                 variant of the scrutinee's enum, and a binding's name \
                                 starts with a lowercase letter (design.md CN-2)"
                            );
                            // Help only: coverage is match-local; this
                            // site cannot see all arms/guards/competing typos.
                            match crate::edit_distance::suggest_similar(name, &variants) {
                                Some(c) => self.type_error(
                                    format!("{message}; did you mean `{c}`?"),
                                    pattern.span,
                                    TypeErrorKind::PatternScrutineeMismatch,
                                ),
                                None => self.type_error(
                                    message,
                                    pattern.span,
                                    TypeErrorKind::PatternScrutineeMismatch,
                                ),
                            }
                            return;
                        }
                    }
                    // Not an enum's variant: an ordinary binding, whose name
                    // must be Value-class (B-2026-11-06-18).
                    if !self.binding_class_reported.contains(&pattern.span.offset) {
                        self.binding_class_reported.insert(pattern.span.offset);
                        let advice = match crate::lexer::suggest_name_for_class(
                            name,
                            crate::lexer::IdentClass::Value,
                        ) {
                            Some(s) => format!("consider renaming to `{s}`"),
                            None => "rename it to snake_case".to_string(),
                        };
                        let renamed = crate::lexer::suggest_name_for_class(
                            name,
                            crate::lexer::IdentClass::Value,
                        )
                        .map_or_else(|| "a snake_case name".to_string(), |s| format!("`{s}`"));
                        self.type_error_with_help(
                            format!(
                                "`{name}` is Type-class but binding names must be \
                                 Value-class (snake_case) (design.md §3 CN-2); {advice}"
                            ),
                            pattern.span,
                            TypeErrorKind::BindingNameClass,
                            format!(
                                "if `{name}` is meant as a variant, qualify it with its enum \
                                 (`Enum.{name}`); if it is a new binding, rename it to {renamed} \
                                 here and where it is used"
                            ),
                        );
                    }
                }
                // v2 core: a dotted unit variant (`Slot.Empty`) over its own
                // enum binds nothing, so it moves nothing (§4.6). Legacy
                // still records it as a binding below, which its backends
                // read; only the strict commands stop here.
                if self.cli_lint_overrides.strict_core && name.contains('.') && is_variant_pattern {
                    return;
                }
                // Cannot-double-consume rule: a by-move non-Copy leaf
                // binding inside a consuming `@` outer claims heap content
                // the outer already owns (design.md § @ Bindings). A unit
                // variant (`x @ K.A`) binds nothing, so it claims nothing,
                // whichever pipeline checks it.
                if matches!(mode, ScrutineeMode::Owned)
                    && !is_variant_pattern
                    && !self.owned_at_binding_outers.is_empty()
                    && !self.is_copy_type_during_check(expected)
                {
                    self.report_at_binding_double_consume(name, &pattern.span);
                }
                self.reject_core_move_out_binding(name, &pattern.span, expected, mode);
                // The legacy backends bind a `mut ref name` as a copy, so a
                // write through it would be lost: only the v2 core takes it.
                if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source)
                    && self
                        .program
                        .mut_ref_binding_spans
                        .contains(&SpanKey::from_span(&pattern.span))
                {
                    self.type_error(
                        format!(
                            "`mut ref {name}` pattern bindings need the core ownership rules \
                             (core-semantics.md §4.6), which this check does not apply; without \
                             them the binding would be a copy"
                        ),
                        pattern.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                // v2 core §4.6: a plain binding of a `Copy` part copies it,
                // whatever the scrutinee, so it is a value and `*` on it is
                // an error (B-2026-10-24-36); `ref name` still borrows it.
                let copies = self.core_binding_copies(pattern, expected);
                // v2 core §4.6: a plain binding of a non-`Copy` part of a
                // `shared` value is a `ref` into the part, so it is typed as one,
                // exactly as the same binding over a `ref` scrutinee is. A
                // tuple of such bindings then holds the references, and
                // `match e { E.R { xs, ms } => (xs, ms) }` means the same
                // under `e: E` (a `shared` handle) as under `e: ref E`
                // (B-2026-11-05-40). A part that is itself a handle copies
                // the handle (§6.1), so it keeps its type. The MIR builder
                // already binds it by reference.
                let part_ref = (self.cli_lint_overrides.strict_core
                    || self.library_methods_from_source)
                    && matches!(mode, ScrutineeMode::Owned)
                    && !copies
                    && self.core_shared_part_depth > 0
                    && !self.copy_is_only_an_rc_retain(expected);
                let wrapped = if copies {
                    expected.clone()
                } else if part_ref {
                    ScrutineeMode::Ref.wrap_binding_ty(expected.clone())
                } else {
                    mode.wrap_binding_ty(expected.clone())
                };
                if part_ref {
                    self.record_node_type(pattern.id, &wrapped);
                }
                let binding_ty = self.lib_view_binding_ty(mode, wrapped.clone());
                if !copies
                    && !part_ref
                    && !matches!(binding_ty, Type::Ref(_) | Type::MutRef(_))
                    && !pattern.id.is_dummy()
                {
                    self.by_value_bindings
                        .insert(pattern.id, binding_ty.clone());
                }
                if self.library_methods_from_source
                    && matches!(binding_ty, Type::Ref(_) | Type::MutRef(_))
                    && !matches!(expected, Type::Ref(_) | Type::MutRef(_))
                    && !self.reads_as_value(expected)
                {
                    // The MIR builder binds it by reference whatever the
                    // instance (core semantics §4.6); a part that is `Copy`
                    // at its declared type still binds a copy.
                    self.record_node_type(pattern.id, &binding_ty);
                }
                // On the MIR pipeline a `Copy` part of a borrowed place
                // (`match v[i] { J.I(n) => .. }`) binds a copy, and `*n`
                // reads it as the binding, as `karac check`'s `ref` reads
                // through (B-2026-10-15-24).
                let lib_part_view = self.library_methods_from_source
                    && !self.cli_lint_overrides.strict_core
                    && self.current_scrutinee_core_borrowed
                    && matches!(mode, ScrutineeMode::Owned);
                let clone_view = (self.current_scrutinee_clone_view || lib_part_view)
                    && !matches!(binding_ty, Type::Ref(_) | Type::MutRef(_))
                    && self.is_copy_type_during_check(&binding_ty);
                self.local_scope.insert(name.clone(), binding_ty);
                if clone_view {
                    self.local_scope.mark_view(name);
                }
                self.mark_explicit_ref_pattern(name, pattern, &wrapped);
                // v2 core §4.6: a `ref name` binding, or any binding over a
                // place the function does not own, borrows its part; moving
                // it is §3.7's error, which the view rules report.
                if self.cli_lint_overrides.strict_core
                    && matches!(mode, ScrutineeMode::Owned)
                    && !copies
                    && (self.current_scrutinee_core_borrowed
                        || self.core_shared_depth > 0
                        || self
                            .program
                            .ref_binding_spans
                            .contains(&SpanKey::from_span(&pattern.span)))
                {
                    self.local_scope.mark_view(name);
                    if !self
                        .program
                        .ref_binding_spans
                        .contains(&SpanKey::from_span(&pattern.span))
                    {
                        self.pattern_view_bindings
                            .insert(SpanKey::from_span(&pattern.span));
                    }
                    // §4.6: over an owned local's element the binding is a
                    // `ref` too; a write through it needs `mut ref`
                    // (B-2026-11-18-47).
                    if let Some(text) = self.current_scrutinee_owned_index.clone() {
                        let key = SpanKey::from_span(&pattern.span);
                        if self.core_shared_depth == 0
                            && !self.program.ref_binding_spans.contains(&key)
                            && !self.program.mut_ref_binding_spans.contains(&key)
                            && !matches!(expected, Type::Error | Type::Never | Type::TypeParam(_))
                            && !self.copy_is_only_an_rc_retain(expected)
                        {
                            self.core_index_ref_bindings.push((
                                pattern.span,
                                name.clone(),
                                text,
                                self.core_shorthand_field,
                            ));
                        }
                    }
                } else if self.library_methods_from_source
                    && matches!(mode, ScrutineeMode::Owned)
                    && (self.core_shared_depth > 0
                        || self
                            .program
                            .ref_binding_spans
                            .contains(&SpanKey::from_span(&pattern.span)))
                {
                    // A part of a `shared` value binds as a `ref` the same way
                    // (core semantics §4.6; B-2026-10-18-30).
                    // The MIR pipeline binds an explicit `ref name` over an
                    // owned scrutinee through a reference (a `Copy` part by
                    // value), so `*name` reads through it as `karac check`'s
                    // view does (core semantics §4.6, §5.10; B-2026-10-20-24).
                    self.local_scope.mark_view(name);
                } else if self.cli_lint_overrides.strict_core
                    && matches!(mode, ScrutineeMode::Owned)
                    && !matches!(
                        expected,
                        Type::Ref(_)
                            | Type::MutRef(_)
                            | Type::Error
                            | Type::Never
                            | Type::TypeParam(_)
                    )
                    && !self.is_copy_type_during_check(expected)
                    && !self.copy_is_only_an_rc_retain(expected)
                {
                    // §4.6: a plain binding over an owned scrutinee moves
                    // its part out; `ref name` would borrow it instead.
                    self.core_pattern_moves.push(crate::resolver::TextEdit {
                        offset: pattern.span.offset,
                        length: 0,
                        replacement: if self.core_shorthand_field {
                            format!("{name}: ref ")
                        } else {
                            "ref ".to_string()
                        },
                    });
                }
                // The closure-kind walker's question, on both pipelines: could
                // this binding move its part out? A bare type parameter's
                // value counts, its move being decided per instantiation
                // (B-2026-10-25-13). A dotted unit variant binds nothing, so it
                // moves nothing on the MIR pipeline either (B-2026-11-07-13).
                if (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
                    && !(name.contains('.') && is_variant_pattern)
                    && matches!(mode, ScrutineeMode::Owned)
                    && self.core_shared_depth == 0
                    && !self
                        .program
                        .ref_binding_spans
                        .contains(&SpanKey::from_span(&pattern.span))
                    && !matches!(
                        expected,
                        Type::Ref(_) | Type::MutRef(_) | Type::Error | Type::Never
                    )
                    && !self.is_copy_type_during_check(expected)
                    && !self.copy_is_only_an_rc_retain(expected)
                {
                    self.pattern_may_move = true;
                }
                self.record_pattern_binding_borrow_mode(&pattern.span, mode, expected);
                self.record_pattern_binding_surface_types(pattern, expected);
            }
            PatternKind::Literal(lit) => {
                self.check_literal_pattern(lit, expected, &pattern.span);
            }
            PatternKind::TupleVariant { path, patterns } => {
                self.report_wrong_variant_root(path, expected, pattern.span);
                let mut peeled = expected;
                while let Type::Ref(inner) | Type::MutRef(inner) = peeled {
                    peeled = inner;
                }
                if self.report_struct_spelled_as_tuple_pattern(
                    path,
                    patterns,
                    peeled,
                    &pattern.span,
                ) {
                    for pat in patterns {
                        self.check_pattern_against(pat, &Type::Error, mode);
                    }
                    return;
                }
                if let (Type::Named { name, .. }, Some(v)) = (peeled, path.last()) {
                    if self.env.enums.contains_key(name) {
                        let (n, v) = (name.clone(), v.clone());
                        self.check_deprecated_variant_use(&n, &v, &pattern.span);
                    }
                }
                let variant_name = path.last().cloned().unwrap_or_default();
                if let Type::Named { name, args } = expected {
                    if let Some(enum_info) = self.env.enums.get(name).cloned() {
                        if let Some((_, VariantTypeInfo::Tuple(field_types))) =
                            enum_info.variants.iter().find(|(n, _)| n == &variant_name)
                        {
                            // Substitute the enum's generic params with the
                            // concrete args from the scrutinee's type so
                            // sub-patterns see the resolved payload type
                            // (e.g. `Err(e)` against `Result[i64, MyError]`
                            // sees `e: MyError`, not `e: TypeParam("E")`).
                            let subs: HashMap<String, SubstValue> = enum_info
                                .generic_params
                                .iter()
                                .cloned()
                                .zip(args.iter().cloned().map(SubstValue::Type))
                                .collect();
                            // B-2026-09-13-11 / -12 — design.md § Part 8 `Drop`
                            // rejects a move out of a value whose type has its
                            // own destructor, and (since the divergence those
                            // rows measured) that reaches an enum variant
                            // payload too. Only the positions this pattern
                            // BINDS count; a `_` or a literal test moves
                            // nothing.
                            let bound: Vec<(String, Type)> = patterns
                                .iter()
                                .zip(field_types.iter())
                                .filter_map(|(pat, ty)| {
                                    let PatternKind::Binding(n) = &pat.kind else {
                                        return None;
                                    };
                                    let resolved = if subs.is_empty() {
                                        ty.clone()
                                    } else {
                                        substitute_type_params(ty, &subs)
                                    };
                                    Some((n.clone(), resolved))
                                })
                                .collect();
                            // A match arm's body wins; the `if let` /
                            // `while let` block channel is consulted inside the
                            // rule when there is no arm expression.
                            let body = self.current_arm_body.clone();
                            self.reject_partial_move_variant_pattern(
                                pattern.span,
                                name,
                                &variant_name,
                                &bound,
                                body.as_deref(),
                                mode,
                            );
                            let no_move_out = self.core_no_move_out_reason(name, mode);
                            if let Some(reason) = &no_move_out {
                                self.core_no_move_out.push(reason.clone());
                            }
                            let into_shared = self.core_enters_shared(name, mode);
                            let part_of_shared = self.core_part_of_shared(name, mode);
                            if part_of_shared {
                                self.core_shared_part_depth += 1;
                            }
                            if into_shared {
                                self.core_shared_depth += 1;
                            }
                            for (pat, ty) in patterns.iter().zip(field_types.iter()) {
                                let resolved = if subs.is_empty() {
                                    ty.clone()
                                } else {
                                    substitute_type_params(ty, &subs)
                                };
                                self.check_pattern_against(pat, &resolved, mode);
                            }
                            if no_move_out.is_some() {
                                self.core_no_move_out.pop();
                            }
                            if into_shared {
                                self.core_shared_depth -= 1;
                            }
                            if part_of_shared {
                                self.core_shared_part_depth -= 1;
                            }
                            return;
                        }
                    }
                }
                // A distinct type's constructor (`UserId(n)` against a
                // `distinct type UserId = i64`) binds its one sub-pattern to
                // the base value, as `UserId(0)` already tests it
                // (design.md § Distinct Types; B-2026-11-18-19).
                if let Type::Named { name, .. } = peeled {
                    if *name == variant_name && patterns.len() == 1 {
                        if let Some(base) = self.env.distinct_base_of(peeled) {
                            self.check_pattern_against(&patterns[0], &base, mode);
                            return;
                        }
                    }
                }
                // Fallback: the scrutinee is not an enum that declares this
                // variant. When we can *prove* the scrutinee type cannot own
                // the variant (a primitive, a struct, an aggregate, or an
                // enum lacking it), this is a genuine type error — emit it
                // instead of silently binding, which used to let `karac
                // check` accept a program the interpreter then ICE'd on
                // (B-2026-07-17-6). The guard stays silent for `Type::Error`,
                // unresolved inference vars, generic params, and opaque types
                // so error-cascade suppression and generic code are never
                // falsely accused.
                if self.variant_pattern_scrutinee_mismatch(expected, &variant_name) {
                    let ctor = path.join(".");
                    let ctor_disp = if patterns.is_empty() {
                        ctor
                    } else {
                        format!("{ctor}(..)")
                    };
                    self.emit_pattern_scrutinee_mismatch(
                        &ctor_disp,
                        &variant_name,
                        expected,
                        &pattern.span,
                    );
                }
                // Bind sub-patterns to Error for recovery so the arm body
                // does not cascade "undefined variable" diagnostics.
                for pat in patterns {
                    self.check_pattern_against(pat, &Type::Error, mode);
                }
            }
            PatternKind::Struct {
                path,
                fields,
                has_rest,
            } => {
                self.report_wrong_variant_root(path, expected, pattern.span);
                let struct_name = path.last().cloned().unwrap_or_default();
                let mut peeled = expected;
                while let Type::Ref(inner) | Type::MutRef(inner) = peeled {
                    peeled = inner;
                }
                if let (Type::Named { name, .. }, Some(v)) = (peeled, path.last()) {
                    if self.env.enums.contains_key(name) {
                        let (n, v) = (name.clone(), v.clone());
                        self.check_deprecated_variant_use(&n, &v, &pattern.span);
                    }
                }

                // A struct VARIANT of the scrutinee's enum wins over a struct
                // of the same name. Every lookup below used to ask
                // `env.structs` first, so `Stmt.Match { cases }` read its
                // field types from the library's `Match` struct: `cases`
                // bound at an error type (MIR then refused the arm) and an
                // `i64` field bound as a borrow (B-2026-11-01-6).
                let variant_fields: Option<Vec<(String, Type)>> = match expected {
                    Type::Named { name, .. } => self.env.enums.get(name).and_then(|e| {
                        e.variants.iter().find(|(n, _)| n == &struct_name).and_then(
                            |(_, v)| match v {
                                VariantTypeInfo::Struct(fields) => Some(fields.clone()),
                                _ => None,
                            },
                        )
                    }),
                    _ => None,
                };
                let names_struct =
                    variant_fields.is_none() && self.env.structs.contains_key(&struct_name);

                // B-2026-11-25-13 — design.md §15 (6811): matching an opaque
                // foreign type's "fields" is field access by another name, so
                // it is refused with the field-access code. The sub-patterns
                // bind at the error type so the arm body does not cascade.
                if variant_fields.is_none()
                    && !names_struct
                    && self.env.opaque_foreign_types.contains(&struct_name)
                {
                    self.type_error(
                        format!(
                            "error[E_OPAQUE_TYPE_NO_FIELDS]: opaque foreign type \
                             '{struct_name}' has no fields visible to Kāra; the C side \
                             owns the layout, so a struct pattern cannot destructure \
                             it. Pass the reference to a foreign function declared in \
                             the same `unsafe extern {{ }}` block instead"
                        ),
                        pattern.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    for field in fields {
                        match &field.pattern {
                            Some(sub) => self.check_pattern_against(sub, &Type::Error, mode),
                            None => {
                                let synthetic = Pattern {
                                    id: crate::ids::NodeId::DUMMY,
                                    kind: PatternKind::Binding(field.name.clone()),
                                    span: field.span,
                                };
                                self.check_pattern_against(&synthetic, &Type::Error, mode);
                            }
                        }
                    }
                    return;
                }

                // B-2026-09-01-38 — design.md § Part 8 `Drop` rejects a
                // partial move out of a `Drop`-implementing struct, and a
                // struct pattern is one spelling of that move.
                if variant_fields.is_none() {
                    self.reject_partial_move_pattern(pattern.span, &struct_name, fields, mode);
                }

                // `#[non_exhaustive]` slice 4 pattern half — cross-package
                // exhaustive struct pattern (no `..`) on a `#[non_exhaustive]`
                // struct is rejected with the `..`-insertion fix-it. Mirrors
                // the slice-4 literal half in `infer_struct_literal`: same
                // `is_non_exhaustive && defining_stdlib_origin && !current_fn_stdlib_origin`
                // condition, applied at the pattern check site. The fix-it
                // points at inserting `..` before the closing brace so the
                // pattern keeps matching when the defining package adds
                // fields.
                let outside = self
                    .env
                    .structs
                    .get(&struct_name)
                    .filter(|_| names_struct)
                    .is_some_and(|info| {
                        info.is_non_exhaustive
                            && self.sees_from_outside(&struct_name, info.defining_stdlib_origin)
                    });
                {
                    if outside && !*has_rest {
                        let fix_it = non_exhaustive_pattern_fix_it(&pattern.span, fields);
                        self.type_error_with_fix_it(
                            format!(
                                "error[E_NON_EXHAUSTIVE_CROSS_PACKAGE_PATTERN]: \
                                 cannot exhaustively destructure `{name}` — \
                                 `{name}` is `#[non_exhaustive]` and defined \
                                 in another package, so its field set may \
                                 grow. Add `..` before the closing `}}` to \
                                 leave room for future fields (e.g. \
                                 `{name} {{ ..your_fields.., .. }}`). See \
                                 design.md § `#[non_exhaustive]` for \
                                 Evolvable Public Types.",
                                name = struct_name
                            ),
                            pattern.span,
                            TypeErrorKind::NonExhaustiveCrossPackagePattern,
                            fix_it,
                        );
                    }
                }

                // B-2026-09-30-9 — a struct pattern over a GENERIC struct
                // records its instantiated type at its own span, solely so
                // codegen can SIZE it when it sits inside a variant payload
                // (`E.A { x: G { v, n }, .. }` over `E[G[String]]`). Codegen's
                // layout arms otherwise read the erased declaration, one word
                // per field, and rebuilt a `String` field out of the envelope.
                // Written to `pattern_binding_inner_types` for the same reasons
                // as the wildcard arm above: looked up by span, carried and
                // substituted by the monomorph swap. `pattern_binding_types` is
                // not written: a struct pattern is not a binding.
                if let Type::Named { name, args, .. } = expected {
                    if name == &struct_name
                        && !args.is_empty()
                        && self.env.structs.contains_key(&struct_name)
                    {
                        self.pattern_binding_inner_types.insert(
                            SpanKey::from_span(&pattern.span),
                            Self::type_to_type_expr(expected),
                        );
                    }
                }

                // Look up struct or enum variant
                let field_types: Option<Vec<(String, Type)>> = if variant_fields.is_some() {
                    variant_fields
                } else {
                    self.env.structs.get(&struct_name).map(|info| {
                        info.fields
                            .iter()
                            .map(|(n, t, _)| (n.clone(), t.clone()))
                            .collect()
                    })
                };

                // Substitute the head's generic params with the scrutinee's
                // concrete args, exactly as the `TupleVariant` arm above does
                // (B-2026-08-21-51). Without this a STRUCT-shaped variant's
                // sub-patterns saw the DECLARED param — `DiscriminantError[u8]`
                // bound `value` at `D`, so `value as i64` was refused with
                // "cannot cast 'D' to 'i64'" while the tuple-shaped `Err(e)`
                // against `Result[i64, MyError]` resolved correctly. Generic
                // structs take the same path and had the same gap.
                let head_params: Vec<String> = if let Some(info) =
                    self.env.structs.get(&struct_name).filter(|_| names_struct)
                {
                    info.generic_params.clone()
                } else if let Type::Named { name, .. } = expected {
                    self.env
                        .enums
                        .get(name)
                        .map(|e| e.generic_params.clone())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let field_types = field_types.map(|ft| {
                    let args: &[Type] = match expected {
                        Type::Named { args, .. } => args,
                        _ => &[],
                    };
                    // An arity mismatch means the scrutinee is not a solved
                    // instantiation of this head (an unannotated literal, or an
                    // error type). Leave the declared types alone rather than
                    // substitute a wrong-length arg list.
                    if head_params.is_empty() || head_params.len() != args.len() {
                        return ft;
                    }
                    let subs: HashMap<String, SubstValue> = head_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned().map(SubstValue::Type))
                        .collect();
                    ft.into_iter()
                        .map(|(n, t)| {
                            let r = substitute_type_params(&t, &subs);
                            (n, r)
                        })
                        .collect()
                });

                // The declaring type: the enum for a struct variant
                // (`H.Y { v }`), the struct itself otherwise.
                let owner_name = match expected {
                    Type::Named { name, .. } => name.clone(),
                    _ => struct_name.clone(),
                };
                let no_move_out = self.core_no_move_out_reason(&owner_name, mode);
                if let Some(reason) = &no_move_out {
                    self.core_no_move_out.push(reason.clone());
                }
                let into_shared = self.core_enters_shared(&owner_name, mode);
                let part_of_shared = self.core_part_of_shared(&owner_name, mode);
                if part_of_shared {
                    self.core_shared_part_depth += 1;
                }
                if into_shared {
                    self.core_shared_depth += 1;
                }
                if let Some(ft) = field_types {
                    for field in fields {
                        let field_ty = ft
                            .iter()
                            .find(|(n, _)| n == &field.name)
                            .map(|(_, t)| t.clone())
                            .unwrap_or(Type::Error);
                        if let Some(ref sub_pattern) = field.pattern {
                            self.check_pattern_against(sub_pattern, &field_ty, mode);
                        } else {
                            // Shorthand `Point { items }`: codegen synthesizes a
                            // leaf `Pattern { Binding(field.name), span:
                            // field.span }` (pattern_binding.rs Struct arm), so
                            // run an identical synthetic binding through
                            // `check_pattern_against` here. The `Binding` arm
                            // records `pattern_binding_types` / the inner-element
                            // table / the borrow mode against that exact span,
                            // AND applies the cannot-double-consume `@` rule —
                            // the same surface every other leaf binding gets.
                            // Without this the shorthand field carried only a
                            // borrow-mode entry, so codegen's leaf arm had no
                            // type for it and could neither dispatch methods
                            // (`items.len()` → "no handler for method") nor
                            // register its scope-exit cleanup (the
                            // struct-destructure heap-field leak). Subsumes the
                            // previously-inlined double-consume + borrow-mode
                            // writes (now the single Binding-arm path). The
                            // explicit `items: x` form already routed here via
                            // its sub-pattern; this brings shorthand to parity.
                            let synthetic = Pattern {
                                id: crate::ids::NodeId::DUMMY,
                                kind: PatternKind::Binding(field.name.clone()),
                                span: field.span,
                            };
                            self.core_shorthand_field = true;
                            self.check_pattern_against(&synthetic, &field_ty, mode);
                            self.core_shorthand_field = false;
                        }
                        // B-2026-09-30-14 — a struct-pattern LEAF typed by a
                        // bare generic parameter (`v` in `G { v, .. }` over
                        // `G[T]` inside `fn f[T]`) records the parameter
                        // itself, as the tuple leaf below does (B-2026-09-17-24),
                        // so the monomorph can substitute it. Nothing else
                        // recorded a type for it, so at `T = String` the leaf
                        // registered no buffer free, the match cleanup could
                        // not disarm the source for it, and handing the leaf
                        // back freed the buffer twice.
                        let leaf_span = match &field.pattern {
                            None => Some(field.span),
                            Some(p) if matches!(p.kind, PatternKind::Binding(_)) => Some(p.span),
                            Some(_) => None,
                        };
                        if let (Some(span), Type::TypeParam(_)) = (leaf_span, &field_ty) {
                            self.pattern_binding_inner_types.insert(
                                SpanKey::from_span(&span),
                                Self::type_to_type_expr(&field_ty),
                            );
                        }
                    }
                }
                if no_move_out.is_some() {
                    self.core_no_move_out.pop();
                }
                if into_shared {
                    self.core_shared_depth -= 1;
                }
                if part_of_shared {
                    self.core_shared_part_depth -= 1;
                }
            }
            PatternKind::Tuple(patterns) => {
                // A tuple pattern over a value whose type a later use fixes
                // (`Some((end, val))` over `heap.peek()` before the first
                // `heap.push((e, v))`) makes the variable a tuple of fresh
                // variables, one per part, as Rust's inference does; the
                // parts are then solved by that later use. Left unsolved,
                // the leaves had no type at all and the MIR builder refused
                // the program with "a type that failed to check is not
                // lowered yet" (kata 2054).
                let solved;
                let expected = match self.resolved_now(expected) {
                    Type::TypeVar(_) => {
                        let parts: Vec<Type> =
                            patterns.iter().map(|_| self.env.fresh_type_var()).collect();
                        let tuple = Type::Tuple(parts);
                        super::inference::unify_types(
                            expected,
                            &tuple,
                            &mut self.env.substitutions,
                            &mut self.env.const_substitutions,
                        );
                        solved = tuple;
                        &solved
                    }
                    _ => expected,
                };
                if let Type::Tuple(types) = expected {
                    // The scrutinee's own tuple literal, at the top level only:
                    // a nested tuple pattern sees `None`.
                    let parts = self.scrutinee_tuple_parts_borrowed.take();
                    let outer_borrowed = self.current_scrutinee_core_borrowed;
                    for (i, (pat, ty)) in patterns.iter().zip(types.iter()).enumerate() {
                        match parts.as_ref().and_then(|p| p.get(i)) {
                            Some(super::ScrutineePart::Leaf(b)) => {
                                self.current_scrutinee_core_borrowed = outer_borrowed || *b;
                            }
                            Some(super::ScrutineePart::Tuple(sub)) => {
                                self.scrutinee_tuple_parts_borrowed = Some(sub.clone());
                            }
                            None => {}
                        }
                        self.check_pattern_against(pat, ty, mode);
                        self.current_scrutinee_core_borrowed = outer_borrowed;
                        self.scrutinee_tuple_parts_borrowed = None;
                        // B-2026-09-17-24 — a tuple LEAF typed by a bare
                        // generic parameter (`a` in `Some((a, b))` over
                        // `Option[(T, i64)]`) records the parameter itself, so
                        // the monomorph can substitute it. Nothing else
                        // recorded a type for it, and codegen sized the leaf at
                        // its one-word default: a heap-bearing `T` boxes the
                        // payload, the debox predicate never fired, and `b` was
                        // read out of the envelope (`0` for `9`).
                        // `pattern_binding_types` is deliberately NOT written,
                        // as for a wildcard: codegen reads this only through
                        // `mono_payload_binding_type_expr_for`, under an active
                        // substitution. Tuple leaves ONLY -- a bare `v => ..`
                        // arm over a `T` scrutinee is a different shape, whose
                        // binding already aliases the whole value.
                        if matches!(pat.kind, PatternKind::Binding(_))
                            && matches!(ty, Type::TypeParam(_))
                        {
                            self.pattern_binding_inner_types
                                .insert(SpanKey::from_span(&pat.span), Self::type_to_type_expr(ty));
                        }
                    }
                    self.scrutinee_tuple_parts_borrowed = parts;
                }
            }
            PatternKind::RangePattern {
                start,
                end,
                inclusive,
            } => {
                // No bindings, but resolve any const-named bounds and run
                // the const-resolution / bound-ordering / type-matching
                // checks (design.md § Range Patterns, v60 item 51 slices
                // 3–5).
                self.check_range_pattern_bounds(
                    start.as_ref(),
                    end.as_ref(),
                    *inclusive,
                    expected,
                    &pattern.span,
                );
            }
            PatternKind::AtBinding {
                name,
                pattern: inner,
                by_ref,
            } => {
                // `ref name @ PATTERN` flips the whole subtree to borrow
                // mode (design.md § @ Bindings, "Explicit `ref` on the
                // `@` binding") — the outer alias is `ref T` and every
                // inner binding borrows into the (still-owned) scrutinee.
                let effective_mode = if *by_ref { ScrutineeMode::Ref } else { mode };
                let binding_ty = self.lib_view_binding_ty(
                    effective_mode,
                    effective_mode.wrap_binding_ty(expected.clone()),
                );
                self.local_scope.insert(name.clone(), binding_ty);
                // The `name @` outer alias is recorded against the outer
                // pattern's span; the inner sub-pattern records its own
                // bindings via the recursive call. The surface-type
                // side-tables make `x.field` / method dispatch on the
                // alias work in codegen (pre-existing silent-zero gap,
                // surfaced by the slice-4 E2E: the alias was never
                // registered in `var_type_names`).
                self.record_pattern_binding_borrow_mode(&pattern.span, effective_mode, expected);
                self.record_pattern_binding_surface_types(pattern, expected);
                // Cannot-double-consume rule (design.md § @ Bindings,
                // "Owned scrutinee"): a consuming `@` outer owns the whole
                // value, so any by-move non-Copy binding inside the
                // sub-pattern would own the same heap content twice.
                let consuming_outer = !*by_ref
                    && matches!(effective_mode, ScrutineeMode::Owned)
                    && !self.is_copy_type_during_check(expected);
                if consuming_outer {
                    // A nested consuming `@` is itself an inner by-move
                    // claim against the nearest enclosing outer (slice 8
                    // granularity: `outer @ Foo { f: inner @ Bar(v) }`
                    // reports `inner` against `outer`, then `v` against
                    // `inner` via the recursion below).
                    self.report_at_binding_double_consume(name, &pattern.span);
                    self.owned_at_binding_outers
                        .push((name.clone(), pattern.span));
                }
                self.check_pattern_against(inner, expected, effective_mode);
                if consuming_outer {
                    self.owned_at_binding_outers.pop();
                }
            }
            PatternKind::Or(alternatives) => {
                // Each alternative's bindings as it typed them: one name is
                // one variable whichever alternative matched, so it has one
                // type and one mode (design.md §5 Or-patterns). The arm's
                // body was checked against the last alternative's, and the
                // MIR builder stored every alternative's value into one
                // local (B-2026-11-17-29).
                let mut typed: Vec<Vec<(String, Type, bool)>> = Vec::new();
                for alt in alternatives {
                    self.check_pattern_against(alt, expected, mode);
                    let names = alt.binding_names();
                    typed.push(
                        names
                            .into_iter()
                            .filter(|n| {
                                n != "_" && !n.contains('.') && !self.is_known_unit_variant(n)
                            })
                            .filter_map(|n| {
                                let t = self
                                    .local_scope
                                    .scopes
                                    .iter()
                                    .rev()
                                    .find_map(|m| m.get(&n))?
                                    .clone();
                                // A `ref d` over an owned scrutinee is
                                // typed `D` and marked; it still borrows.
                                let borrows = self.local_scope.is_ref_pattern(&n)
                                    || matches!(t, Type::Ref(_) | Type::MutRef(_));
                                Some((n, self.resolved_now(&t), borrows))
                            })
                            .collect(),
                    );
                }
                if !self.check_or_pattern_names(alternatives) {
                    self.check_or_pattern_types(alternatives, &typed);
                }
            }
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                let (element_ty, rest_ty) =
                    self.slice_pattern_types(prefix, rest, suffix, expected, &pattern.span);
                // Over a `Vec[T]` or a `Slice[T]` the pattern sees a view:
                // every element binding is a `ref` and nothing moves out,
                // even under an owned scrutinee (design.md § Slice and array
                // patterns, B-2026-11-17-30). An owned `Array[T, N]`
                // destructures like a tuple.
                let viewed = matches!(mode, ScrutineeMode::Owned)
                    && !matches!(
                        self.resolved_now(expected),
                        Type::Array { .. } | Type::Error
                    );
                let elem_mode = if viewed { ScrutineeMode::Ref } else { mode };
                for pat in prefix.iter().chain(suffix.iter()) {
                    // A `mut ref name` element binds a writable reference
                    // into the element, as `..mut ref rest` binds a writable
                    // view; whether the place may be borrowed mutably is the
                    // borrow checker's question (design.md § Slice and array
                    // patterns, B-2026-11-24-36).
                    let explicit_mut = viewed
                        && matches!(pat.kind, PatternKind::Binding(_))
                        && self
                            .program
                            .mut_ref_binding_spans
                            .contains(&SpanKey::from_span(&pat.span));
                    let m = if explicit_mut {
                        ScrutineeMode::MutRef
                    } else {
                        elem_mode
                    };
                    self.check_pattern_against(pat, &element_ty, m);
                }
                if let Some(RestPattern::Bound(name, mut_ref)) = rest {
                    // Slice-rest mutability propagation
                    // (design.md § Slice and array patterns > Mutability
                    // propagation, lines 7657–7661): a `..rest` over a
                    // `Vec[T]` / `Slice[T]` produces `Slice[T]`
                    // (immutable) under `Owned` / `Ref` and
                    // `mut Slice[T]` under `MutRef`; over an
                    // `Array[T, N]` the rest binds `Array[T, K]` under
                    // `Owned`, `ref Array[T, K]` under `Ref`, and
                    // `mut ref Array[T, K]` under `MutRef`. Generic
                    // `wrap_binding_ty` skips `Type::Slice` (so struct
                    // fields typed `Slice[T]` are never elevated) —
                    // the rest binding's source is the freshly
                    // synthesised window, so the elevation rule is
                    // applied locally here.
                    // `..mut ref rest` asks for the mutable view whatever the
                    // scrutinee's mode; whether the place may be borrowed
                    // mutably is the borrow checker's question, as for any
                    // `mut ref` (B-2026-11-17-30).
                    let mode = if *mut_ref {
                        ScrutineeMode::MutRef
                    } else {
                        mode
                    };
                    let binding_ty = match (mode, rest_ty) {
                        (ScrutineeMode::MutRef, Type::Slice { element, .. }) => Type::Slice {
                            element,
                            mutable: true,
                        },
                        // The rest binding borrows, never moves, even under
                        // an owned scrutinee: over an owned array it is a
                        // `ref Array[T, K]` into it (design.md § Slice and
                        // array patterns, review ruling, B-2026-11-25-44).
                        (ScrutineeMode::Owned, ty @ Type::Array { .. }) => Type::Ref(Box::new(ty)),
                        (m, ty) => m.wrap_binding_ty(ty),
                    };
                    self.local_scope.insert(name.clone(), binding_ty);
                }
            }
        }
    }

    /// True iff `name` is a **unit** variant of some known enum. Used by the
    /// `Binding` arm of `check_pattern_against` to decide whether a bare
    /// PascalCase name is a unit-variant *pattern* (which the interpreter's
    /// structural matcher treats it as) rather than a fresh binding.
    /// (B-2026-07-17-6.)
    /// v2 core §3.7: the description of `type_name` when it is a type no
    /// part may be moved out of — a `shared` type, or one with a `Drop`
    /// body — and the pattern destructures an owned value of it. `None`
    /// outside the strict commands.
    fn core_no_move_out_reason(&self, type_name: &str, mode: ScrutineeMode) -> Option<String> {
        if !self.cli_lint_overrides.strict_core
            || !matches!(mode, ScrutineeMode::Owned)
            || self.current_scrutinee_core_borrowed
            || self.core_shared_depth > 0
            || self.name_is_shared_decl(type_name)
        {
            return None;
        }
        let has_drop =
            self.env.impls.iter().any(|imp| {
                imp.trait_name.as_deref() == Some("Drop") && imp.target_type == type_name
            });
        has_drop.then(|| format!("'{type_name}', which has a `Drop` body"))
    }

    /// v2 core §4.6: destructuring a `shared` value counts as a `ref`
    /// scrutinee, so every binding under it borrows its part (and moving one
    /// is §3.7's error, which the view rules report).
    /// [`Self::check_pattern_against`] for the pattern of `scrutinee`,
    /// recording it in `core_moving_scrutinees` when a binding moves a part
    /// out of it.
    pub(super) fn check_scrutinee_pattern(
        &mut self,
        pattern: &Pattern,
        ty: &Type,
        mode: ScrutineeMode,
        scrutinee: &Expr,
    ) {
        let prev = std::mem::take(&mut self.core_pattern_moves);
        let prev_may_move = std::mem::take(&mut self.pattern_may_move);
        // A tuple literal scrutinee lends each element it borrows on its own:
        // `(Some(i), Some(j))` over `(m.get(a), m.get(b))` binds `ref`s,
        // as `Some(i)` over `m.get(a)` does (B-2026-10-12-16).
        let prev_parts = self.scrutinee_tuple_parts_borrowed.take();
        if self.cli_lint_overrides.strict_core {
            if let ExprKind::Tuple(elems) = &scrutinee.kind {
                let parts = self.scrutinee_parts(elems);
                self.scrutinee_tuple_parts_borrowed = Some(parts);
            }
        }
        let prev_ok = self
            .current_scrutinee_ok_fix
            .replace((scrutinee.span, ty.clone()));
        // B-2026-12-30-4: `if let Some(j) = m[k]` over a Map index.
        let map_index = match &scrutinee.kind {
            ExprKind::Index { object, .. } => {
                let mut ty = self.expr_types.get(&SpanKey::from_span(&object.span));
                while let Some(Type::Ref(inner) | Type::MutRef(inner)) = ty {
                    ty = Some(inner);
                }
                matches!(ty, Some(Type::Named { name, .. }) if name == "Map" || name == "SortedMap")
            }
            _ => false,
        };
        let top_spans = if map_index {
            match &pattern.kind {
                PatternKind::Or(alts) => alts.iter().map(|a| a.span).collect(),
                _ => vec![pattern.span],
            }
        } else {
            Vec::new()
        };
        let prev_map_index = std::mem::replace(&mut self.current_scrutinee_map_index, top_spans);
        let owned_index = if self.cli_lint_overrides.strict_core {
            self.scrutinee_owned_index(scrutinee)
        } else {
            None
        };
        let prev_index = std::mem::replace(&mut self.current_scrutinee_owned_index, owned_index);
        let errors_before = self.errors.len();
        self.check_pattern_against(pattern, ty, mode);
        self.last_pattern_had_error = self.errors.len() > errors_before;
        self.current_scrutinee_owned_index = prev_index;
        self.current_scrutinee_ok_fix = prev_ok;
        self.current_scrutinee_map_index = prev_map_index;
        self.scrutinee_tuple_parts_borrowed = prev_parts;
        // On the MIR pipeline a pattern over a view (a bare `for` element,
        // or a part of one) binds views too, so `*f` reads one as `karac
        // check` reads the `ref` it binds (B-2026-10-23-8).
        if self.library_methods_from_source && !self.cli_lint_overrides.strict_core {
            let mut root = scrutinee;
            while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
                &root.kind
            {
                root = object;
            }
            if matches!(&root.kind, ExprKind::Identifier(n) if self.local_scope.is_view(n)) {
                for n in pattern.binding_names() {
                    let value = self
                        .local_scope
                        .lookup(&n)
                        .is_some_and(|t| !matches!(t, Type::Ref(_) | Type::MutRef(_)));
                    if value {
                        self.local_scope.mark_view(&n);
                    }
                }
            }
        }
        // §4.6: a binding into a `for` element that `.into_iter()` would make
        // owned is fixed by the same `.into_iter()`.
        if self.cli_lint_overrides.strict_core {
            let inherited = self.core_for_into_iter_fix(scrutinee);
            let depth = self.local_scope.depth();
            for n in pattern.binding_names() {
                match inherited {
                    Some(at) if self.local_scope.is_view(&n) => {
                        self.core_for_into_iter.insert(n, (at, depth));
                    }
                    _ => {
                        self.core_for_into_iter.remove(&n);
                    }
                }
            }
        }
        self.mark_d5_parts(pattern, scrutinee);
        let moves = std::mem::replace(&mut self.core_pattern_moves, prev);
        if std::mem::replace(&mut self.pattern_may_move, prev_may_move) {
            self.moving_scrutinees
                .insert(SpanKey::from_span(&scrutinee.span));
        }
        if !moves.is_empty() {
            self.core_moving_scrutinees
                .entry(SpanKey::from_span(&scrutinee.span))
                .or_default()
                .extend(moves);
        }
    }

    /// Each element of a tuple-literal scrutinee: borrowed or not, or a
    /// nested tuple literal (B-2026-10-12-16).
    fn scrutinee_parts(&self, elems: &[Expr]) -> Vec<super::ScrutineePart> {
        elems
            .iter()
            .map(|e| match &e.kind {
                ExprKind::Tuple(inner) => super::ScrutineePart::Tuple(self.scrutinee_parts(inner)),
                _ => super::ScrutineePart::Leaf(self.scrutinee_core_borrowed(e)),
            })
            .collect()
    }

    /// v2 core §4.6: mark a binding an explicit `ref name` pattern made
    /// (not `mut ref name`) and typed as its part, so a tuple literal holds
    /// it as the reference it is (B-2026-11-06-4).
    fn mark_explicit_ref_pattern(&mut self, name: &str, pattern: &Pattern, ty: &Type) {
        let key = SpanKey::from_span(&pattern.span);
        if (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
            && self.program.ref_binding_spans.contains(&key)
            && !self.program.mut_ref_binding_spans.contains(&key)
            && !matches!(ty, Type::Ref(_) | Type::MutRef(_))
        {
            self.local_scope.mark_ref_pattern(name);
        }
    }

    /// [`Self::core_enters_shared`] without its borrowed-scrutinee
    /// exception: the pattern takes apart a `shared` value, so a plain
    /// binding of a non-`Copy` part is a `ref` (core semantics §4.6).
    fn core_part_of_shared(&self, type_name: &str, mode: ScrutineeMode) -> bool {
        (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
            && matches!(mode, ScrutineeMode::Owned)
            && self.name_is_shared_decl(type_name)
    }

    fn core_enters_shared(&self, type_name: &str, mode: ScrutineeMode) -> bool {
        (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
            && matches!(mode, ScrutineeMode::Owned)
            && !self.current_scrutinee_core_borrowed
            && self.name_is_shared_decl(type_name)
    }

    /// v2 core §3.7 / §4.6: a plain binding of a non-`Copy` part of a type
    /// with a `Drop` body would move that part out. It must borrow instead (`ref name`); `karac fix` inserts the
    /// `ref`.
    fn reject_core_move_out_binding(
        &mut self,
        name: &str,
        span: &Span,
        ty: &Type,
        mode: ScrutineeMode,
    ) {
        let Some(reason) = self.core_no_move_out.last().cloned() else {
            return;
        };
        if !matches!(mode, ScrutineeMode::Owned)
            || self
                .program
                .ref_binding_spans
                .contains(&SpanKey::from_span(span))
            || matches!(
                ty,
                Type::Error
                    | Type::Never
                    | Type::Ref(_)
                    | Type::MutRef(_)
                    | Type::Slice { .. }
                    | Type::Function { .. }
                    | Type::TypeParam(_)
            )
            || self.is_copy_type_during_check(ty)
            || self.copy_is_only_an_rc_retain(ty)
        {
            return;
        }
        let replacement = if self.core_shorthand_field {
            format!("{name}: ref ")
        } else {
            "ref ".to_string()
        };
        let fix_it = crate::typechecker::FixIt {
            span: Span {
                offset: span.offset,
                length: 0,
                line: span.line,
                column: span.column,
            },
            replacement,
        };
        let note = self.core_rule_allow_note(crate::lints::CORE_RULE_LINTS);
        self.type_error_with_fix_it(
            format!(
                "cannot move '{name}' out of {reason} (core-semantics.md §3.7): bind it \
                 as `ref {name}` to borrow it, or `.clone()` it inside the arm{note}"
            ),
            *span,
            TypeErrorKind::MoveOutOfNoMovePlace,
            fix_it,
        );
    }

    /// A type name through import renames and type aliases.
    fn canonical_type_name(&self, name: &str) -> String {
        let mut n = name.to_string();
        for _ in 0..8 {
            if let Some(c) = self.env.type_alias_canonical.get(&n) {
                n = c.clone();
            } else if let Some(Type::Named { name: t, .. }) = self
                .env
                .type_aliases
                .get(&n)
                .filter(|t| !matches!(t, Type::Named { name, .. } if *name == n))
            {
                n = t.clone();
            } else {
                break;
            }
        }
        n
    }

    /// A dotted variant pattern names a variant of the enum before its last
    /// segment (design.md § Enums: `E.V` is `E`'s `V`). When that is a
    /// known enum other than the scrutinee's, the pattern cannot match, even
    /// where the scrutinee's enum has a variant of the same name: report it
    /// and say so (B-2026-10-27-27). Silent for `Self`, a name no enum has
    /// (a module path, a renamed library type), and a scrutinee that is not
    /// a known enum, whose own checks speak for them.
    fn report_wrong_variant_root(&mut self, path: &[String], expected: &Type, span: Span) -> bool {
        let [.., root, variant] = path else {
            return false;
        };
        let mut ty = expected;
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        let Type::Named { name, .. } = ty else {
            return false;
        };
        let own = self.canonical_type_name(name);
        let named = self.canonical_type_name(root);
        if root == "Self"
            || named == own
            || !self.env.enums.contains_key(&own)
            || !self.env.enums.contains_key(&named)
        {
            return false;
        }
        let own_has = self.env.enums[&own]
            .variants
            .iter()
            .any(|(vn, _)| vn == variant);
        let hint = if own_has {
            format!("; the scrutinee's own variant is `{own}.{variant}`")
        } else {
            String::new()
        };
        self.type_error(
            format!(
                "pattern `{}` names a variant of `{named}`, but the scrutinee has type `{}`, \
                 so it can never match{hint}",
                path.join("."),
                type_display(expected),
            ),
            span,
            TypeErrorKind::PatternScrutineeMismatch,
        );
        true
    }

    /// design.md §5 Or-patterns: "Every alternative must bind the same names
    /// with the same types. `A(x) | B(y)` is an error" (B-2026-11-04-60; it
    /// was accepted, and an arm reading `y` after matching `A` reads nothing).
    /// [`Self::check_or_pattern_names`]'s twin for types: a name bound by
    /// every alternative has one type across them, its mode included
    /// (`T.L(ref d) | T.R(d)` binds a `ref D` and a `D`). A literal still
    /// being inferred takes the other alternative's type.
    fn check_or_pattern_types(
        &mut self,
        alternatives: &[Pattern],
        typed: &[Vec<(String, Type, bool)>],
    ) {
        let Some(first) = typed.first() else {
            return;
        };
        for (alt, binds) in alternatives.iter().zip(typed).skip(1) {
            for (name, ty, borrows) in binds {
                let Some((_, want, want_borrows)) = first.iter().find(|(n, _, _)| n == name) else {
                    continue;
                };
                if borrows != want_borrows {
                    self.type_error(
                        format!(
                            "`{name}` borrows in one alternative of this or-pattern and takes \
                             the value in another (`ref {name}` beside `{name}`); every \
                             alternative binds each name in the same mode, since the arm reads \
                             one `{name}` whichever matched (design.md §5 Or-patterns). Write \
                             `ref {name}` in every alternative, or in none"
                        ),
                        alt.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return;
                }
                if matches!(want, Type::Error) || matches!(ty, Type::Error) {
                    continue;
                }
                if super::exprs::contains_type_var(want) || super::exprs::contains_type_var(ty) {
                    if super::inference::unify_types(
                        want,
                        ty,
                        &mut self.env.substitutions,
                        &mut self.env.const_substitutions,
                    ) {
                        continue;
                    }
                } else if want == ty {
                    continue;
                }
                let span = alt.span;
                self.type_error(
                    format!(
                        "`{name}` is `{}` in one alternative of this or-pattern and `{}` in \
                         another; every alternative binds each name with the same type and \
                         the same mode, since the arm reads one `{name}` whichever matched \
                         (design.md §5 Or-patterns). Match the alternatives in separate arms",
                        type_display(want),
                        type_display(ty),
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                );
                return;
            }
        }
    }

    /// Whether it reported.
    fn check_or_pattern_names(&mut self, alternatives: &[Pattern]) -> bool {
        let names = |p: &Pattern| -> std::collections::BTreeSet<String> {
            p.binding_names()
                .into_iter()
                // A qualified unit variant (`Val.Nil`) reads as a binding
                // leaf; it binds nothing.
                .filter(|n| n != "_" && !n.contains('.') && !self.is_known_unit_variant(n))
                .collect()
        };
        let Some(first) = alternatives.first() else {
            return false;
        };
        let want = names(first);
        for alt in &alternatives[1..] {
            let got = names(alt);
            if got == want {
                continue;
            }
            let missing: Vec<String> = want
                .symmetric_difference(&got)
                .map(|n| format!("`{n}`"))
                .collect();
            self.type_error(
                format!(
                    "every alternative of an or-pattern binds the same names (design.md §5 \
                     Or-patterns): {} {} bound in one alternative and not in another",
                    missing.join(", "),
                    if missing.len() == 1 { "is" } else { "are" },
                ),
                alt.span,
                TypeErrorKind::TypeMismatch,
            );
            return true;
        }
        false
    }

    /// `Name(a, b)` as the pattern of a struct `Name` of two named fields,
    /// Rust's tuple-struct spelling: the refusal carries the struct pattern
    /// `Name { f: a, g: b }`, in the fields' order, as its fix
    /// ([`Self::tuple_spelled_struct`]). Whether it reported.
    fn report_struct_spelled_as_tuple_pattern(
        &mut self,
        path: &[String],
        patterns: &[Pattern],
        scrutinee: &Type,
        span: &Span,
    ) -> bool {
        let [name] = path else {
            return false;
        };
        if !matches!(scrutinee, Type::Named { name: n, .. } if n == name) {
            return false;
        }
        let Some(fields) = self.tuple_spelled_struct(name) else {
            return false;
        };
        if fields.len() != patterns.len() || patterns.is_empty() {
            return false;
        }
        let first = fields[0].clone();
        let mut edits = Vec::new();
        let mut from = span.offset + name.len();
        for (i, (p, f)) in patterns.iter().zip(&fields).enumerate() {
            let lead = if i == 0 { " { " } else { ", " };
            edits.push(crate::resolver::TextEdit {
                offset: from,
                length: p.span.offset.saturating_sub(from),
                replacement: format!("{lead}{f}: "),
            });
            from = p.span.offset + p.span.length;
        }
        edits.push(crate::resolver::TextEdit {
            offset: from,
            length: (span.offset + span.length).saturating_sub(from),
            replacement: " }".to_string(),
        });
        self.type_error(
            format!(
                "`{name}` is a struct, not a tuple: its fields have names, so its pattern is \
                 `{name} {{ {first}: … }}`"
            ),
            *span,
            TypeErrorKind::PatternScrutineeMismatch,
        );
        self.error_fix_diffs.insert(SpanKey::from_span(span), edits);
        true
    }

    /// Whether `pat` holds a [`Self::report_struct_spelled_as_tuple_pattern`]
    /// pattern: refused with its fix, it is not also a refutable `let`.
    pub(super) fn holds_struct_spelled_as_tuple(&self, pat: &Pattern) -> bool {
        match &pat.kind {
            PatternKind::TupleVariant { path, patterns } => {
                let spelled = match path.as_slice() {
                    [n] => {
                        !self
                            .env
                            .enums
                            .values()
                            .any(|e| e.variants.iter().any(|(v, _)| v == n))
                            && self
                                .tuple_spelled_struct(n)
                                .is_some_and(|fs| fs.len() == patterns.len())
                    }
                    _ => false,
                };
                spelled
                    || patterns
                        .iter()
                        .any(|p| self.holds_struct_spelled_as_tuple(p))
            }
            PatternKind::Tuple(ps) => ps.iter().any(|p| self.holds_struct_spelled_as_tuple(p)),
            PatternKind::AtBinding { pattern, .. } => self.holds_struct_spelled_as_tuple(pattern),
            PatternKind::Struct { fields, .. } => fields.iter().any(|f| {
                f.pattern
                    .as_ref()
                    .is_some_and(|p| self.holds_struct_spelled_as_tuple(p))
            }),
            _ => false,
        }
    }

    fn is_known_unit_variant(&self, name: &str) -> bool {
        self.env.enums.values().any(|e| {
            e.variants
                .iter()
                .any(|(vn, info)| vn == name && matches!(info, VariantTypeInfo::Unit))
        })
    }

    /// True when `expected` is a type that provably cannot be destructured
    /// by an enum-variant pattern named `variant_name` — i.e. the
    /// pattern/scrutinee pairing is a genuine type error, not an
    /// error-cascade artifact. Conservative by design: returns `false` for
    /// `Type::Error`, unresolved inference variables, generic type
    /// parameters, and any exotic/opaque type (`Shared`, `Rc`, `Arc`,
    /// pointers, existentials, associated-type projections, …), so
    /// error-cascade suppression and generic code are never falsely accused.
    /// The one unresolved variable that *is* accused is a literal variable
    /// (`let t = (7, 7)` leaves the element an integer-literal variable
    /// until the body ends, B-2026-11-07-3): it can only ever take a
    /// number type, never an enum, so `(Only.One, n)` over it is the same
    /// mismatch as over the annotated `(i64, i64)` — and staying silent
    /// let the irrefutable-pattern warning fire, whose Mend fix rewrote
    /// the ill-typed `if let` into a plain `let` binding (B-2026-12-30-5).
    /// (B-2026-07-17-6.)
    fn variant_pattern_scrutinee_mismatch(&self, expected: &Type, variant_name: &str) -> bool {
        // Peel borrow layers: `ScrutineeMode::classify` strips one, and
        // generic instantiation can nest `ref ref T`.
        let mut ty = expected;
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        match ty {
            // Primitives / structural aggregates / callables: an enum-variant
            // pattern can never match any of these.
            Type::Int(_)
            | Type::UInt(_)
            | Type::Float(_)
            | Type::Bool
            | Type::Char
            | Type::Str
            | Type::Unit
            | Type::Tuple(_)
            | Type::Array { .. }
            | Type::Vector { .. }
            | Type::Slice { .. }
            | Type::Function { .. }
            | Type::OnceFunction { .. } => true,
            // An open literal variable: only a number type can solve it.
            Type::TypeVar(id) if super::inference::literal_var_kind(*id).is_some() => true,
            Type::Named { name, .. } => {
                if let Some(info) = self.env.enums.get(name) {
                    // An enum: a mismatch iff it does not declare the variant.
                    !info.variants.iter().any(|(vn, _)| vn == variant_name)
                } else if self.env.structs.contains_key(name) {
                    // A known struct: a variant pattern cannot destructure it.
                    true
                } else {
                    // Unknown / unresolved `Named` (a type alias, a builtin
                    // collection, or a not-yet-registered name): stay silent.
                    false
                }
            }
            // `Type::Error`, `TypeVar`, `TypeParam`, `Shared`, `Rc`, `Arc`,
            // `Weak`, `Pointer`, `AssocProjection`, `Existential`, `Shape`,
            // `Never`, … — conservative silence.
            _ => false,
        }
    }

    /// Emit the `PatternScrutineeMismatch` type error for an enum-variant
    /// pattern (`ctor_disp` — e.g. `Some(..)`, `Color.Red`, `None`) matched
    /// against a scrutinee whose type cannot own the `variant_name` variant.
    /// (B-2026-07-17-6.)
    fn emit_pattern_scrutinee_mismatch(
        &mut self,
        ctor_disp: &str,
        variant_name: &str,
        expected: &Type,
        span: &Span,
    ) {
        let message = format!(
            "pattern `{ctor_disp}` is an enum-variant pattern, but the \
             scrutinee has type `{ty}` — `{ty}` is not an enum with a \
             `{variant_name}` variant",
            ty = type_display(expected),
        );
        // An `Option` pattern over a whole `Result` scrutinee
        // (`match i64.parse(s) { Some(n) => .., None => .. }`,
        // B-2026-10-12-6): `.ok()` on the scrutinee keeps every arm's
        // meaning. Offered once per scrutinee.
        if matches!(variant_name, "Some" | "None")
            && matches!(expected, Type::Named { name, .. } if name == "Result")
        {
            if let Some((scrut, ty)) = self.current_scrutinee_ok_fix.clone() {
                if &ty == expected && self.scrutinees_given_ok.insert(SpanKey::from_span(&scrut)) {
                    self.type_error_with_fix_it(
                        format!("{message}; `.ok()` on the scrutinee makes it an `Option`"),
                        *span,
                        TypeErrorKind::PatternScrutineeMismatch,
                        crate::typechecker::FixIt {
                            span: Span {
                                offset: scrut.offset + scrut.length,
                                length: 0,
                                ..scrut
                            },
                            replacement: ".ok()".to_string(),
                        },
                    );
                    return;
                }
            }
        }
        if matches!(variant_name, "Some" | "None")
            && self.current_scrutinee_map_index.contains(span)
        {
            self.type_error(
                format!(
                    "{message}; indexing a map gives the value directly — `.get(key)` gives the `Option` to match on"
                ),
                *span,
                TypeErrorKind::PatternScrutineeMismatch,
            );
            return;
        }
        // A variant name within did-you-mean distance of one the
        // scrutinee's enum declares is that variant mistyped
        // (`E.Alpa` over an `E`), and the fix renames it. Only when
        // the span is exactly the constructor text — no sub-patterns
        // or spacing to make the trailing anchor lie.
        if span.length == ctor_disp.len() {
            if let Type::Named { name, .. } = expected {
                if let Some(info) = self.env.enums.get(name) {
                    let variants: Vec<&str> =
                        info.variants.iter().map(|(v, _)| v.as_str()).collect();
                    // Help only: coverage is match-local and this
                    // emitter cannot see all arms/guards/competing typos.
                    if let Some(c) = crate::edit_distance::suggest_similar(variant_name, &variants)
                    {
                        self.type_error(
                            format!("{message}; did you mean `{c}`?"),
                            *span,
                            TypeErrorKind::PatternScrutineeMismatch,
                        );
                        return;
                    }
                }
            }
        }
        self.type_error(message, *span, TypeErrorKind::PatternScrutineeMismatch);
    }

    /// Resolve + validate a range pattern's bounds (design.md § Range
    /// Patterns, v60 item 51 slices 3–5). Const-named bounds resolve via
    /// `eval_const_expr`; failures emit `E_RANGE_PATTERN_BOUND_NOT_CONST`.
    /// Once both bounds resolve, enforce type-matching (same int width or
    /// both `char`) and bound-ordering (lower must not exceed upper).
    fn check_range_pattern_bounds(
        &mut self,
        start: Option<&RangeBound>,
        end: Option<&RangeBound>,
        inclusive: bool,
        scrut_ty: &Type,
        span: &Span,
    ) {
        // A constant in a pattern is the one-value range `C..=C`
        // (B-2026-11-06-16): resolve its name once, so a bad one is
        // reported once, and as a constant rather than a range bound.
        let same_path = matches!(
            (start, end),
            (Some(RangeBound::Path { segments: a, span: sa }), Some(RangeBound::Path { segments: b, span: sb }))
                if a == b && sa.offset == sb.offset
        );
        // A literal bound is range-checked against the scrutinee's integer
        // type exactly as a literal pattern is: `1i32..=300i32` on an `i8`,
        // or `-1..=3` on a `u8`, names values the scrutinee cannot hold
        // (B-2026-11-06-15).
        let scrut_int = match scrut_ty {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            other => other,
        };
        if matches!(scrut_int, Type::Int(_) | Type::UInt(_)) {
            let scrut_int = scrut_int.clone();
            for b in [start, end].into_iter().flatten() {
                if let RangeBound::Literal(LiteralPattern::Integer(n, sfx, _)) = b {
                    let value = Self::pattern_literal_as_checked_value(*n, *sfx);
                    self.check_int_literal_fits(value, &scrut_int, span, *sfx);
                }
            }
        }
        let lo = start.and_then(|b| self.resolve_range_bound_value(b, scrut_ty, same_path));
        let hi = if same_path {
            lo.clone()
        } else {
            end.and_then(|b| self.resolve_range_bound_value(b, scrut_ty, false))
        };

        // Each bound must be of the scrutinee's kind, as a literal pattern
        // is: a `char` range never matches an integer, nor an integer range
        // a `char` (design.md § Range patterns; B-2026-11-16-244).
        let char_scrutinee = match scrut_int {
            Type::Char => Some(true),
            Type::Int(_) | Type::UInt(_) => Some(false),
            _ => None,
        };
        // Bounds that disagree with each other get the same-type
        // diagnostic below instead.
        let bounds_conflict =
            matches!((&lo, &hi), (Some(l), Some(h)) if range_bounds_type_conflict(l, h));
        if let (Some(want_char), false) = (char_scrutinee, bounds_conflict) {
            let wrong = [&lo, &hi]
                .into_iter()
                .flatten()
                .find(|b| matches!(b.1, Type::Char) != want_char)
                .map(|b| b.1.clone());
            if let Some(found) = wrong {
                self.type_error(
                    format!(
                        "expected '{}', found '{}': a range pattern's bounds have the \
                         scrutinee's type",
                        type_display(scrut_int),
                        type_display(&found)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return;
            }
        }

        if let (Some(lo), Some(hi)) = (&lo, &hi) {
            // Type-matching (slice 5): char-vs-int family mismatch, or two
            // explicitly-typed integer bounds of differing width, are
            // rejected. A width-agnostic literal (`0`, no suffix) adopts
            // the other bound's width and never conflicts.
            if range_bounds_type_conflict(lo, hi) {
                self.type_error(
                    format!(
                        "range pattern bounds must have the same type; got '{}' and '{}'",
                        type_display(&lo.1),
                        type_display(&hi.1),
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            }
            // Bound-ordering (slice 4): lower bound must not exceed upper.
            if lo.0 > hi.0 {
                self.type_error(
                    format!(
                        "range pattern lower bound ({}) must not exceed its upper bound ({})",
                        lo.0, hi.0,
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            } else if !inclusive && lo.0 == hi.0 {
                self.type_error(
                    format!(
                        "exclusive range pattern is empty: lower bound ({}) equals upper bound \
                         ({}); use '..=' for an inclusive range or widen the bounds",
                        lo.0, hi.0,
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }

    /// Check one literal pattern against the scrutinee type.
    ///
    /// B-2026-08-20-10. This arm used to be an empty "type checking of literal
    /// patterns deferred", so NO literal pattern was ever checked — against the
    /// scrutinee's type or against its own range. `match n { true => .. }` on an
    /// `i64` was accepted AND MATCHED, taking a silently wrong branch; `300i8`
    /// on an `i8` was accepted as a dead arm; a `String` pattern against an
    /// `i64` escaped to codegen and died there with an internal-sounding
    /// "Binary op Eq" message instead of a diagnostic.
    ///
    /// EXPRESSION POSITION IS THE ORACLE: `let n: T = <lit>;` already decides
    /// every one of these, so pattern position is made to agree rather than to
    /// invent rules. That is what admits an integer literal at a float
    /// scrutinee (the documented int→float widening) and what keeps a
    /// suffix/width mismatch that is IN RANGE accepted (`5u64` against an
    /// `i64`) — whether such a coercion should require `as` is a separate open
    /// design question, and answering it here would reject code that compiles
    /// today for reasons unrelated to this bug.
    ///
    /// The one deliberate departure from the oracle is a FLOAT literal at an
    /// INTEGER scrutinee. Expression position accepts `let n: i64 = 1.5` and
    /// binds a float to an `i64`-annotated name — a pre-existing defect filed
    /// separately. Replicating it here would mean accepting a pattern that can
    /// never match; the new check is the correct behaviour and the expression
    /// side is what needs to catch up.
    fn check_literal_pattern(&mut self, lit: &LiteralPattern, expected: &Type, span: &Span) {
        // Peel a borrowed scrutinee — `match r { 5 => .. }` with `r: ref i64`
        // compares the pointee, so the literal is checked against `i64`.
        let expected = match expected {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            other => other,
        };
        // A REFINEMENT refines a base type, and a literal pattern against it is
        // checking against that base: `match f { 1 => .., 2 => .. }` where
        // `f: ValidFloor` (a `distinct type … where` over an integer) is
        // ordinary, exhaustive-by-enumeration code. Both spellings peel — the
        // structural `Type::Refinement` and the nominal `distinct type`, whose
        // base lives in `env.distinct_bases` — matching how
        // `refinement_finite_domain` resolves the same two forms for
        // exhaustiveness. The predicate's own bounds are NOT re-checked here;
        // the refinement machinery owns that, and duplicating it would report
        // one mistake twice.
        let peeled;
        let expected = match expected {
            Type::Refinement { base, .. } => base.as_ref(),
            Type::Named { .. } => match self.env.distinct_base_of(expected) {
                Some(base) => {
                    peeled = base;
                    &peeled
                }
                None => expected,
            },
            other => other,
        };
        // An unresolved or already-errored scrutinee tells us nothing. Staying
        // silent keeps this from turning one upstream error into several, which
        // is the standing rule for every check that consumes an inferred type.
        if matches!(
            expected,
            Type::Error | Type::TypeVar(_) | Type::TypeParam(_) | Type::Never
        ) {
            return;
        }
        let found = match lit {
            LiteralPattern::Integer(n, sfx, _) => {
                if matches!(expected, Type::Int(_) | Type::UInt(_)) {
                    // Range-check exactly as the expression path does — same
                    // helper, same suffix argument.
                    //
                    // The payload has to be UN-WRAPPED first. An unsigned
                    // literal past its signed half rides the pattern carrier as
                    // a negative two's-complement value (B-2026-08-20-1 chose
                    // that so a pattern and its scrutinee compare as identical
                    // bits), so handing `18446744073709551615u64` to the range
                    // check raw would present it as `-1` and reject a perfectly
                    // legal pattern — the same carrier-vs-domain mismatch that
                    // makes B-2026-08-20-6 mis-report exhaustiveness.
                    let value = Self::pattern_literal_as_checked_value(*n, *sfx);
                    self.check_int_literal_fits(value, expected, span, *sfx);
                    return;
                }
                // An integer literal at a float scrutinee is the documented
                // implicit widening, accepted in expression position too.
                if matches!(expected, Type::Float(_)) {
                    return;
                }
                Type::Int(IntSize::I64)
            }
            LiteralPattern::Float(_, sfx) => {
                if matches!(expected, Type::Float(_)) {
                    return;
                }
                Self::type_from_float_suffix(*sfx)
            }
            LiteralPattern::Bool(_) => {
                if matches!(expected, Type::Bool) {
                    return;
                }
                Type::Bool
            }
            LiteralPattern::Char(_) => {
                if matches!(expected, Type::Char) {
                    return;
                }
                Type::Char
            }
            LiteralPattern::String(_) => {
                // A string literal is a `Str` where a `Str` is expected
                // (design.md § String literals), patterns included: `match
                // s.as_str() { "Year" => .. }` (B-2026-10-14-43) and a `match` on a
                // piece of `split` (B-2026-10-12-7).
                if matches!(expected, Type::Str) || super::exprs::is_str_view(expected) {
                    return;
                }
                Type::Str
            }
        };
        self.type_error(
            format!(
                "expected '{}', found '{}'",
                type_display(expected),
                type_display(&found)
            ),
            *span,
            TypeErrorKind::TypeMismatch,
        );
    }

    /// A pattern literal's payload read as the VALUE it denotes: the unsigned
    /// reading for an unsigned suffix, whose top half rides the carrier wrapped.
    /// Mirrors `literal_as_i128` on the expression side.
    ///
    /// `pub(crate)` because exhaustiveness needs the identical un-wrap before
    /// its range arithmetic (B-2026-08-20-6) — two copies of this rule would be
    /// two places to forget it, and forgetting it is precisely how the carrier
    /// and the declared domain came to disagree.
    pub(crate) fn pattern_literal_as_checked_value(
        n: i128,
        sfx: Option<crate::token::IntSuffix>,
    ) -> i128 {
        use crate::token::IntSuffix;
        match sfx {
            Some(IntSuffix::U8)
            | Some(IntSuffix::U16)
            | Some(IntSuffix::U32)
            | Some(IntSuffix::U64)
            | Some(IntSuffix::Usize)
                if n < 0 =>
            {
                ((n as i64) as u64) as i128
            }
            // `u128`'s top half has no wider signed form to expand into; the
            // range check has its own early accept for that suffix.
            _ => n,
        }
    }

    /// Resolve one range bound to `(scalar key, type, explicit_width)`.
    /// `explicit_width` is `false` only for a suffix-less integer literal,
    /// whose width defers to the other bound / scrutinee. A `Path` bound
    /// must name a module-level integer or char const; otherwise emit
    /// `E_RANGE_PATTERN_BOUND_NOT_CONST` and return `None`.
    fn resolve_range_bound_value(
        &mut self,
        bound: &RangeBound,
        scrut_ty: &Type,
        const_pattern: bool,
    ) -> Option<(i128, Type, bool)> {
        match bound {
            RangeBound::Literal(LiteralPattern::Integer(n, sfx, _)) => {
                let (ty, explicit) = match int_suffix_to_type(sfx) {
                    Some(t) => (t, true),
                    None => (Type::Int(IntSize::I64), false),
                };
                Some((*n, ty, explicit))
            }
            RangeBound::Literal(LiteralPattern::Char(c)) => Some((*c as i128, Type::Char, true)),
            // The parser only admits integer / char / byte literals in
            // range-bound position, so other literal kinds are unreachable;
            // be defensive rather than panic.
            RangeBound::Literal(_) => None,
            RangeBound::Path { segments, .. }
                if segments.len() == 2
                    && crate::exhaustive::int_type_limit(&segments[0], &segments[1]).is_some() =>
            {
                // An integer type's limit (`i64.MAX`), B-2026-11-06-16.
                let v = crate::exhaustive::int_type_limit(&segments[0], &segments[1])?;
                let ty = match segments[0].as_str() {
                    "i8" => Type::Int(IntSize::I8),
                    "i16" => Type::Int(IntSize::I16),
                    "i32" => Type::Int(IntSize::I32),
                    "i64" => Type::Int(IntSize::I64),
                    "i128" => Type::Int(IntSize::I128),
                    "isize" => Type::Int(IntSize::Isize),
                    "u8" => Type::UInt(UIntSize::U8),
                    "u16" => Type::UInt(UIntSize::U16),
                    "u32" => Type::UInt(UIntSize::U32),
                    "u64" => Type::UInt(UIntSize::U64),
                    "u128" => Type::UInt(UIntSize::U128),
                    _ => Type::UInt(UIntSize::Usize),
                };
                Some((v, ty, true))
            }
            RangeBound::Path { segments, span } => {
                let expr = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    kind: if segments.len() == 1 {
                        ExprKind::Identifier(segments[0].clone())
                    } else {
                        ExprKind::Path {
                            segments: segments.clone(),
                            generic_args: None,
                        }
                    },
                    span: *span,
                };
                let resolved = self
                    .eval_const_expr(&expr, scrut_ty)
                    .ok()
                    .and_then(|cv| {
                        let ty = super::const_eval::const_value_type(&cv);
                        super::const_eval::const_value_to_i128(&cv).map(|v| (v, ty))
                    })
                    .filter(|(_, ty)| matches!(ty, Type::Int(_) | Type::UInt(_) | Type::Char));
                // The constant's value is evaluated at the scrutinee's
                // width, so its type comes from its declaration: two bounds
                // `LO..=HI` naming an `i32` and an `i64` constant fall under
                // the same-type rule (design.md § Range patterns).
                let declared = (segments.len() == 1)
                    .then(|| {
                        self.program.items.iter().find_map(|item| match item {
                            Item::ConstDecl(c) if c.name == segments[0] => Some(c.ty.clone()),
                            _ => None,
                        })
                    })
                    .flatten()
                    .map(|te| self.lower_type_expr(&te, &[]))
                    .filter(|t| matches!(t, Type::Int(_) | Type::UInt(_) | Type::Char));
                match resolved {
                    Some((v, ty)) => Some((v, declared.unwrap_or(ty), true)),
                    None => {
                        let name =
                            crate::block_consts::source_name(&segments.join(".")).to_string();
                        let unknown =
                            segments.len() == 1 && !self.env.constants.contains_key(&segments[0]);
                        let message = if const_pattern && unknown {
                            // A Const-class name never binds, so one that
                            // names no constant is refused rather than read
                            // as a catch-all binding (design.md § Constant
                            // patterns).
                            let visible: Vec<&str> =
                                self.env.constants.keys().map(String::as_str).collect();
                            let hint =
                                crate::edit_distance::suggest_similar(&segments[0], &visible)
                                    .map(|s| {
                                        format!(
                                            "; did you mean `{}`?",
                                            crate::block_consts::source_name(&s)
                                        )
                                    })
                                    .unwrap_or_default();
                            format!(
                                "pattern '{name}' names no constant: a constant-case name \
                                 never binds, so in a pattern it must name a module-level \
                                 integer or `char` const{hint}"
                            )
                        } else if const_pattern {
                            format!(
                                "constant '{}' in a pattern must be of an integer or `char` \
                                 type, or have a literal value",
                                crate::block_consts::source_name(&segments.join(".")),
                            )
                        } else {
                            format!(
                                "range pattern bound '{}' must resolve to a module-level \
                                 integer or char const",
                                segments.join("."),
                            )
                        };
                        self.type_error(message, *span, TypeErrorKind::RangePatternBoundNotConst);
                        None
                    }
                }
            }
        }
    }

    fn check_exhaustiveness(&mut self, scrutinee_type: &Type, arms: &[MatchArm], span: Span) {
        use crate::exhaustive::{check_match_exhaustive, unreachable_arms, ExhaustiveResult};
        // `match x { }` on a `Never`: no value reaches it, so no arm is
        // missing (design.md § Pattern exhaustiveness, B-2026-11-17-31).
        if arms.is_empty() && matches!(self.resolved_now(scrutinee_type), Type::Never) {
            return;
        }
        // A range bound or constant pattern already refused covers nothing
        // the checker can tell, so the arms after it are not called
        // unreachable on its account.
        let refused = self.errors.iter().any(|e| {
            matches!(e.kind, TypeErrorKind::RangePatternBoundNotConst)
                && e.span.offset >= span.offset
                && arms
                    .last()
                    .is_some_and(|a| e.span.offset < a.span.offset + a.span.length)
        });
        for idx in unreachable_arms(scrutinee_type, arms, &self.env)
            .into_iter()
            .filter(|_| !refused)
        {
            // The fix deletes the arm: from the end of the arm before it, so
            // the separator between them goes too (`karac fix` widens it to
            // the arm's whole lines when they hold nothing else). An arm is
            // unreachable only behind an earlier one, so there is one.
            let fix = idx.checked_sub(1).map(|prev| {
                let from = arms[prev].span.offset + arms[prev].span.length;
                let to = arms[idx].span.offset + arms[idx].span.length;
                super::FixIt {
                    span: Span {
                        offset: from,
                        length: to.saturating_sub(from),
                        ..arms[idx].span
                    },
                    replacement: String::new(),
                }
            });
            self.type_lint_warning_with_fix(
                "unreachable match arm: pattern is fully covered by an earlier arm".to_string(),
                arms[idx].pattern.span,
                TypeErrorKind::UnreachableArm,
                "unreachable_arm",
                fix,
            );
        }

        // Bounded-refinement finite-domain cap (design.md § Pattern
        // Exhaustiveness — "When B − A exceeds 1024 the compiler falls back
        // to requiring a wildcard and emits a lint suggesting an enum"). A
        // refinement like `type T = i64 where self >= 0 and self <= 5000` is
        // bounded but too wide to enumerate, so the exhaustiveness algorithm
        // treats it as open-domain (wildcard required); surface that with a
        // lint so the author can switch to an `enum`.
        if let Some(width) =
            crate::exhaustive::refinement_domain_too_wide(scrutinee_type, &self.env)
        {
            let name = match scrutinee_type {
                Type::Refinement { name, .. } | Type::Named { name, .. } => name.clone(),
                _ => String::new(),
            };
            self.type_lint_warning(
                format!(
                    "match on `{name}`: its refinement domain spans {} values (B − A = {width} \
                     > {cap}), too wide to enumerate for exhaustiveness — a wildcard arm is \
                     required. Consider an `enum` if you need exhaustive matching over this set.",
                    width + 1,
                    cap = crate::exhaustive::MAX_REFINEMENT_FINITE_DOMAIN,
                ),
                span,
                TypeErrorKind::RefinementDomainTooWide,
                "refinement_domain_too_wide",
            );
        }

        // `#[non_exhaustive]` slice 5 — cross-package enum match must
        // include a wildcard arm regardless of variant coverage. The
        // defining package may add variants without breaking source
        // compatibility, so outside-package consumers cannot enumerate
        // the current variant set exhaustively. Same-package matches
        // fall through to the strict variant-by-variant rule below.
        // The check fires BEFORE `check_match_exhaustive` so a missing
        // wildcard surfaces as the slice-5 diagnostic, not as a
        // generic "missing variant Vn" tail (which would mislead the
        // author into adding the listed variant rather than `_`).
        if let Type::Named { name, .. } = scrutinee_type {
            if let Some(enum_info) = self.env.enums.get(name) {
                // Variant names short-circuit `PatternKind::Binding`'s
                // catch-all classification: `Read` in pattern position
                // parses as `Binding("Read")` but is actually a
                // unit-variant constructor, not a fresh binding.
                let variant_names: std::collections::HashSet<&str> =
                    enum_info.variants.iter().map(|(n, _)| n.as_str()).collect();
                if self.env.open_enums.contains(name)
                    && !arms_contain_catchall(arms, &variant_names)
                {
                    let fix_it = non_exhaustive_match_fix_it(
                        &span,
                        arms,
                        "_ => panic(\"handle new variant\")",
                    );
                    self.type_error_with_fix_it(
                        format!(
                            "error[E_NON_EXHAUSTIVE_CROSS_PACKAGE_MATCH]: \
                             match on `{name}` must include a wildcard arm \
                             (`_ => ...`) — `{name}` is `#[non_exhaustive]` \
                             and defined in another package, so new variants \
                             may land without breaking source compatibility. \
                             Add `_ => panic(\"handle new variant\")` (or a \
                             real handler) before the closing brace. \
                             See design.md § `#[non_exhaustive]` for \
                             Evolvable Public Types."
                        ),
                        span,
                        TypeErrorKind::NonExhaustiveCrossPackageMatch,
                        fix_it,
                    );
                    return;
                }
            }
        }

        match check_match_exhaustive(scrutinee_type, arms, &self.env) {
            ExhaustiveResult::Exhaustive | ExhaustiveResult::Skipped => {}
            ExhaustiveResult::NonExhaustive { witness }
                if !self.env.open_enums.is_empty() && {
                    // Covered but for a `#[non_exhaustive]` enum of another
                    // package inside the scrutinee (`Err(DecodeError.X)`):
                    // the cross-package rule, which a module-aware check
                    // keeps (B-2026-11-07-23).
                    let open = std::mem::take(&mut self.env.open_enums);
                    let closed = check_match_exhaustive(scrutinee_type, arms, &self.env);
                    self.env.open_enums = open;
                    matches!(closed, ExhaustiveResult::Exhaustive)
                } =>
            {
                let arm = format!("{witness} => panic(\"handle new variant\")");
                let fix_it = non_exhaustive_match_fix_it(&span, arms, &arm);
                self.type_error_with_fix_it(
                    format!(
                        "error[E_NON_EXHAUSTIVE_CROSS_PACKAGE_MATCH]: pattern `{witness}` not \
                         covered — a `#[non_exhaustive]` enum defined in another package \
                         sits inside this match, so new variants may land without breaking \
                         source compatibility. Add `{arm}` (or a real handler) before the \
                         closing brace. See design.md § `#[non_exhaustive]` for Evolvable \
                         Public Types."
                    ),
                    span,
                    TypeErrorKind::NonExhaustiveCrossPackageMatch,
                    fix_it,
                );
            }
            ExhaustiveResult::NonExhaustive { witness } => {
                // Preserve the prior diagnostic wording for bool and enum
                // scrutinees when the witness names a single top-level
                // constructor (no nested compound payload). Compound
                // witnesses and non-enum scrutinees use the pattern form.
                let is_simple_witness = !witness.contains('(') && !witness.contains('{');
                let message = match scrutinee_type {
                    Type::Bool if is_simple_witness => {
                        format!("non-exhaustive match on bool: missing {witness}")
                    }
                    Type::Named { name, .. }
                        if is_simple_witness && self.env.enums.contains_key(name) =>
                    {
                        format!("non-exhaustive match: missing variants: {witness}")
                    }
                    _ => format!("non-exhaustive match: pattern `{witness}` not covered"),
                };
                // For an enum scrutinee the witness renders as a valid arm
                // pattern (`Cancelled`, `Failed(_)`, `Point { .. }`, …), so the
                // missing arm can be synthesized as a machine-applicable fix.
                // Bool / integer-range / other witnesses stay descriptive.
                // Every missing arm goes in one edit (B-2026-11-05-29), and a
                // bool match's missing `true` / `false` is an arm too.
                let fixable = arms_are_synthesizable(scrutinee_type, &self.env);
                if fixable {
                    let witnesses = crate::exhaustive::missing_match_witnesses(
                        scrutinee_type,
                        arms,
                        &self.env,
                        64,
                    );
                    let message = if witnesses.len() > 1 {
                        let all: Vec<String> = witnesses.iter().map(|w| format!("`{w}`")).collect();
                        format!(
                            "non-exhaustive match: patterns {} not covered",
                            all.join(", ")
                        )
                    } else if let [only] = witnesses.as_slice() {
                        // A one-variant enum under an empty `match` (B-2026-11-16-306).
                        if witness == "_" && only != "_" {
                            format!("non-exhaustive match: missing variants: {only}")
                        } else {
                            message
                        }
                    } else {
                        message
                    };
                    let arm = if witnesses.is_empty() {
                        format!("{witness} => todo()")
                    } else {
                        witnesses
                            .iter()
                            .map(|w| format!("{w} => todo()"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let fix_it = non_exhaustive_match_fix_it(&span, arms, &arm);
                    self.type_error_with_fix_it(
                        message,
                        span,
                        TypeErrorKind::NonExhaustiveMatch,
                        fix_it,
                    );
                } else {
                    self.type_error(message, span, TypeErrorKind::NonExhaustiveMatch);
                }
            }
        }
    }

    // ── Pattern Binding for Let ─────────────────────────────────

    /// Reverse direction of `lower_type_expr` for the subset needed by the
    /// pattern-binding sibling table (PB sibling slice 2026-05-09): convert
    /// a `Type` back to a synthetic `TypeExpr` so it can be forwarded
    /// through the lowering pass for codegen consumption (it lowers each
    /// surface element type back to an LLVM type via
    /// `llvm_type_for_type_expr`). Coverage: primitive integer / float /
    /// bool / char / str / unit, `Type::Named` (Vec, Slice, Map, struct,
    /// enum names), `Type::Tuple`, `Type::Array`, `Type::Slice`, `Type::Ref`,
    /// `Type::MutRef`, `Type::Shared`, `Type::Rc`, `Type::Arc`,
    /// `Type::TypeParam`. Pieces outside this set (function types, type
    /// vars, assoc projections, errors) fall back to `TypeKind::Error`,
    /// which `llvm_type_for_type_expr` lowers to i64 — adequate for the
    /// element-type registration use case (those payloads are not
    /// supported in pattern-bound Vec/Slice element positions today).
    pub(crate) fn type_to_type_expr(ty: &Type) -> TypeExpr {
        let span = Span::default();
        let path = |name: &str, args: Vec<TypeExpr>| TypeExpr {
            kind: TypeKind::Path(PathExpr {
                segments: vec![name.to_string()],
                generic_args: if args.is_empty() {
                    None
                } else {
                    Some(args.into_iter().map(GenericArg::Type).collect())
                },
                effect_args: None,
                span,
            }),
            span,
        };
        match ty {
            Type::Int(IntSize::I8) => path("i8", vec![]),
            Type::Int(IntSize::I16) => path("i16", vec![]),
            Type::Int(IntSize::I32) => path("i32", vec![]),
            Type::Int(IntSize::I64) => path("i64", vec![]),
            Type::UInt(UIntSize::U8) => path("u8", vec![]),
            Type::UInt(UIntSize::U16) => path("u16", vec![]),
            Type::UInt(UIntSize::U32) => path("u32", vec![]),
            Type::UInt(UIntSize::U64) => path("u64", vec![]),
            Type::UInt(UIntSize::Usize) => path("usize", vec![]),
            Type::Int(IntSize::Isize) => path("isize", vec![]),
            // The 128-bit widths round-trip like every other scalar. Without
            // these arms they fell to the `_ => Error` fallback below, and the
            // resulting `TypeKind::Error` propagated as a payload / element /
            // field type: `println(o)` on an `Option[i128]` was refused with
            // "bind a struct literal to a `let` first" about a plain variable,
            // because the display registration saw an Error payload rather than
            // a scalar one (B-2026-08-19-23).
            Type::Int(IntSize::I128) => path("i128", vec![]),
            Type::UInt(UIntSize::U128) => path("u128", vec![]),
            // f16/bf16 included (B-2026-07-20-12): a tuple binding's recorded
            // `(f16, f16)` TypeExpr must lower its elements as `half`/`bfloat`,
            // not fall to the unknown-name i64 default.
            Type::Float(FloatSize::F16) => path("f16", vec![]),
            Type::Float(FloatSize::BF16) => path("bf16", vec![]),
            Type::Float(FloatSize::F32) => path("f32", vec![]),
            Type::Float(FloatSize::F64) => path("f64", vec![]),
            Type::Bool => path("bool", vec![]),
            Type::Char => path("char", vec![]),
            Type::Str => path("str", vec![]),
            Type::Unit => TypeExpr {
                kind: TypeKind::Unit,
                span,
            },
            Type::Named { name, args } => {
                // Args are usually plain types, but a `Tensor[T, Shape]`
                // carries a `Type::Shape(dims)` second arg that must round-
                // trip as `GenericArg::Shape`, not `GenericArg::Type` — else
                // the reconstructed Tensor loses its shape (the Shape arm
                // below would hit the `_ => Error` fallback) and downstream
                // `tensor_var_info_from_type_expr` rejects it. Used by
                // `owned_temp_drops` for `Vec[Tensor]` (the iter_axis
                // result) so its for-loop element binds as a tensor.
                let generic_args: Vec<GenericArg> = args
                    .iter()
                    .map(|a| match a {
                        Type::Shape(dims) => GenericArg::Shape(ShapeLit {
                            dims: dims
                                .iter()
                                .map(|d| Self::dim_arg_to_shape_dim(d, &span))
                                .collect(),
                            span,
                        }),
                        other => GenericArg::Type(Self::type_to_type_expr(other)),
                    })
                    .collect();
                TypeExpr {
                    kind: TypeKind::Path(PathExpr {
                        segments: vec![name.clone()],
                        generic_args: if generic_args.is_empty() {
                            None
                        } else {
                            Some(generic_args)
                        },
                        effect_args: None,
                        span,
                    }),
                    span,
                }
            }
            Type::Shared(name) => path(name, vec![]),
            Type::Rc(inner) => path("Rc", vec![Self::type_to_type_expr(inner)]),
            Type::Arc(inner) => path("Arc", vec![Self::type_to_type_expr(inner)]),
            Type::Tuple(elems) => TypeExpr {
                kind: TypeKind::Tuple(elems.iter().map(Self::type_to_type_expr).collect()),
                span,
            },
            Type::Array { element, size } => TypeExpr {
                kind: TypeKind::Array {
                    element: Box::new(Self::type_to_type_expr(element)),
                    size: Box::new(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        kind: ExprKind::Integer(size.as_literal().unwrap_or(0).into(), None),
                        span,
                    }),
                },
                span,
            },
            // B-2026-08-30-39 — `Vector[T, N]`. Without this arm it fell to the
            // `_ => Error` fallback below, and every consumer that reconstructs
            // a TypeExpr for a vector-typed expression got a shape carrying no
            // type at all. The visible cost was a compiler PANIC rather than a
            // wrong lowering: `dbg(v)` and a vector inside a tuple f-string both
            // reach `emit_display_fn_for_type_expr` through this function, whose
            // mangle of `TypeKind::Error` is the string `"unknown"`, so they
            // aborted with `type_name 'unknown' not yet supported` while the
            // spellings that keep a source-written TypeExpr aborted with the
            // real `'Vector_u64_2'`. Two different messages, and only this one
            // was a lost type.
            //
            // Shaped like the `Array` arm above rather than reusing `path`,
            // because the extent is a CONST generic arg: `Vector[u64, 2]` and
            // `Vector[u64, 4]` are different layouts and must not collapse onto
            // one mangled name (B-2026-08-27-25's rule, which
            // `display_mangle_te` already implements for both spellings).
            Type::Vector { element, lanes } => TypeExpr {
                kind: TypeKind::Path(PathExpr {
                    segments: vec!["Vector".to_string()],
                    generic_args: Some(vec![
                        GenericArg::Type(Self::type_to_type_expr(element)),
                        GenericArg::Const(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            kind: ExprKind::Integer(lanes.as_literal().unwrap_or(0).into(), None),
                            span,
                        }),
                    ]),
                    effect_args: None,
                    span,
                }),
                span,
            },
            Type::Slice { element, mutable } => {
                let inner = Box::new(Self::type_to_type_expr(element));
                if *mutable {
                    TypeExpr {
                        kind: TypeKind::MutSlice(inner),
                        span,
                    }
                } else {
                    path("Slice", vec![*inner])
                }
            }
            Type::Ref(inner) => TypeExpr {
                kind: TypeKind::Ref(Box::new(Self::type_to_type_expr(inner))),
                span,
            },
            Type::MutRef(inner) => TypeExpr {
                kind: TypeKind::MutRef(Box::new(Self::type_to_type_expr(inner))),
                span,
            },
            Type::Weak(inner) => TypeExpr {
                kind: TypeKind::Weak(Box::new(Self::type_to_type_expr(inner))),
                span,
            },
            Type::TypeParam(name) => path(name, vec![]),
            // Function / OnceFunction → `Fn(..)` / `OnceFn(..)` so a fn-value's
            // signature round-trips (B-2026-06-21-3): codegen lowers the
            // resulting `FnType` to the closure fat pointer and reads the
            // params/return to build the env-first indirect-call signature. The
            // `Unit` return round-trips as `TypeKind::Unit`, which
            // `closure_abi_fn_type` maps to a `void` return.
            Type::Function {
                params,
                return_type,
                ..
            }
            | Type::OnceFunction {
                params,
                return_type,
                ..
            } => TypeExpr {
                kind: TypeKind::FnType {
                    params: params.iter().map(Self::type_to_type_expr).collect(),
                    return_type: Some(Box::new(Self::type_to_type_expr(return_type))),
                    effect_spec: None,
                    is_once: matches!(ty, Type::OnceFunction { .. }),
                    own_params: Vec::new(),
                },
                span,
            },
            // Fallback for shapes that don't have a clean TypeExpr round-trip
            // (TypeVar, Pointer, AssocProjection, Error). The element-type
            // registration use case never sees these as Vec[T] / Slice[T] inner
            // types in a well-typed program, so falling back to Error → i64
            // lowering is safe.
            _ => TypeExpr {
                kind: TypeKind::Error,
                span,
            },
        }
    }

    /// Reconstruct a shape-literal dim (`ShapeDim`) from a typechecker
    /// `DimArg`. Literal dims round-trip to integer-literal `Const`s
    /// (codegen folds them); named dim params to identifier `Const`s;
    /// every dynamic / metavariable form to `?`; splices to `...IDENT`.
    /// Codegen only distinguishes "concrete literal" (static dim) from
    /// everything else (header-read), and rejects splice-bearing shapes
    /// wholesale, so the non-literal mappings need only preserve that
    /// coarse classification.
    fn dim_arg_to_shape_dim(d: &DimArg, span: &Span) -> ShapeDim {
        match d {
            DimArg::Const(ConstArg::Literal(v)) => ShapeDim::Const(Box::new(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Integer((*v).into(), None),
                span: *span,
            })),
            DimArg::Const(ConstArg::ConstParam(name)) => ShapeDim::Const(Box::new(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Identifier(name.clone()),
                span: *span,
            })),
            DimArg::Splice(name) => ShapeDim::Splice {
                name: name.clone(),
                span: *span,
            },
            DimArg::SpliceVar(_) => ShapeDim::Splice {
                name: "_splice".to_string(),
                span: *span,
            },
            // ConstVar / DynamicDim / Dynamic — all runtime dims.
            _ => ShapeDim::Dynamic { span: *span },
        }
    }

    /// If `ty` is `Vec[T]` / `Slice[T]` / `mut Slice[T]`, record the inner
    /// element type at `pattern.span` in the sibling table so codegen can
    /// register it under the binding's variable name (`vec_elem_types` /
    /// `slice_elem_types`). For `Type::Slice` (which isn't a `Type::Named`
    /// shape), also write the canonical `"Slice"` surface name into the
    /// String-name table so codegen's `bind_pattern_values` knows which
    /// element-type registry to populate. `Vec` already gets a String-name
    /// entry from the existing `Type::Named` write. PB sibling slice
    /// (2026-05-09).
    /// Stamp the pattern-binding span with the borrow form derived from
    /// the enclosing `ScrutineeMode`. Owned mode produces no entry. The
    /// `dispatch_ty` is the unwrapped binding type (i.e., the type
    /// _before_ `wrap_binding_ty` re-wraps it) — used to skip recording
    /// when the field's own type is already a borrow shape, mirroring
    /// `wrap_binding_ty`'s pass-through rule (a `ref FieldT` field
    /// through a `ref Container` scrutinee stays `ref FieldT`, not
    /// `ref ref FieldT`, so the codegen shim must not wrap it again).
    fn record_pattern_binding_borrow_mode(
        &mut self,
        span: &Span,
        mode: ScrutineeMode,
        dispatch_ty: &Type,
    ) {
        let borrow = match mode {
            ScrutineeMode::Owned => return,
            ScrutineeMode::Ref => crate::ast::PatternBindingBorrow::Ref,
            ScrutineeMode::MutRef => crate::ast::PatternBindingBorrow::MutRef,
        };
        // Skip already-borrow leaf shapes (parity with
        // `ScrutineeMode::wrap_binding_ty`'s identity arm). A struct
        // field declared `ref T` / `mut ref T` / `Slice[T]` keeps its
        // own borrow form — codegen would already lower it as a
        // pointer / slice header, so the ref-shim would double-wrap.
        if matches!(
            dispatch_ty,
            Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. }
        ) {
            return;
        }
        self.pattern_binding_borrow_modes
            .insert(SpanKey::from_span(span), borrow);
    }

    /// Built-in generic type names that codegen lowers through a DEDICATED
    /// path (`llvm_type_for_type_expr`'s special cases +
    /// `register_var_from_type_expr`'s early arms), NOT the generic
    /// `mono_struct_type` route that plain user/baked structs take. Their baked
    /// stdlib struct shells live in `env.structs`, so the generic-struct
    /// payload-binding recorder must skip them — recording their inner type
    /// (and its early `return`) would preempt the Vec/Slice/Map element-type
    /// side-table recording and mis-lower a plain `let v = [1, 2, 3]`
    /// (B-2026-07-12-2). Kept in sync with the special-cased names in
    /// `src/codegen/types_lowering.rs`.
    fn is_special_lowered_generic_builtin(name: &str) -> bool {
        matches!(
            name,
            "Vec"
                | "VecDeque"
                | "Slice"
                | "Array"
                | "Vector"
                | "Map"
                | "HashMap"
                | "SortedMap"
                | "Set"
                | "HashSet"
                | "SortedSet"
                | "String"
                | "Atomic"
                | "Mutex"
                | "VolatileCell"
                | "OnceLock"
                | "OnceCell"
                | "LazyLock"
                | "Tensor"
                | "Column"
                | "DataFrame"
                | "Sender"
                | "Receiver"
                | "Channel"
                | "File"
                | "Request"
        )
    }

    fn record_pattern_inner_type(&mut self, pattern: &Pattern, ty: &Type) {
        // Tuple bindings (e.g. `Some(node)` where `node: (i64, i64)`):
        // record the whole tuple `TypeExpr` so codegen can reconstruct
        // a tuple struct from the multi-word payload. Without this,
        // `pattern_binding_types` skips anonymous tuple shapes and
        // the codegen's `reconstruct_payload_value` Binding arm falls
        // through to single-word — the downstream `let (a, b) = node`
        // then fails because `node` isn't a struct value.
        if let Type::Tuple(_) = ty {
            let tup_te = Self::type_to_type_expr(ty);
            self.pattern_binding_inner_types
                .insert(SpanKey::from_span(&pattern.span), tup_te);
            self.pattern_binding_types
                .insert(SpanKey::from_span(&pattern.span), "Tuple".to_string());
            return;
        }
        // `Array[T, N]` / `Vector[T, N]`: record the FULL type — like the
        // Tuple arm above, and for the same reason. Both span N element words
        // in an enum payload, and neither is a `Type::Named`, so without the
        // recorded `TypeExpr` codegen has no width and no LLVM type for the
        // binding and sized it as one word (B-2026-08-31-18).
        if matches!(ty, Type::Array { .. } | Type::Vector { .. }) {
            let key = SpanKey::from_span(&pattern.span);
            self.pattern_binding_inner_types
                .insert(key, Self::type_to_type_expr(ty));
            self.pattern_binding_inner_unresolved
                .insert(key, ty.clone());
            let name = if matches!(ty, Type::Array { .. }) {
                "Array"
            } else {
                "Vector"
            };
            self.pattern_binding_types.insert(key, name.to_string());
            return;
        }
        // B-2026-08-11-21: a SCALAR binding records its type name too. Codegen
        // picks `%llu` vs `%lld` from a syntactic classifier whose identifier
        // arm reads `var_type_names`, and for a `let` with no annotation
        // nothing populated it — so `let a = 18446744073709551615u64;
        // println(f"{a}")` printed -1 compiled while the interpreter printed
        // the value. The annotated spelling was always correct because the
        // ANNOTATION is what filled that map.
        //
        // Recorded here rather than patched into the classifier because
        // codegen's un-annotated `let` path already ends in
        // `record_var_type_name` for whatever surface it finds — so one entry
        // here fixes every consumer of that map at once, which is what the
        // narrow-int widening and coercion paths need as well.
        //
        // Signed sizes are recorded alongside unsigned deliberately: the
        // classifier then answers "not unsigned" from a present entry rather
        // than from an absent one, so a future consumer cannot mistake
        // "unrecorded" for "signed".
        if matches!(ty, Type::Int(_) | Type::UInt(_)) {
            if let Some(name) = crate::typechecker::types::method_callee_type_name(ty) {
                self.pattern_binding_types
                    .insert(SpanKey::from_span(&pattern.span), name);
            }
            return;
        }
        // `Map[K, V]` / `Set[T]` payload binding (e.g.
        // `match opt { Some(m) => m.len() }`): record the FULL collection
        // `TypeExpr` — like the Tuple arm above, NOT the inner-element form
        // used for Vec/Slice below — so codegen can route the binding through
        // `register_var_from_type_expr`, which extracts the K/V (or elem) LLVM
        // types into `map_key_types` / `map_val_types` / `set_elem_types`.
        // Without this, a Map/Set bound by a match arm carries no dispatch
        // side-tables and `m.len()` / `s.contains(x)` fails codegen with
        // "no handler for method". The raw `Type` is stashed for
        // `finalize_pattern_binding_inner_types` so a still-unsolved K/V/elem
        // typevar re-resolves the same way the Vec arm's does.
        if let Type::Named { name, args } = ty {
            // The whole `Map`/`Set` family — `SortedMap` / `SortedSet` share
            // `Map` / `Set`'s K/V/elem extraction (`extract_map_kv_types` /
            // `extract_set_elem_type` accept both), so an enum-payload
            // `SortedMap` binding needs the same full-TypeExpr recording or its
            // codegen dispatch tables are never registered and `m.len()` fails
            // "no handler for method" — the SortedMap leg of B-2026-07-23-3.
            let elems = crate::typechecker::types::element_args(name, args).len();
            if ((name == "Map" || name == "SortedMap") && elems == 2)
                || ((name == "Set" || name == "SortedSet") && elems == 1)
            {
                let key = SpanKey::from_span(&pattern.span);
                self.pattern_binding_inner_types
                    .insert(key, Self::type_to_type_expr(ty));
                self.pattern_binding_inner_unresolved
                    .insert(key, ty.clone());
                self.pattern_binding_types.insert(key, name.clone());
                return;
            }
            // B-2026-07-08-9: record `Option[T]` / `Result[T, E]` bindings the
            // same way (full `TypeExpr` + surface name) so codegen can recover
            // the concrete payload type for the Display path (`Some(<T>)`/`None`,
            // `Ok`/`Err`) — Option/Result are generic built-ins whose variant
            // defs carry only `T`, so without the concrete binding type codegen
            // cannot render them (it did via the interpreter only). Dispatch
            // side-table only; no interpreter/typecheck behaviour changes.
            if (name == "Option" && args.len() == 1) || (name == "Result" && args.len() == 2) {
                let key = SpanKey::from_span(&pattern.span);
                self.pattern_binding_inner_types
                    .insert(key, Self::type_to_type_expr(ty));
                self.pattern_binding_inner_unresolved
                    .insert(key, ty.clone());
                self.pattern_binding_types.insert(key, name.clone());
                return;
            }
            // A concretely-instantiated GENERIC user struct payload binding
            // (`Err(e)` where `e: Wrap[String]`, `AlreadySetError[String]`):
            // record the full instantiation `TypeExpr` so codegen recovers the
            // MONO field layout (word count + field GEP) rather than truncating
            // to the all-`i64` generic base. Without this a heap-bearing
            // generic-struct payload moved out of an `Option`/`Result` silently
            // miscompiles — the 3-word `String` field collapses to a single
            // word (B-2026-07-12-2 heap-recovery gap; the true blocker for the
            // OnceLock heap-`T` ungate). A NON-generic struct already resolves
            // via `struct_types` under its concrete name, so only the generic
            // instantiation is lost. The borrow form (`ref Wrap[..]`, peeled
            // upstream by `record_pattern_binding_surface_types`) reconstructs
            // the same full-width by-value aliasing view, so recording it too is
            // correct (its cleanup is separately borrow-suppressed at codegen).
            //
            // EXCLUDE built-in generic types with DEDICATED codegen lowering
            // (`Vec`/`Map`/`Atomic`/`OnceLock`/…): `env.structs` also holds the
            // baked stdlib struct shells for those, but codegen lowers them via
            // special-cased paths (NOT `mono_struct_type`), and this arm's early
            // `return` would otherwise preempt the Vec/Slice element-type
            // recording below — stripping `v.len()`/`v[i]` dispatch side-tables
            // and crashing a plain `let v = [1, 2, 3]`. The codegen consumers are
            // already gated on `is_generic_named_struct_type_expr`
            // (`struct_generic_params`, which excludes these), so this only
            // matters for the preemption. Mirrors `llvm_type_for_type_expr`'s
            // special-cased names.
            if !args.is_empty()
                && self.env.structs.contains_key(name)
                && !Self::is_special_lowered_generic_builtin(name)
            {
                let key = SpanKey::from_span(&pattern.span);
                self.pattern_binding_inner_types
                    .insert(key, Self::type_to_type_expr(ty));
                self.pattern_binding_inner_unresolved
                    .insert(key, ty.clone());
                // `pattern_binding_types[key]` is already the struct base name,
                // set by `record_pattern_binding_surface_types`.
                return;
            }
        }
        let (elem, name): (Option<&Type>, Option<&'static str>) = match ty {
            // `VecDeque[T]` shares `Vec[T]`'s `{ptr, len, cap}` codegen
            // layout (see `extract_vec_elem_type`), so record it under
            // the same sibling-table path. Without this arm, an untyped
            // `let mut q = VecDeque.new();` leaves `vec_elem_types`
            // empty and `q.push_back(x)` falls through method dispatch.
            Type::Named { name, args }
                if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
            {
                (Some(&args[0]), None)
            }
            Type::Slice { element, .. } => (Some(element.as_ref()), Some("Slice")),
            _ => (None, None),
        };
        if let Some(elem_ty) = elem {
            let elem_te = Self::type_to_type_expr(elem_ty);
            let key = SpanKey::from_span(&pattern.span);
            self.pattern_binding_inner_types.insert(key, elem_te);
            // Stash the raw `Type` so `finalize_pattern_binding_inner_types`
            // can re-resolve typevars after the function body completes.
            // Bindings whose element type contains a typevar (e.g. `let mut
            // q = VecDeque.new();` — `?T` solved later by `q.push_back(x)`)
            // depend on this re-resolution to surface the right TypeExpr.
            self.pattern_binding_inner_unresolved
                .insert(key, elem_ty.clone());
            if let Some(canon_name) = name {
                self.pattern_binding_types
                    .insert(SpanKey::from_span(&pattern.span), canon_name.to_string());
            }
        }
    }

    /// Resolve any `Type::TypeVar` entries captured by
    /// `record_pattern_inner_type` against `env.substitutions` and
    /// overwrite the public `pattern_binding_inner_types` table. Runs
    /// once at the end of `check`, after every function body has been
    /// inferred and all typevars have either been solved or surfaced as
    /// "cannot infer" diagnostics.
    pub(super) fn finalize_pattern_binding_inner_types(&mut self) {
        let id_to_name: HashMap<TypeVarId, String> = HashMap::new();
        let const_id_to_name: HashMap<ConstVarId, String> = HashMap::new();
        let updates: Vec<(SpanKey, TypeExpr)> = self
            .pattern_binding_inner_unresolved
            .iter()
            .map(|(key, ty)| {
                let resolved = resolve_type_vars(
                    ty,
                    &self.env.substitutions,
                    &id_to_name,
                    &self.env.const_substitutions,
                    &const_id_to_name,
                );
                (*key, Self::type_to_type_expr(&resolved))
            })
            .collect();
        for (key, te) in updates {
            self.pattern_binding_inner_types.insert(key, te);
        }
    }

    /// B-2026-10-01-53. Re-record the match-arm bindings parked by
    /// `record_pattern_binding_surface_types` because their expected type was
    /// an unsolved type variable. Runs before
    /// `finalize_pattern_binding_inner_types`, which resolves whatever inner
    /// types this records. A variable still unsolved here records nothing,
    /// as before.
    pub(super) fn finalize_typevar_pattern_bindings(&mut self) {
        let id_to_name: HashMap<TypeVarId, String> = HashMap::new();
        let const_id_to_name: HashMap<ConstVarId, String> = HashMap::new();
        for (pattern, ty) in std::mem::take(&mut self.pending_typevar_pattern_bindings) {
            let resolved = resolve_type_vars(
                &ty,
                &self.env.substitutions,
                &id_to_name,
                &self.env.const_substitutions,
                &const_id_to_name,
            );
            if matches!(resolved, Type::TypeVar(_)) {
                continue;
            }
            self.record_pattern_binding_surface_types(&pattern, &resolved);
        }
    }

    /// Call-site-driven closure param inference (B-2026-07-12-20). A closure
    /// whose un-annotated param was solved only at a LATER call site — e.g.
    /// `let id = |x| x; id(5)` — had its `Fn(?T0) -> ?T0` recorded in
    /// `expr_types` at the closure literal, before the call solved `?T0`.
    /// Re-resolve every recorded `Function` / `OnceFunction` type against the
    /// now-final substitutions so codegen (which reads closure signatures from
    /// `fn_value_typed_exprs`, built in lowering from `expr_types`) sees the
    /// concrete param/return types instead of defaulting an unresolved param to
    /// `i64`. Mirrors `finalize_pattern_binding_inner_types`; runs at the same
    /// finalize point. Only `Fn`-typed entries whose resolution actually changes
    /// are rewritten, so the common (already-concrete) case is untouched.
    pub(super) fn finalize_closure_expr_types(&mut self) {
        let id_to_name: HashMap<TypeVarId, String> = HashMap::new();
        let const_id_to_name: HashMap<ConstVarId, String> = HashMap::new();
        let updates: Vec<(SpanKey, Type)> = self
            .expr_types
            .iter()
            .filter_map(|(key, ty)| {
                let core = match ty {
                    Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                    other => other,
                };
                if !matches!(core, Type::Function { .. } | Type::OnceFunction { .. }) {
                    return None;
                }
                let resolved = resolve_type_vars(
                    ty,
                    &self.env.substitutions,
                    &id_to_name,
                    &self.env.const_substitutions,
                    &const_id_to_name,
                );
                (resolved != *ty).then_some((*key, resolved))
            })
            .collect();
        for (key, ty) in updates {
            self.expr_types.insert(key, ty);
        }
    }

    pub(super) fn bind_pattern_types(&mut self, pattern: &Pattern, ty: &Type) {
        self.record_node_type(pattern.id, ty);
        match &pattern.kind {
            PatternKind::Binding(name) => {
                // v2 core §3.7: the `let` / parameter spelling of a binding
                // that moves a part out of a type with a `Drop` body.
                self.reject_core_move_out_binding(name, &pattern.span, ty, ScrutineeMode::Owned);
                self.local_scope.insert(name.clone(), ty.clone());
                // v2 core §4.6: a `ref name` binding in a `let` borrows its
                // part, as it does in a `match`; moving it is §3.7's error.
                // The MIR pipeline reads `*name` through it the same way
                // (B-2026-10-20-24).
                if (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
                    && self
                        .program
                        .ref_binding_spans
                        .contains(&SpanKey::from_span(&pattern.span))
                {
                    self.local_scope.mark_view(name);
                }
                self.mark_explicit_ref_pattern(name, pattern, ty);
                // Record the surface type for codegen so it can reconstitute
                // struct payloads from the i64 word at match-arm bind sites
                // (see TypeCheckResult.pattern_binding_types). Named types
                // record under their canonical name; `Type::Str` registers
                // its 3-word `String` surface name parallel to how
                // `Type::Named { name: "Vec" }` registers `"Vec"` —
                // required by the tuple-payload destructure path
                // (`pattern_payload_word_count`) which needs to slice a
                // flat tuple payload into per-element word ranges.
                // Other primitives and references stay unrecorded — their
                // 1-word default matches their actual layout.
                //
                // A refinement (`type Email = String where …`) records its
                // *base*'s surface name — codegen dispatches a refined value
                // as its base (phase-9 step 5a); `local_scope` above keeps
                // the real refinement type for type-checking.
                let ty = strip_refinement(ty);
                // B-2026-08-12-24 — a generic parameter reaches this recorder
                // under TWO spellings, and only one was handled. A `T`-typed
                // PARAM infers `Type::Named { name: "T" }` and records; a
                // `T`-typed struct FIELD read (`let a = self.v;` inside
                // `impl[T: Zero] Box2[T]`) infers `Type::TypeParam("T")` and
                // fell through every arm, so codegen got no binding type at
                // all and `a.describe()` died with "no handler for method
                // 'describe' on variable 'a'" — a hard build failure on a
                // program `karac check` and the interpreter both accept.
                //
                // Recording the param NAME is exactly what the `Named` arm
                // already does for the working spelling: codegen's
                // `record_var_type_name` resolves it through the monomorph's
                // `type_subst_names` (`T` -> `i64`), and outside a mono that
                // map is empty so the name stays put. So this makes the two
                // spellings agree rather than adding a new behaviour.
                //
                // DELIBERATELY NOT MIRRORED into the match-arm recorder
                // (`record_pattern_binding_surface_types`), which is the
                // obvious-looking next step and is WRONG. It was tried and
                // measured: it breaks `test_e2e_generic_enum_{heap,struct_heap,
                // vec}_payload_match_return` with `Module verification failed:
                // Function return type does not match operand type of return
                // inst` — there the recorded name drives PAYLOAD WORD COUNT,
                // and `"T"` reads as a 1-word named type where the live
                // payload is a 3-word `{ptr,len,cap}`. The `let` site has no
                // such payload reconstruction, which is why the same record is
                // safe here and not there. The match-arm shape needs no fix
                // anyway: `match self.get(i) { Ok(v) => v.describe() }`
                // dispatches correctly with only this arm in place, verified
                // on the same probe.
                if let Type::Named {
                    name: type_name, ..
                } = ty
                {
                    self.pattern_binding_types
                        .insert(SpanKey::from_span(&pattern.span), type_name.clone());
                } else if let Type::TypeParam(param_name) = ty {
                    self.pattern_binding_types
                        .insert(SpanKey::from_span(&pattern.span), param_name.clone());
                } else if matches!(ty, Type::Str) {
                    self.pattern_binding_types
                        .insert(SpanKey::from_span(&pattern.span), "String".to_string());
                } else if let Type::Shared(type_name) = ty {
                    // Parallel to `check_pattern_against`: register the
                    // bare struct name so codegen's `shared_type_for_expr`
                    // lookup resolves `node.field` access on a pattern-
                    // bound shared-struct handle.
                    self.pattern_binding_types
                        .insert(SpanKey::from_span(&pattern.span), type_name.clone());
                } else if matches!(ty, Type::Bool) {
                    // Enum-payload bool extraction (e.g. `Json.Bool(b) => b`):
                    // the variant payload word is i64 in the word stream
                    // but the binding's surface type is bool (i1). Without
                    // this record, `reconstruct_payload_value` returns the
                    // i64 word as-is and the function return path trips
                    // the LLVM verifier ("ret i64 / expected i1"). Codegen
                    // sees "bool" and inserts a `trunc i64 → i1` before
                    // creating the binding's alloca.
                    self.pattern_binding_types
                        .insert(SpanKey::from_span(&pattern.span), "bool".to_string());
                } else if matches!(ty, Type::Pointer { .. }) {
                    // Raw-pointer surface name (`*const T` / `*mut T`).
                    // Codegen ignores this entry; raw-pointer layout is
                    // fixed.
                    self.pattern_binding_types
                        .insert(SpanKey::from_span(&pattern.span), type_display(ty));
                } else if let Type::Existential { origin, .. } = ty {
                    // `let s = make(7)` where `make` returns a return-position
                    // `impl Trait`. Every arm above answers with a NAME, and an
                    // existential has none — so the binding was recorded
                    // nowhere, codegen's `let` path found no surface to hand
                    // `record_var_type_name`, and `s.method()` died at dispatch
                    // while `--interp` ran it. The witness name is the right
                    // answer and is exactly what the concrete spelling records,
                    // but it is not known yet: the body that reveals it may be
                    // checked after this call site. Park it for export.
                    // B-2026-08-22-12.
                    self.pending_existential_pattern_bindings
                        .push((SpanKey::from_span(&pattern.span), *origin));
                } else if let Some(narrow) = narrow_int_surface_name(ty) {
                    // Sub-64-bit int / `char` payload binding (e.g.
                    // `let Some(b) = vec_u8.pop()`): record the surface
                    // name so `reconstruct_payload_value` truncates the
                    // i64 payload word back to the binding's real width.
                    // Match-arm parallel lives in `check_pattern_against`.
                    self.pattern_binding_types
                        .insert(SpanKey::from_span(&pattern.span), narrow);
                }
                // PB sibling slice (2026-05-09): record the inner element
                // type for `Vec[T]` / `Slice[T]` bindings so codegen can
                // register the LLVM elem type under the binding's variable
                // name (vec_elem_types / slice_elem_types). Lights up
                // direct method dispatch (`xs.len()`, `xs[0]`, `xs.push(...)`)
                // on a pattern-bound collection payload without needing
                // function-arg routing as a work-around.
                self.record_pattern_inner_type(pattern, ty);
            }
            PatternKind::Tuple(patterns) => {
                // B-2026-09-23-28: a tuple pattern over a BORROWED tuple
                // (`for (a, b) in edges` with `edges: ref Vec[(i64, i64)]`,
                // whose element is `ref (i64, i64)`) destructures through the
                // borrow. Each field binds the way a bare `for` binds an
                // element of a borrowed collection (`element_type_of`): a Copy
                // scalar by value, anything else as a borrow of the same form,
                // so `name.len()` works and `out.push(name)` is still rejected
                // as a move out of a borrow. Without the peel the pattern was
                // refused outright, while the same loop over an OWNED local
                // Vec, or `let (a, b) = edges[i]`, type-checked.
                if let Type::Ref(inner) | Type::MutRef(inner) = ty {
                    if let Type::Tuple(types) = strip_refinement(inner) {
                        if patterns.len() == types.len() {
                            let is_mut = matches!(ty, Type::MutRef(_));
                            for (pat, t) in patterns.iter().zip(types.iter()) {
                                // A number whose type no use has fixed yet is
                                // a scalar too (`SortedMap.from([(-1, 0)])`,
                                // B-2026-11-17-115).
                                let field_ty = if self.is_open_literal(t) {
                                    t.clone()
                                } else {
                                    borrowed_field_binding_ty(t, is_mut)
                                };
                                self.bind_pattern_types(pat, &field_ty);
                                // On the MIR pipeline a `Copy` field bound by
                                // value is still a view of the borrowed tuple,
                                // so `*w` reads it (B-2026-10-12-9).
                                if self.library_methods_from_source
                                    && !self.cli_lint_overrides.strict_core
                                    && !matches!(field_ty, Type::Ref(_) | Type::MutRef(_))
                                {
                                    if let PatternKind::Binding(n) = &pat.kind {
                                        self.local_scope.mark_view(n);
                                    }
                                }
                                // The `let`-route recorder leaves a borrow
                                // unrecorded, so a `ref String` field would
                                // reach codegen with no surface name and
                                // `name.len()` would find no dispatcher. The
                                // match-arm recorder peels the borrow and
                                // records the inner type, which is the layout
                                // the bit-copied field actually has.
                                if matches!(field_ty, Type::Ref(_) | Type::MutRef(_))
                                    && matches!(pat.kind, PatternKind::Binding(_))
                                {
                                    self.record_pattern_binding_surface_types(pat, &field_ty);
                                }
                            }
                            return;
                        }
                        let inner = inner.as_ref().clone();
                        self.bind_pattern_types(pattern, &inner);
                        return;
                    }
                }
                // A tuple pattern over a type no use has fixed yet, a
                // closure's parameter before its first call (`let add =
                // |(a, b)| a + b; add((1, 2))`, design.md § Closures), makes
                // that type a tuple of fresh types, as a `match` arm's does
                // (kata 1759, B-2026-12-04-52). A number's literal type stays an
                // error below.
                if let Type::TypeVar(id) = self.resolved_now(ty) {
                    if super::inference::literal_var_kind(id).is_none() {
                        let parts: Vec<Type> =
                            patterns.iter().map(|_| self.env.fresh_type_var()).collect();
                        let tuple = Type::Tuple(parts);
                        super::inference::unify_types(
                            &Type::TypeVar(id),
                            &tuple,
                            &mut self.env.substitutions,
                            &mut self.env.const_substitutions,
                        );
                        self.bind_pattern_types(pattern, &tuple);
                        return;
                    }
                }
                if let Type::Tuple(types) = ty {
                    if patterns.len() != types.len() {
                        self.type_error(
                            format!(
                                "tuple pattern has {} element(s) but type has {}",
                                patterns.len(),
                                types.len()
                            ),
                            pattern.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        for pat in patterns {
                            self.bind_pattern_types(pat, &Type::Error);
                        }
                    } else {
                        for (pat, t) in patterns.iter().zip(types.iter()) {
                            self.bind_pattern_types(pat, t);
                        }
                    }
                } else if *ty != Type::Error && !self.after_into_iter_hint(ty) {
                    // Go's `v, err := f()` (B-2026-11-07-40).
                    let go_pair = patterns.len() == 2
                        && matches!(ty, Type::Named { name, .. } if name == "Result");
                    let message = if go_pair {
                        format!(
                            "a tuple `(v, err)` is Go's two-value return: this value is a \
                             `{}`, so `match` it on `Ok(v)` / `Err(e)`, pass the error up with \
                             `?`, or write `let Ok(v) = .. else {{ .. }}`",
                            type_display(ty)
                        )
                    } else {
                        format!("tuple pattern used but type is `{}`", type_display(ty))
                    };
                    // `let (sock, _) = listener.accept()?`: Rust's accept
                    // gives the stream and the peer's address, and Kāra's
                    // gives the stream alone (docs/library/io.md §
                    // Networking), so the pattern is its first element
                    // when the address is not bound (B-2026-11-15-74).
                    let stream = patterns.len() == 2
                        && matches!(ty, Type::Named { name, .. }
                            if name == "TcpStream" || name == "TlsStream");
                    if stream {
                        let message = format!(
                            "a tuple `(stream, addr)` is what Rust's `accept` gives: Kāra's \
                             `accept` gives the `{}` alone, so bind it by itself",
                            type_display(ty)
                        );
                        self.type_error(message, pattern.span, TypeErrorKind::TypeMismatch);
                        if matches!(patterns[1].kind, PatternKind::Wildcard) {
                            let first = patterns[0].span;
                            let end = pattern.span.offset + pattern.span.length;
                            self.error_fix_diffs.insert(
                                SpanKey::from_span(&pattern.span),
                                vec![
                                    crate::resolver::TextEdit {
                                        offset: pattern.span.offset,
                                        length: first.offset - pattern.span.offset,
                                        replacement: String::new(),
                                    },
                                    crate::resolver::TextEdit {
                                        offset: first.offset + first.length,
                                        length: end - (first.offset + first.length),
                                        replacement: String::new(),
                                    },
                                ],
                            );
                        }
                    } else {
                        self.type_error(message, pattern.span, TypeErrorKind::TypeMismatch);
                    }
                    for pat in patterns {
                        self.bind_pattern_types(pat, &Type::Error);
                    }
                } else {
                    for pat in patterns {
                        self.bind_pattern_types(pat, &Type::Error);
                    }
                }
            }
            PatternKind::Struct {
                path,
                fields,
                has_rest,
            } => {
                let struct_name = path.last().map(String::as_str).unwrap_or("");
                // §4.6: a struct pattern over a BORROWED struct destructures
                // through the borrow, as the tuple arm above does: a Copy
                // field binds by value, any other as a borrow of the same
                // form. Under D5 every bare parameter of a struct type is
                // such a borrow (`fn take(P { a, b }: P)`).
                let (mode, ty) = match ty {
                    Type::Ref(inner) | Type::MutRef(inner)
                        if matches!(
                            strip_refinement(inner),
                            Type::Named { name, .. } if name == struct_name
                        ) =>
                    {
                        let mode = if matches!(ty, Type::MutRef(_)) {
                            ScrutineeMode::MutRef
                        } else {
                            ScrutineeMode::Ref
                        };
                        (mode, strip_refinement(inner))
                    }
                    _ => (ScrutineeMode::Owned, ty),
                };
                // v2 core §3.7: inside a type with a `Drop` body every binding
                // that would move a part out is an error (reported at the
                // binding, with a `ref` fix).
                let no_move_out = self.core_no_move_out_reason(struct_name, mode);
                if let Some(reason) = &no_move_out {
                    self.core_no_move_out.push(reason.clone());
                }

                // B-2026-09-01-38 — the `let H { r, .. } = h;` spelling of the
                // same move. `bind_pattern_types` is the let route and never
                // reaches `check_pattern_against`, so the rule must fire here
                // too; a `let` destructure is always an OWNED scrutinee.
                self.reject_partial_move_pattern(pattern.span, struct_name, fields, mode);

                // `#[non_exhaustive]` slice 4 pattern half (let-binding
                // route) — same check as the match-arm site in
                // `check_pattern_against`. `let X { ... } = e;` goes
                // through `bind_pattern_types`, not `check_pattern_against`,
                // so the slice-4 rule must fire here too. Without this,
                // exhaustive let-destructures of cross-package
                // non-exhaustive structs would silently slip through.
                let outside = self.env.structs.get(struct_name).is_some_and(|info| {
                    info.is_non_exhaustive
                        && self.sees_from_outside(struct_name, info.defining_stdlib_origin)
                });
                {
                    if outside && !*has_rest {
                        let fix_it = non_exhaustive_pattern_fix_it(&pattern.span, fields);
                        self.type_error_with_fix_it(
                            format!(
                                "error[E_NON_EXHAUSTIVE_CROSS_PACKAGE_PATTERN]: \
                                 cannot exhaustively destructure `{name}` — \
                                 `{name}` is `#[non_exhaustive]` and defined \
                                 in another package, so its field set may \
                                 grow. Add `..` before the closing `}}` to \
                                 leave room for future fields. See design.md \
                                 § `#[non_exhaustive]` for Evolvable Public \
                                 Types.",
                                name = struct_name
                            ),
                            pattern.span,
                            TypeErrorKind::NonExhaustiveCrossPackagePattern,
                            fix_it,
                        );
                    }
                }

                // v2 core §4.6: destructuring a `shared` value reads its parts
                // through the handle, so a plain binding of a non-`Copy` part
                // is a `ref` into it, as in `match` (B-2026-11-05-40). A part
                // that is itself a handle copies the handle (§6.1). The value
                // of a `shared struct` is `Type::Shared` (B-2026-11-06-10).
                let shared_parts = matches!(ty, Type::Shared(n) if n == struct_name)
                    && (self.cli_lint_overrides.strict_core || self.library_methods_from_source);
                let field_source_ty = if let Type::Shared(name) = ty {
                    if name == struct_name {
                        Some(name.clone())
                    } else {
                        self.type_error(
                            format!(
                                "struct pattern `{}` used but type is `{}`",
                                struct_name,
                                type_display(ty)
                            ),
                            pattern.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        None
                    }
                } else if let Type::Named { name, .. } = ty {
                    if name == struct_name || ty == &Type::Error {
                        Some(name.clone())
                    } else if *ty != Type::Error {
                        self.type_error(
                            format!(
                                "struct pattern `{}` used but type is `{}`",
                                struct_name,
                                type_display(ty)
                            ),
                            pattern.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        None
                    } else {
                        None
                    }
                } else if *ty != Type::Error {
                    self.type_error(
                        format!(
                            "struct pattern `{}` used but type is `{}`",
                            struct_name,
                            type_display(ty)
                        ),
                        pattern.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    None
                } else {
                    None
                };
                // B-2026-09-29-103 — substitute the struct's generic params
                // with the scrutinee's concrete args, as the `match` route
                // (`check_pattern_against`) does. Without it `let G { v, n } = g`
                // over a `G[String]` bound `v` at the declared `T`, so `v.len()`
                // was refused ("no method 'len' on type parameter 'T'") while
                // `match g { G { v, n } => v.len() }` typechecked. An arity
                // mismatch leaves the declared types alone, as there.
                let let_subs: HashMap<String, SubstValue> = match (&field_source_ty, ty) {
                    (Some(sname), Type::Named { args, .. }) => {
                        let params = self
                            .env
                            .structs
                            .get(sname)
                            .map(|info| info.generic_params.clone())
                            .unwrap_or_default();
                        if !params.is_empty() && params.len() == args.len() {
                            params
                                .into_iter()
                                .zip(args.iter().cloned().map(SubstValue::Type))
                                .collect()
                        } else {
                            HashMap::new()
                        }
                    }
                    _ => HashMap::new(),
                };
                for field in fields {
                    let field_ty = if let Some(ref sname) = field_source_ty {
                        if let Some(info) = self.env.structs.get(sname) {
                            if let Some((_, t, _)) =
                                info.fields.iter().find(|(n, _, _)| n == &field.name)
                            {
                                if let_subs.is_empty() {
                                    t.clone()
                                } else {
                                    substitute_type_params(t, &let_subs)
                                }
                            } else {
                                self.type_error(
                                    format!(
                                        "no field `{}` found on struct `{}`",
                                        field.name, sname
                                    ),
                                    field.span,
                                    TypeErrorKind::UndefinedField,
                                );
                                Type::Error
                            }
                        } else {
                            Type::Error
                        }
                    } else {
                        Type::Error
                    };
                    let field_ty = match mode {
                        ScrutineeMode::Owned
                            if shared_parts
                                && !self.is_copy_type_during_check(&field_ty)
                                && !self.copy_is_only_an_rc_retain(&field_ty) =>
                        {
                            borrowed_field_binding_ty(&field_ty, false)
                        }
                        ScrutineeMode::Owned => field_ty,
                        ScrutineeMode::Ref => borrowed_field_binding_ty(&field_ty, false),
                        ScrutineeMode::MutRef => borrowed_field_binding_ty(&field_ty, true),
                    };
                    if let Some(ref sub) = field.pattern {
                        self.bind_pattern_types(sub, &field_ty);
                    } else {
                        self.core_shorthand_field = true;
                        self.reject_core_move_out_binding(
                            &field.name,
                            &field.span,
                            &field_ty,
                            mode,
                        );
                        self.core_shorthand_field = false;
                        self.local_scope.insert(field.name.clone(), field_ty);
                    }
                }
                if no_move_out.is_some() {
                    self.core_no_move_out.pop();
                }
            }
            PatternKind::TupleVariant { path, patterns } => {
                // `let Reverse(x) = r`: Rust's tuple-struct pattern of a
                // struct, refused with its struct pattern as the fix.
                let mut peeled = ty;
                while let Type::Ref(inner) | Type::MutRef(inner) = peeled {
                    peeled = inner;
                }
                let peeled = peeled.clone();
                // `let UserId(n) = u`: a distinct type's constructor binds
                // its base value (B-2026-11-18-19).
                if let (Type::Named { name, .. }, [sub]) = (&peeled, patterns.as_slice()) {
                    if path.last() == Some(name) {
                        if let Some(base) = self.env.distinct_base_of(&peeled) {
                            self.bind_pattern_types(sub, &base);
                            return;
                        }
                    }
                }
                self.report_struct_spelled_as_tuple_pattern(path, patterns, &peeled, &pattern.span);
                for pat in patterns {
                    self.bind_pattern_types(pat, &Type::Error);
                }
            }
            PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::RangePattern { .. } => {}
            PatternKind::AtBinding { name, pattern, .. } => {
                self.local_scope.insert(name.clone(), ty.clone());
                self.bind_pattern_types(pattern, ty);
            }
            PatternKind::Or(alternatives) => {
                if let Some(first) = alternatives.first() {
                    self.bind_pattern_types(first, ty);
                }
            }
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                // A borrowed parameter (`[a, b, c]: Array[i64, 3]`, a bare
                // parameter borrowing) destructures through the borrow, as a
                // tuple pattern does: each element binds the way a field of
                // a borrowed tuple binds, a Copy scalar by value and anything
                // else as a borrow (B-2026-11-18-27).
                let (base, borrowed) = match ty {
                    Type::Ref(inner) => (inner.as_ref(), Some(false)),
                    Type::MutRef(inner) => (inner.as_ref(), Some(true)),
                    _ => (ty, None),
                };
                let (element_ty, rest_ty) =
                    self.slice_pattern_types(prefix, rest, suffix, base, &pattern.span);
                let element_ty = match borrowed {
                    Some(is_mut) if !self.is_open_literal(&element_ty) => {
                        borrowed_field_binding_ty(&element_ty, is_mut)
                    }
                    _ => element_ty,
                };
                let rest_ty = match (borrowed, &rest_ty) {
                    (Some(_), Type::Slice { .. } | Type::Error) | (None, _) => rest_ty,
                    (Some(false), _) => Type::Ref(Box::new(rest_ty)),
                    (Some(true), _) => Type::MutRef(Box::new(rest_ty)),
                };
                for pat in prefix.iter().chain(suffix.iter()) {
                    self.bind_pattern_types(pat, &element_ty);
                    if borrowed.is_some()
                        && self.library_methods_from_source
                        && !self.cli_lint_overrides.strict_core
                        && !matches!(element_ty, Type::Ref(_) | Type::MutRef(_))
                    {
                        if let PatternKind::Binding(n) = &pat.kind {
                            self.local_scope.mark_view(n);
                        }
                    }
                    if matches!(element_ty, Type::Ref(_) | Type::MutRef(_))
                        && matches!(pat.kind, PatternKind::Binding(_))
                    {
                        self.record_pattern_binding_surface_types(pat, &element_ty);
                    }
                }
                if let Some(RestPattern::Bound(name, _)) = rest {
                    self.local_scope.insert(name.clone(), rest_ty);
                }
            }
        }
    }

    /// design.md § Exhaustiveness: `if let` and `while let` are not checked
    /// for exhaustiveness, but an irrefutable pattern there is a warning,
    /// since the `else` branch can never run or the loop never ends by a
    /// failed match (B-2026-11-16-245).
    pub(super) fn warn_irrefutable_let(&mut self, pat: &Pattern, ty: &Type, form: LetForm) {
        if matches!(ty, Type::Error | Type::Never)
            || self.last_pattern_had_error
            || !self.is_irrefutable_pattern(pat, ty)
        {
            return;
        }
        let msg = match form {
            LetForm::While => {
                "irrefutable `while let` pattern: it matches every value, so the loop never \
                 ends by a failed match; write `loop` with a `let`"
            }
            LetForm::If => {
                "irrefutable `if let` pattern: it matches every value, so the `else` branch \
                 never runs; write a plain `let`"
            }
            // Review-thread ruling 2026-11-16 (B-2026-11-16-304).
            LetForm::Else => {
                "irrefutable `let ... else` pattern: it matches every value, so the `else` \
                 block never runs; write a plain `let`"
            }
        };
        self.type_lint_warning(
            msg.to_string(),
            pat.span,
            TypeErrorKind::StyleLint,
            "irrefutable_let_pattern",
        );
    }

    // ── Irrefutability Check for Parameter Patterns ──────────────

    /// Returns true if `pat` is irrefutable for a value of type `ty`. Prefers
    /// the Maranget machinery (`U([PAT], _) == false`) when the type is in
    /// the handled set; falls back to the legacy syntactic check on
    /// `ref`/`function`/`typeparam`/etc. types that Maranget skips. Slice 6
    /// of the exhaustiveness upgrade.
    pub(super) fn is_irrefutable_pattern(&self, pat: &Pattern, ty: &Type) -> bool {
        // A pattern matches through a reference as it matches the value
        // behind it, so `let [x, _, _] = a` over `a: ref Array[i64, 3]` is
        // as irrefutable as over the array (design.md § Slice and array
        // patterns).
        let mut ty = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        match crate::exhaustive::is_pattern_irrefutable(pat, ty, &self.env) {
            Some(b) => b,
            None => self.is_irrefutable_param_pattern(pat),
        }
    }

    /// Legacy syntactic refutability check. Retained as the fallback for
    /// types Maranget doesn't reason about (refs, function values, generic
    /// parameters, etc.). Prefer `is_irrefutable_pattern` when a type is
    /// available.
    fn is_irrefutable_param_pattern(&self, pat: &Pattern) -> bool {
        match &pat.kind {
            PatternKind::Binding(name) => {
                // B-2026-12-30-5: a known unit variant (`None`) is not a
                // catch-all binding, even over a mismatched scrutinee.
                let variant = name.rsplit('.').next().unwrap_or(name);
                !self.is_known_unit_variant(variant)
            }
            PatternKind::Wildcard => true,
            PatternKind::Tuple(patterns) => patterns
                .iter()
                .all(|p| self.is_irrefutable_param_pattern(p)),
            PatternKind::Struct {
                path,
                fields,
                has_rest: _,
            } => {
                // A struct pattern is irrefutable only if the name refers to a
                // struct type (not an enum variant). Enum variant names are
                // refutable — they only match one branch.
                if path.len() == 1 {
                    let name = &path[0];
                    if self.env.structs.contains_key(name) {
                        // Known struct — irrefutable iff all field sub-patterns are
                        fields.iter().all(|f| {
                            f.pattern
                                .as_ref()
                                .is_none_or(|p| self.is_irrefutable_param_pattern(p))
                        })
                    } else if self
                        .env
                        .enums
                        .values()
                        .any(|e| e.variants.iter().any(|(v, _)| v == name))
                    {
                        // Known enum variant name — refutable
                        false
                    } else {
                        // Unknown name — let type errors surface; treat as irrefutable
                        // to avoid double-diagnosing the same source mistake.
                        true
                    }
                } else {
                    false
                }
            }
            PatternKind::AtBinding { pattern, .. } => self.is_irrefutable_param_pattern(pattern),
            PatternKind::Literal(_)
            | PatternKind::RangePattern { .. }
            | PatternKind::TupleVariant { .. }
            | PatternKind::Or(_) => false,
            // Slice patterns are refutable in general — `[]` does not cover
            // `Vec[T]`, and any non-`..` prefix/suffix narrows the matched
            // length class. Sub-item 2 will refine this to `irrefutable iff
            // every nested pattern is irrefutable` for `Array[T, N]` only.
            PatternKind::Slice { .. } => false,
        }
    }

    /// Emit a `RefutablePattern` error if `param`'s pattern is refutable
    /// for its declared type.
    pub(super) fn check_param_irrefutable(&mut self, param: &Param, ty: &Type) {
        self.check_param_pattern_irrefutable(&param.pattern, ty);
    }

    /// A function's or a closure's parameter pattern that can fail for its
    /// type: design.md § Destructuring parameters admits any irrefutable
    /// pattern there, in functions and closures alike, so the judgement is
    /// the type's (a distinct type's `Id(n)` always matches; `Some(x)` does
    /// not), and the message names the part that can fail.
    pub(super) fn check_param_pattern_irrefutable(&mut self, pattern: &Pattern, ty: &Type) {
        // A bare parameter borrows; its pattern destructures through the
        // borrow, so it can fail exactly when it can over the value.
        let mut ty = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner.as_ref();
        }
        if self.is_irrefutable_pattern(pattern, ty) {
            return;
        }
        let what = match refutable_param_head(pattern) {
            Some(head) => format!("`{head}`"),
            None => "this pattern".to_string(),
        };
        self.type_error(
            format!(
                "a parameter's pattern must be irrefutable, and {what} matches only some values \
                 (design.md § Destructuring parameters): take the value and use `if let` or \
                 `match` in the body"
            ),
            pattern.span,
            TypeErrorKind::RefutablePattern,
        );
    }
}

/// The constructor a refused parameter pattern names, for its message:
/// `Some(..)`, `E.A { .. }`, `E.B`, `[..]`, or `None` for a pattern with
/// none.
fn refutable_param_head(p: &Pattern) -> Option<String> {
    match &p.kind {
        PatternKind::TupleVariant { path, .. } => Some(format!("{}(..)", path.join("."))),
        PatternKind::Struct { path, .. } => Some(format!("{} {{ .. }}", path.join("."))),
        PatternKind::Binding(name) if name.contains('.') => Some(name.clone()),
        PatternKind::AtBinding { pattern, .. } => refutable_param_head(pattern),
        PatternKind::Slice { .. } => Some("[..]".to_string()),
        _ => None,
    }
}

/// Slice 5 helper — does the arm list include a catch-all pattern?
/// `_` (Wildcard) is the canonical form; a bare binding (`x`) whose
/// name is NOT one of the scrutinee enum's variants without a guard
/// also catches every value and counts as a catch-all. Or-patterns
/// whose alternatives include a wildcard, and `name @ _` at-bindings,
/// are also catch-alls. A guarded arm (`x if cond =>`) is NOT a
/// catch-all because the guard can fail.
///
/// `variant_names` is the scrutinee enum's variant-name set:
/// `PatternKind::Binding("Read")` matches a `Read` variant constructor
/// when `Read` is in the set (not a catch-all) but a free binding
/// otherwise (catch-all). The parser cannot distinguish these at
/// parse time — `Binding(name)` is the surface for both — so the
/// typechecker discriminates here using its env.
fn arms_contain_catchall(
    arms: &[MatchArm],
    variant_names: &std::collections::HashSet<&str>,
) -> bool {
    arms.iter()
        .any(|arm| arm.guard.is_none() && pattern_is_catchall(&arm.pattern, variant_names))
}

fn pattern_is_catchall(p: &Pattern, variant_names: &std::collections::HashSet<&str>) -> bool {
    match &p.kind {
        PatternKind::Wildcard => true,
        // A qualified unit variant (`Kind.A`) is a `Binding` of the dotted
        // path, never a catch-all (B-2026-11-07-23).
        PatternKind::Binding(name) => !name.contains('.') && !variant_names.contains(name.as_str()),
        PatternKind::AtBinding { pattern, .. } => pattern_is_catchall(pattern, variant_names),
        PatternKind::Or(alts) => alts.iter().any(|p| pattern_is_catchall(p, variant_names)),
        _ => false,
    }
}

/// `#[non_exhaustive]` slice 7 — build the machine-applicable fix-it
/// that inserts the rest-pattern (`..`) into a cross-package
/// struct pattern. With existing fields, the insertion is anchored
/// just after the last field (so the result reads `Foo { a, b, .. }`
/// even when the pattern has trailing whitespace before the `}`).
/// With no fields, the insertion lands just before the closing `}`
/// of the pattern. The `pattern_span` is the whole struct-pattern
/// span ending at `}`; field spans cover the field name and any
/// nested sub-pattern. Insertion-only — never replaces existing
/// source text.
fn non_exhaustive_pattern_fix_it(
    pattern_span: &Span,
    fields: &[crate::ast::FieldPattern],
) -> crate::typechecker::FixIt {
    let (offset, line, column, replacement) = if let Some(last) = fields.last() {
        // Insert `, ..` right after the last field's span. Works
        // cleanly whether the source has `Foo { a, b }`,
        // `Foo { a, b, }`, or `Foo {a,b}` — the comma we emit
        // chains onto the existing last-field token unambiguously.
        let after_last = last.span.offset + last.span.length;
        (after_last, last.span.line, last.span.column, ", ..")
    } else {
        // Empty field list — `Foo { }`. Insert `..` just before
        // `}`. `pattern_span.length` is always >= 1 because the
        // pattern source ends with `}`, so `length - 1` is a
        // valid byte offset pointing at `}`.
        let brace = pattern_span.offset + pattern_span.length.saturating_sub(1);
        (brace, pattern_span.line, pattern_span.column, "..")
    };
    crate::typechecker::FixIt {
        span: Span {
            line,
            column,
            offset,
            length: 0,
        },
        replacement: replacement.to_string(),
    }
}

/// `#[non_exhaustive]` slice 7 — build the machine-applicable fix-it
/// that appends a wildcard arm to a cross-package non-exhaustive
/// match. With existing arms, the insertion anchors right after the
/// last arm (using its own span, before any trailing comma) and the
/// replacement starts with `, ` so it chains cleanly regardless of
/// whether the source already carried a trailing comma. With no
/// arms, the insertion anchors just before the closing `}` of the
/// match block and emits the bare arm with no leading comma.
/// Insertion-only — never replaces existing source text.
/// Build a machine-applicable fix-it that inserts `arm` (a full
/// `pattern => body`, no trailing comma) into a non-exhaustive `match`.
/// When the match has arms, the arm is inserted after the last one prefixed
/// with `, ` (the last arm's span ends before any trailing comma, so this
/// yields a well-formed comma-separated list); an empty match inserts just
/// before the closing brace. The span is a zero-length insertion point.
/// Whether a missing arm of a match on `ty` can be written from its
/// witness: a bool, an enum, or a tuple of those, whose witnesses render as
/// patterns (`false`, `Failed(_)`, `(Green, _)`). An integer or string
/// witness describes a range or a wildcard, not an arm to add.
fn arms_are_synthesizable(ty: &Type, env: &crate::typechecker::TypeEnv) -> bool {
    match ty {
        Type::Bool => true,
        Type::Named { name, .. } => env.enums.contains_key(name),
        Type::Tuple(elems) => elems.iter().all(|e| arms_are_synthesizable(e, env)),
        // A borrowed parameter in a tuple scrutinee: `match (c, b)`.
        Type::Ref(inner) | Type::MutRef(inner) => arms_are_synthesizable(inner, env),
        _ => false,
    }
}

fn non_exhaustive_match_fix_it(
    match_span: &Span,
    arms: &[MatchArm],
    arm: &str,
) -> crate::typechecker::FixIt {
    let (offset, line, column, replacement) = if let Some(last) = arms.last() {
        let after_last = last.span.offset + last.span.length;
        (
            after_last,
            last.span.line,
            last.span.column,
            format!(", {arm}"),
        )
    } else {
        let brace = match_span.offset + match_span.length.saturating_sub(1);
        (brace, match_span.line, match_span.column, arm.to_string())
    };
    crate::typechecker::FixIt {
        span: Span {
            line,
            column,
            offset,
            length: 0,
        },
        replacement,
    }
}

/// B-2026-09-23-28: the type a field of a borrowed tuple binds at when a tuple
/// pattern destructures through the borrow. Mirrors `element_type_of`'s rule
/// for a bare `for` over a borrowed collection: a Copy scalar is copied out by
/// value, an aggregate stays borrowed (same borrow form as the tuple), and a
/// field that is already a borrow is left as it is.
impl<'a> super::TypeChecker<'a> {
    /// v2 core §4.6: whether a plain binding of a `Copy` part copies it: not
    /// an explicit `ref` / `mut ref` binding, and not of a reference type.
    /// Whether `t` is a literal's variable that no use has fixed yet.
    pub(super) fn is_open_literal(&self, t: &Type) -> bool {
        matches!(
            super::inference::resolve_type_var_top(t, &self.env.substitutions),
            Type::TypeVar(id) if super::inference::literal_var_kind(id).is_some()
        )
    }

    fn core_binding_copies(&self, pattern: &Pattern, expected: &Type) -> bool {
        let key = SpanKey::from_span(&pattern.span);
        (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
            && !matches!(
                expected,
                Type::Ref(_) | Type::MutRef(_) | Type::Error | Type::TypeVar(_)
            )
            && !self.program.ref_binding_spans.contains(&key)
            && !self.program.mut_ref_binding_spans.contains(&key)
            && self.is_copy_type_during_check(expected)
    }
}

fn borrowed_field_binding_ty(field: &Type, is_mut: bool) -> Type {
    match field {
        Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char => field.clone(),
        Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. } | Type::Error => field.clone(),
        _ if is_mut => Type::MutRef(Box::new(field.clone())),
        _ => Type::Ref(Box::new(field.clone())),
    }
}

/// Does `name` occur in `ty` as a type parameter itself, rather than only as
/// the receiver of an associated-type projection?
fn param_occurs_bare(ty: &Type, name: &str) -> bool {
    match ty {
        Type::TypeParam(p) => p == name,
        Type::Tuple(ts) => ts.iter().any(|t| param_occurs_bare(t, name)),
        Type::Array { element, .. } | Type::Slice { element, .. } => {
            param_occurs_bare(element, name)
        }
        Type::Ref(t) | Type::MutRef(t) | Type::Weak(t) | Type::Pointer { inner: t, .. } => {
            param_occurs_bare(t, name)
        }
        Type::Named { args, .. } => args.iter().any(|t| param_occurs_bare(t, name)),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => {
            params.iter().any(|t| param_occurs_bare(t, name))
                || param_occurs_bare(return_type, name)
        }
        Type::AssocProjection {
            args,
            receiver_args,
            ..
        } => args
            .iter()
            .chain(receiver_args)
            .any(|t| param_occurs_bare(t, name)),
        _ => false,
    }
}

/// The branch type a `String` literal slot and a `Str` view slot share: the
/// view, slot by slot through tuples. `None` when the two differ otherwise.
fn str_view_join(a: &Type, b: &Type) -> Option<Type> {
    match (a, b) {
        _ if a == b => Some(a.clone()),
        (Type::Str, v) | (v, Type::Str) if super::exprs::is_str_view(v) => Some(v.clone()),
        (Type::Tuple(xs), Type::Tuple(ys)) if xs.len() == ys.len() => xs
            .iter()
            .zip(ys)
            .map(|(x, y)| str_view_join(x, y))
            .collect::<Option<Vec<_>>>()
            .map(Type::Tuple),
        _ => None,
    }
}

/// True when `expr`, typed `ty`, becomes `want` by retyping string literals
/// alone: every slot where the two differ is a literal.
fn literal_slots_fit(expr: &Expr, ty: &Type, want: &Type) -> bool {
    if ty == want {
        return true;
    }
    match (&expr.kind, ty, want) {
        (ExprKind::StringLit(_), Type::Str, w) => super::exprs::is_str_view(w),
        (ExprKind::Tuple(items), Type::Tuple(ts), Type::Tuple(ws))
            if items.len() == ts.len() && ts.len() == ws.len() =>
        {
            items
                .iter()
                .zip(ts.iter().zip(ws))
                .all(|(e, (t, w))| literal_slots_fit(e, t, w))
        }
        (ExprKind::Block(b), _, _) => b
            .final_expr
            .as_deref()
            .is_some_and(|f| literal_slots_fit(f, ty, want)),
        // A nested `if` or `match` made of literals is one too: `_ => if c {
        // "" } else { "bad" }` beside a `Str` arm (B-2026-10-19-4).
        (
            ExprKind::If {
                then_block,
                else_branch: Some(else_expr),
                ..
            },
            _,
            _,
        ) => {
            then_block
                .final_expr
                .as_deref()
                .is_some_and(|f| literal_slots_fit(f, ty, want))
                && literal_slots_fit(else_expr, ty, want)
        }
        (ExprKind::Match { arms, .. }, _, _) => {
            !arms.is_empty() && arms.iter().all(|a| literal_slots_fit(&a.body, ty, want))
        }
        _ => false,
    }
}

impl<'a> super::TypeChecker<'a> {
    /// design.md § String literals: a string literal is a `Str` wherever a
    /// `Str` is expected, and a branch beside one that yields a `Str` view is
    /// such a place: `match .. { Some(i) => s[i..].trim(), None => "" }`
    /// (B-2026-10-15-110). When the branch types differ only in slots where one
    /// branch has a view and the others a literal, the literals are retyped
    /// to the view and every branch takes the joined type. `None` marks a
    /// branch with no expression to retype.
    pub(super) fn view_string_literal_branches(
        &mut self,
        branches: &[Option<&Expr>],
        types: &mut [Type],
    ) {
        // A branch's tuple of literals leaves its numbers open (B-2026-11-27-17):
        // they meet a settled sibling's, or each other's, first, part by
        // part, so `(2, "")` beside `(1, view)` joins as it did when both
        // numbers were settled `i64`s. Only tuples: two bare literals of
        // different kinds (`if c { 1 } else { 2.5 }`) stay a mismatch, and
        // pairing them made the `1` a float.
        let open_tuple = |this: &Self, t: &Type| {
            matches!(this.resolved_now(t), Type::Tuple(_)) && this.has_open_literal(t)
        };
        if types.iter().any(|t| open_tuple(self, t)) {
            let live = |t: &&Type| matches!(self.resolved_now(t), Type::Tuple(_));
            let peer = types
                .iter()
                .filter(live)
                .find(|t| !self.has_open_literal(t))
                .or_else(|| types.iter().find(live))
                .cloned();
            if let Some(peer) = peer {
                for t in types.iter_mut() {
                    if open_tuple(self, t) {
                        self.pair_open_literals(t, &peer);
                        *t = self.resolved_now(t);
                    }
                }
            }
        }
        let mut want: Option<Type> = None;
        for t in types.iter() {
            if matches!(t, Type::Never | Type::Error) {
                continue;
            }
            want = match want {
                None => Some(t.clone()),
                Some(w) => match str_view_join(&w, t) {
                    Some(j) => Some(j),
                    None => return,
                },
            };
        }
        let Some(want) = want else { return };
        let fits = branches.iter().zip(types.iter()).all(|(e, t)| {
            matches!(t, Type::Never | Type::Error)
                || *t == want
                || e.is_some_and(|e| literal_slots_fit(e, t, &want))
        });
        if !fits {
            return;
        }
        for (e, t) in branches.iter().zip(types.iter_mut()) {
            if matches!(t, Type::Never | Type::Error) || *t == want {
                continue;
            }
            if let Some(e) = e {
                self.retype_literal_slots(e, t, &want);
            }
            *t = want.clone();
        }
    }

    /// The element type of a non-empty collection literal: every element
    /// is assignable to the first, after string literals beside a `Str`
    /// view take the view (`vec![("one", AB), ("two", "cd")]` with `AB: Str`,
    /// B-2026-10-14-68).
    /// B-2026-10-20-6: a `Vec` or `Set` literal typed by synthesis, so a
    /// later check may type its string literals as `Str`.
    pub(super) fn record_collection_literal(
        &mut self,
        expr: &Expr,
        kind: &'static str,
        items: &[Expr],
    ) {
        self.collection_literal_spans.insert(
            crate::resolver::SpanKey::from_span(&expr.span),
            (expr.id, kind, items.iter().map(|e| e.span).collect()),
        );
    }

    pub(super) fn infer_collection_elements(&mut self, elements: &[Expr]) -> Type {
        let mut tys: Vec<Type> = vec![self.infer_expr(&elements[0])];
        for e in &elements[1..] {
            // A later element takes the first one's type where only check
            // mode can type it as written: `("two", "cd")` after `("one",
            // AB)` with `AB: Str` (B-2026-10-14-68).
            let t = self.infer_later_elem(e, &tys[0]);
            tys.push(t);
        }
        // A first element that is only unsuffixed literals takes the type
        // of a later element that is not, as a branch of literals takes its
        // sibling's: `[0, r as i32]` is a `Vec[i32]`, as `[r as i32, 0]`
        // already was (kata 2055's Rust arm, `vec![0, r as i32]`).
        if Self::is_literal_tree(&elements[0], &tys[0]) {
            let peer = elements
                .iter()
                .zip(&tys)
                .skip(1)
                .find(|(e, t)| {
                    matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_))
                        && !Self::is_literal_tree(e, t)
                })
                .map(|(_, t)| t.clone());
            if let Some(peer) = peer.filter(|p| *p != tys[0]) {
                for (e, t) in elements.iter().zip(tys.iter_mut()) {
                    if *t != peer && Self::is_literal_tree(e, &peer) {
                        self.promote_literal_tree(e, &peer);
                        *t = peer.clone();
                    }
                }
            }
        }
        let bodies: Vec<Option<&Expr>> = elements.iter().map(Some).collect();
        self.view_string_literal_branches(&bodies, &mut tys);
        let mut first_ty = tys[0].clone();
        for (elem, ty) in elements[1..].iter().zip(&tys[1..]) {
            // Elements still carrying inference variables meet as an
            // `if`/`else` join's branches do: `[Vec.new(), Vec.new()]`,
            // `[None, Some(1)]` (B-2026-10-25-6).
            if (super::exprs::contains_type_var(&first_ty) || super::exprs::contains_type_var(ty))
                && super::inference::unify_types(
                    &first_ty,
                    ty,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                )
            {
                first_ty = resolve_type_vars(
                    &first_ty,
                    &self.env.substitutions,
                    &HashMap::new(),
                    &self.env.const_substitutions,
                    &HashMap::new(),
                );
                continue;
            }
            // A slot one element leaves open (`None`'s `T`) takes the
            // other's, as a branch join's does: the open one may come after
            // the slot is decided, `Err(0)` in `[Err(1), Ok(5), Err(0)]`
            // (B-2026-11-21-4).
            let in_scope: std::collections::HashSet<&str> = self
                .enclosing_bounds
                .keys()
                .map(|s| s.as_str())
                .chain(["Self"])
                .collect();
            if find_unbound_type_param(&first_ty, &in_scope).is_some()
                || find_unbound_type_param(ty, &in_scope).is_some()
            {
                if let Some(joined) = self.join_branch_types(&first_ty, ty) {
                    first_ty = joined;
                    continue;
                }
            }
            self.check_assignable(&first_ty, ty, elem.span);
        }
        first_ty
    }

    fn retype_literal_slots(&mut self, expr: &Expr, ty: &Type, want: &Type) {
        if ty == want {
            return;
        }
        match (&expr.kind, ty, want) {
            (ExprKind::Tuple(items), Type::Tuple(ts), Type::Tuple(ws)) => {
                for (e, (t, w)) in items.iter().zip(ts.iter().zip(ws)) {
                    self.retype_literal_slots(e, t, w);
                }
            }
            (ExprKind::Block(b), _, _) => {
                if let Some(f) = b.final_expr.as_deref() {
                    self.retype_literal_slots(f, ty, want);
                }
            }
            (
                ExprKind::If {
                    then_block,
                    else_branch: Some(else_expr),
                    ..
                },
                _,
                _,
            ) => {
                if let Some(f) = then_block.final_expr.as_deref() {
                    self.retype_literal_slots(f, ty, want);
                }
                self.record_expr_type(&then_block.span, want);
                self.retype_literal_slots(else_expr, ty, want);
            }
            (ExprKind::Match { arms, .. }, _, _) => {
                for arm in arms {
                    self.retype_literal_slots(&arm.body, ty, want);
                }
            }
            _ => {}
        }
        self.record_expr_type(&expr.span, want);
    }
}

/// Which refutable-`let` form [`TypeChecker::warn_irrefutable_let`] reports.
#[derive(Clone, Copy)]
pub(super) enum LetForm {
    If,
    While,
    Else,
}
