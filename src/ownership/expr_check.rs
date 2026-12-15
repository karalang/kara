//! Expression-level ownership checking: consume / read passes.
//!
//! Houses the two recursive expression walkers and their helpers:
//!
//! - `check_expr_consuming` — visits an expression in
//!   *consuming* context (the value flows into an owned slot —
//!   let binding, function call by value, return). Marks the
//!   underlying binding's `ValueState` as `Moved` on the
//!   consume-leaf identifier path.
//! - `check_expr_reading` — visits an expression in *reading*
//!   context (the value is only inspected; ownership stays where
//!   it is). The big match dispatch covers every `ExprKind` —
//!   field access, method call, control-flow expressions, closures,
//!   borrows, etc.
//! - `consume_named_binding` — moves a single named binding into
//!   `Moved` state, applying Copy-typed semantics + RC trigger
//!   recording.
//! - `handle_uninit_read`, `handle_moved_use` — diagnostic-emission
//!   helpers for the two consume-after-X error shapes.
//! - `check_call_callee` — call-position dispatch shared between
//!   the consuming + reading walks.
//! - Pattern probe helpers: `is_unit_variant_name`,
//!   `pattern_binds_anything`, `is_borrow_typed_scrutinee`,
//!   `root_identifier`.
//!
//! Lives in a sibling `impl<'a> super::OwnershipChecker<'a>` block.

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::resolver::SpanKey;
use crate::token::Span;
use crate::typechecker::Type;

use super::{
    apply_loop_break_dominance, merge_branch_into, merge_states, restore_uninit_after_loop,
    snapshot_uninit, BorrowKind, CapturePath, LoopDaFrame, OwnershipError, OwnershipErrorKind,
    OwnershipMode, ParamUsage, ValueState,
};

/// Methods whose owned result holds nothing of a range-view receiver, so the
/// view's borrow ends at the call (B-2026-10-18-5). An iterator is owned by
/// type but still reads the view, which is why this is a list and not a test
/// of the result type alone.
const RANGE_VIEW_COPY_OUT_METHODS: &[&str] = &[
    "to_string",
    "to_owned",
    "to_vec",
    "clone",
    "len",
    "is_empty",
    "contains",
    "starts_with",
    "ends_with",
    "to_uppercase",
    "to_lowercase",
    "to_ascii_lowercase",
    "to_ascii_uppercase",
];

impl<'a> super::OwnershipChecker<'a> {
    /// B-2026-08-17-17 — resolve which enclosing frame a `break` exits and,
    /// when that frame is a collecting bare-`loop` frame, snapshot the
    /// tracked bindings' states at this exit. An unlabeled `break` targets
    /// the innermost loop frame; a labeled one targets the frame carrying
    /// that label. A label that matches nothing on the stack (a labeled
    /// BLOCK, or a resolver-rejected stray) is by construction not an exit
    /// of any tracked loop — `break 'blk` never lands in the code
    /// immediately after a `loop` — so it records nothing.
    fn record_break_for_loop_da(
        &mut self,
        label: Option<&str>,
        states: &std::collections::HashMap<String, ValueState>,
    ) {
        let idx = match label {
            None => self.loop_da_stack.iter().rposition(|f| f.is_loop),
            Some(l) => self
                .loop_da_stack
                .iter()
                .rposition(|f| f.label.as_deref() == Some(l)),
        };
        let Some(i) = idx else { return };
        let frame = &mut self.loop_da_stack[i];
        if !frame.collects {
            return;
        }
        let snap = frame
            .pre_uninit_keys
            .iter()
            .filter_map(|k| states.get(k).map(|s| (k.clone(), s.clone())))
            .collect();
        frame.break_snapshots.push(snap);
    }
    /// Mark a named binding as consumed at `use_span`. Used by the
    /// MethodCall receiver-consume path (step 1) so the consume does
    /// not depend on `expr_types[span]`, which is unreliable at the
    /// root of a chained access (`c.inner.unwrap()` aliases all spans
    /// to `c`'s span and the typechecker's last-write-wins puts the
    /// method's return type there). Reads the binding's actual type
    /// from `param_types` (params) or `binding_types` (locals); both
    /// are keyed by name and so are immune to the span aliasing.
    pub(crate) fn consume_named_binding(
        &mut self,
        name: &str,
        use_span: &Span,
        states: &mut HashMap<String, ValueState>,
        param_types: &HashMap<String, Type>,
        param_usage: &mut HashMap<String, ParamUsage>,
    ) {
        if self.handle_uninit_read(name, use_span, states) {
            return;
        }
        if self.handle_moved_use(name, use_span, states) {
            return;
        }
        // Slice 3 — a `bare self`-consuming method call on a chain like
        // `u.profile.method()` lands here once the receiver root has
        // been identified. Treat as a whole-root consume of the named
        // binding so any overlapping closure-capture borrow fires.
        let place = super::PlaceExpr {
            root: name.to_string(),
            projections: Vec::new(),
        };
        self.check_consume_vs_closure_captures(&place, use_span);
        let is_copy = if let Some(t) = param_types.get(name) {
            self.is_copy_type(t)
        } else if let Some(t) = self.binding_types.get(name) {
            self.is_copy_type(t)
        } else {
            // Unknown — conservative default: assume non-Copy so the
            // consume actually fires. False-positive Copy classification
            // here (a "consume" of a Copy local that the table missed)
            // would silently miss real moves; default to non-Copy is the
            // safer error mode.
            false
        };
        if !is_copy {
            states.insert(name.to_string(), ValueState::Moved { at: *use_span });
            if let Some(usage) = param_usage.get_mut(name) {
                *usage = ParamUsage::Consumed;
            }
        } else if let Some(usage) = param_usage.get_mut(name) {
            if *usage == ParamUsage::Unused {
                *usage = ParamUsage::Read;
            }
        }
    }

    /// Whether `name` is a unit-variant of any known enum. The parser cannot
    /// distinguish `None` (variant ref) from `let None = ...` (fresh binding),
    /// so both reach ownership as `PatternKind::Binding(name)`. The typechecker
    /// disambiguates per-arm against the scrutinee's type; for pattern-binding
    /// classification in match scrutinee analysis we use a coarser global
    /// check — matching any unit variant by name. Over-permissive only in the
    /// pathological case of a real binding shadowing a known variant name,
    /// which is non-idiomatic.
    fn is_unit_variant_name(&self, name: &str) -> bool {
        self.typecheck_result
            .enum_info
            .values()
            .any(|info| info.variants.iter().any(|(vn, _)| vn == name))
    }

    /// Whether the pattern binds at least one fresh value-name. Wildcards,
    /// literal patterns, range patterns, and pure unit-variant references
    /// don't bind. Used by step 4 of the consume predicate (match scrutinee
    /// classification): if any arm pattern binds anything, the scrutinee
    /// is consumed (subject to Copy).
    /// [`crate::ownership::core_copied_parts`] for this walker.
    pub(super) fn core_copied_parts(&self, pattern: &Pattern, value: &Expr) -> Option<Vec<Expr>> {
        crate::ownership::core_copied_parts(
            pattern,
            value,
            self.typecheck_result,
            &|t| self.is_copy_type(t),
            &|p| self.pattern_binds_anything(p),
        )
    }

    pub(super) fn pattern_binds_anything(&self, pattern: &Pattern) -> bool {
        match &pattern.kind {
            PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::RangePattern { .. } => {
                false
            }
            // v2 core §4.6: a `ref name` / `mut ref name` binding borrows its
            // part and moves nothing (the strict commands only; legacy's
            // backends still move the scrutinee there).
            PatternKind::Binding(name) => {
                let borrows = crate::ownership::core_rules()
                    && self
                        .program
                        .ref_binding_spans
                        .contains(&SpanKey::from_span(&pattern.span));
                !self.is_unit_variant_name(name) && !borrows
            }
            // `ref name @ PATTERN` flips the whole subtree to borrow mode
            // (design.md § @ Bindings) — nothing under it binds by-move,
            // so it never consumes the scrutinee. A plain `name @` binds
            // the whole value by-move.
            PatternKind::AtBinding { by_ref, .. } => !by_ref,
            PatternKind::Tuple(patterns) | PatternKind::TupleVariant { patterns, .. } => {
                patterns.iter().any(|p| self.pattern_binds_anything(p))
            }
            PatternKind::Struct { fields, .. } => fields.iter().any(|f| match &f.pattern {
                Some(sub) => self.pattern_binds_anything(sub),
                // Shorthand `Container { name }` binds `name`.
                None => true,
            }),
            PatternKind::Or(alts) => alts.iter().any(|p| self.pattern_binds_anything(p)),
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                // The rest binding borrows, never moves, even under an owned
                // scrutinee (design.md § Slice and array patterns,
                // B-2026-11-25-26, B-2026-11-25-44).
                (matches!(rest, Some(RestPattern::Bound(..))) && !crate::ownership::core_rules())
                    || prefix
                        .iter()
                        .chain(suffix.iter())
                        .any(|p| self.pattern_binds_anything(p))
            }
        }
    }

    /// Whether `scrutinee`'s type is `ref T` / `mut ref T` — match
    /// ergonomics treat such scrutinees as always-read regardless of
    /// what the arms bind, since the typechecker has wrapped each arm
    /// binding's type in the corresponding borrow form (design.md
    /// § Match Arm Binding Modes). Looks up the scrutinee's type via
    /// the per-span `expr_types` table the typechecker populates;
    /// falls back to `param_types` when the scrutinee is a bare
    /// parameter identifier (the span table can lag in synthesised
    /// expressions, but param_types is authoritative for parameters).
    pub(super) fn is_borrow_typed_scrutinee(
        &self,
        scrutinee: &Expr,
        param_types: &HashMap<String, Type>,
    ) -> bool {
        let ty = self
            .typecheck_result
            .expr_type(scrutinee)
            .cloned()
            .or_else(|| match &scrutinee.kind {
                ExprKind::Identifier(name) => param_types.get(name).cloned(),
                _ => None,
            });
        if matches!(ty, Some(Type::Ref(_)) | Some(Type::MutRef(_))) {
            return true;
        }
        // B-2026-11-04-35: a field of a place reached through a borrow
        // (`p.cost` with `p` from `.iter()`) is matched in place: its
        // bindings borrow too (core semantics §4.6), so the match reads it.
        let mut e = scrutinee;
        while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
            &e.kind
        {
            e = object;
        }
        if std::ptr::eq(e, scrutinee) {
            return false;
        }
        let root = self
            .typecheck_result
            .expr_type(e)
            .cloned()
            .or_else(|| match &e.kind {
                ExprKind::Identifier(name) => param_types
                    .get(name)
                    .or_else(|| self.binding_types.get(name))
                    .cloned(),
                _ => None,
            });
        matches!(root, Some(Type::Ref(_)) | Some(Type::MutRef(_)))
    }

    /// GPU-SLIP-4b-2b: the buffer argument (index 1) of a resident
    /// `gpu.dispatch(kernel, buf: GpuBuffer[S], …)` is BORROWED, not consumed
    /// (owner-decided) — so a fixed-binding sim loop `grid = gpu.dispatch(k, grid,
    /// …)` reads `grid` and reassigns it as clean linear ownership, rather than
    /// hitting the consume-then-reuse RC fallback (a `GpuBuffer` is not a
    /// shareable/refcounted type). Scoped to a `GpuBuffer` arg so the existing
    /// `Vec[S]` (GPU-SLIP-3) dispatch — whose buffer is consumed — is untouched.
    fn is_gpu_dispatch_buffer_borrow(&self, method_call: &Expr, arg_index: usize) -> bool {
        if arg_index != 1 {
            return false;
        }
        let ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } = &method_call.kind
        else {
            return false;
        };
        if method != "dispatch" || !matches!(&object.kind, ExprKind::Identifier(n) if n == "gpu") {
            return false;
        }
        let Some(arg) = args.get(1) else {
            return false;
        };
        let ty = self
            .typecheck_result
            .expr_types
            .get(&SpanKey::from_span(&arg.value.span));
        matches!(ty, Some(Type::Named { name, .. }) if name == "GpuBuffer")
    }

    /// `v[a..b]`: an index whose index is a range literal, i.e. a slice view.
    pub(crate) fn is_range_view(expr: &Expr) -> bool {
        matches!(&expr.kind, ExprKind::Index { index, .. }
            if matches!(index.kind, ExprKind::Range { .. }))
    }

    pub(crate) fn root_identifier(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Identifier(name) => Some(name.clone()),
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => Self::root_identifier(object),
            // `*r` — the root being mutated is the reference variable `r` itself.
            ExprKind::Unary {
                op: crate::ast::UnaryOp::Deref,
                operand,
            } => Self::root_identifier(operand),
            _ => None,
        }
    }

    /// Check an expression in a "consuming" context (e.g., passed to a function,
    /// returned, assigned to a variable). Non-Copy values are moved.
    /// Disjoint capture slice 3 — this is the *external* entry point and
    /// fires `check_consume_vs_closure_captures` against the full place-
    /// expression chain (computed via `place_expr_root`). The inner walker
    /// `check_expr_consuming_inner` is used by the FieldAccess/TupleIndex
    /// arm's recursion into its `object` so the closure-capture conflict
    /// is checked exactly once per chain (at the chain root, where the
    /// projection is precise). Without that one-fire discipline a chain
    /// like `let _x = u.history` would recurse through Identifier(`u`)
    /// with an empty-projection consume — bidirectional prefix overlap
    /// against any captured `u`-rooted path — false-firing even for
    /// disjoint sibling-path closures.
    pub(crate) fn check_expr_consuming(
        &mut self,
        expr: &Expr,
        states: &mut HashMap<String, ValueState>,
        param_types: &HashMap<String, Type>,
        param_usage: &mut HashMap<String, ParamUsage>,
    ) {
        // Slice 3 — fire the closure-capture conflict check only when
        // the expression would actually move (non-Copy). Copy reads
        // (`let _u = o.x` where `o.x: i64`) don't disturb a live ref
        // capture; the per-variant arms route them through the reading
        // path anyway. Without this gate the conflict check false-fires
        // on every Copy field/leaf consume.
        if let Some(place) = self.place_expr_root(expr) {
            if !self.consume_expr_is_copy(expr, param_types) {
                self.check_consume_vs_closure_captures(&place, &expr.span);
            }
        }
        self.check_expr_consuming_inner(expr, states, param_types, param_usage);
    }

    /// Slice 3 helper — whether the expression's type is Copy at this
    /// consume site. Mirrors the per-variant Copy gate the Identifier
    /// and FieldAccess/TupleIndex arms use (param_types → binding_types
    /// → typechecker `expr_types`, in that order), centralised here so
    /// the conflict check can suppress itself on Copy reads.
    fn consume_expr_is_copy(&self, expr: &Expr, param_types: &HashMap<String, Type>) -> bool {
        if let ExprKind::Identifier(name) = &expr.kind {
            if let Some(t) = param_types.get(name) {
                return self.is_copy_type(t);
            }
            if let Some(t) = self.binding_types.get(name) {
                return self.is_copy_type(t);
            }
        }
        self.typecheck_result
            .expr_type(expr)
            .map(|t| self.is_copy_type(t))
            .unwrap_or(false)
    }

    /// Inner consume walker — invoked by the public `check_expr_consuming`
    /// after the slice-3 closure-capture conflict check, and re-entered
    /// by the FieldAccess/TupleIndex partial-move recursion (which skips
    /// the conflict check; see `check_expr_consuming`'s doc comment).
    pub(crate) fn check_expr_consuming_inner(
        &mut self,
        expr: &Expr,
        states: &mut HashMap<String, ValueState>,
        param_types: &HashMap<String, Type>,
        param_usage: &mut HashMap<String, ParamUsage>,
    ) {
        match &expr.kind {
            ExprKind::Identifier(name) => {
                if self.handle_uninit_read(name, &expr.span, states) {
                    return;
                }
                let is_copy = if let Some(t) = param_types.get(name) {
                    self.is_copy_type(t)
                } else {
                    // Local binding not in param_types — consult typecheck result
                    self.typecheck_result
                        .expr_type(expr)
                        .map(|t| self.is_copy_type(t))
                        .unwrap_or(false)
                };

                if self.handle_moved_use(name, &expr.span, states) {
                    return;
                }

                if !is_copy {
                    // Slice 2 — before the move proceeds, check whether
                    // any slice borrow into this binding is live. If so,
                    // emit shape C (move-of-borrowed). The move itself
                    // still proceeds so downstream state stays consistent.
                    self.check_move_of_borrowed(name, &expr.span);
                    // Non-copy value is consumed → mark as moved.
                    states.insert(name.clone(), ValueState::Moved { at: expr.span });
                    if let Some(usage) = param_usage.get_mut(name) {
                        *usage = ParamUsage::Consumed;
                    }
                } else if let Some(usage) = param_usage.get_mut(name) {
                    if *usage == ParamUsage::Unused {
                        *usage = ParamUsage::Read;
                    }
                }
            }
            ExprKind::Call { callee, args } => {
                self.mark_mut_fn_call(callee);
                // Slice 2 — call-statement-scoped slice borrows; see
                // `check_expr_reading`'s Call arm for rationale.
                let snapshot = self.snapshot_active_borrow_lens();
                self.check_call_callee(callee, states, param_types, param_usage);
                // Exclusive-borrow rule across the call's arguments (B-2026-06-17-6):
                // reject two overlapping arg places where one is `mut ref`/`mut Slice`.
                // A local binding or parameter shadows a function of the
                // same name: `let take = |n: own String| ..` is not
                // `mem.take` (B-2026-10-30-2), so it takes the
                // function-value default below, and none of the name-keyed
                // formal tables (slice kind, ref kind, aliasing, captures)
                // speak for it (B-2026-12-04-41). The MIR borrow checker
                // checks its arguments against its own type.
                let local_callee = matches!(&callee.kind, ExprKind::Identifier(n)
                    if states.contains_key(n) || param_types.contains_key(n));
                if !local_callee {
                    self.check_exclusive_borrow_arg_aliasing(callee, args);
                }
                for (i, arg) in args.iter().enumerate() {
                    // Step 2 (consume-predicate): the arg's classification
                    // is driven by the callee's declared parameter mode.
                    // `ref T` / `mut ref T` / `mut Slice[T]` slots are
                    // borrow positions — read, not consume — regardless of
                    // whether the call-site `mut <expr>` marker is present
                    // (the marker is required by Part 1½ for `MutRef` slots
                    // but is itself a borrow signal, not a move signal).
                    // Bare-T slots consume per the existing rule. Unknown
                    // callees (function-typed values, etc.) fall back to
                    // the prior consume-on-no-marker default.
                    let is_borrow = arg.mut_marker
                        || if local_callee {
                            self.local_fn_value_arg_is_borrow(callee, i, param_types)
                        } else {
                            self.arg_is_borrow_position(callee, i)
                        };
                    if is_borrow {
                        self.check_expr_reading(&arg.value, states, param_types, param_usage);
                    } else {
                        self.check_expr_consuming(&arg.value, states, param_types, param_usage);
                    }
                    // B-2026-08-21-7 — the marker is a write; both Call arms
                    // route through the one helper so they cannot drift.
                    self.report_mut_marked_arg_write(arg);
                    // The formal tables below are keyed on the callee's
                    // name, so they do not speak for a local (B-2026-12-04-41).
                    if local_callee {
                        continue;
                    }
                    // Slice 1: site (iii) call-arg coercion — see
                    // `check_expr_reading`'s Call arm for rationale.
                    if let Some(formal_mutable) = self.arg_formal_slice_kind(callee, i) {
                        self.record_slice_creation(&arg.value.span, &arg.value, formal_mutable);
                    } else if let Some(borrow_kind) = self.arg_formal_ref_borrow_kind(callee, i) {
                        // Slice 2 follow-up — non-slice ref formal cross-
                        // borrow push; see `check_expr_reading`'s Call arm
                        // for rationale. A bare `None` names no place
                        // (B-2026-10-24-28).
                        if let Some(place) = self
                            .place_expr_root(&arg.value)
                            .filter(|p| states.contains_key(&p.root))
                        {
                            self.push_active_borrow(borrow_kind, place, arg.value.span);
                        }
                    }
                }
                self.restore_active_borrows_to_snapshot(&snapshot);
                // `impl Trait` slice 4 — record the existential's capture
                // borrows AFTER the snapshot restore so they persist past
                // the call. See the analogous block in `check_expr_reading`.
                if !local_callee {
                    self.record_existential_capture_borrows(callee, args, &expr.span);
                }
            }
            ExprKind::Return(Some(inner)) => {
                self.check_expr_consuming(inner, states, param_types, param_usage);
            }
            ExprKind::StructLiteral { fields, spread, .. } => {
                for field in fields {
                    self.check_expr_consuming(&field.value, states, param_types, param_usage);
                }
                if let Some(ref s) = spread {
                    self.check_expr_consuming(s, states, param_types, param_usage);
                }
            }
            // Partial move through field projection (design.md § Consume
            // Predicate step 3). Consume of `v.field` / `v.0` / `v.a.b` is a
            // consume of the root binding `v`. Walk the projection chain by
            // recursing on `object` until the base `Identifier` fires the
            // standard consume logic. Copy fields short-circuit through the
            // reading path so the root is not falsely moved.
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                let field_is_copy = self
                    .typecheck_result
                    .expr_type(expr)
                    .map(|t| self.is_copy_type(t))
                    .unwrap_or(false);
                if field_is_copy {
                    self.check_expr_reading(expr, states, param_types, param_usage);
                } else {
                    // Slice 3 — recurse via the *inner* walker so the
                    // closure-capture conflict check (already fired at
                    // the chain root by `check_expr_consuming`) is not
                    // re-fired at the shorter chain prefix. Re-firing
                    // would false-positive at the eventual Identifier
                    // leaf (empty projection trivially overlaps every
                    // captured path under the same root).
                    let outer = self.moving_place.is_none();
                    if outer {
                        self.moving_place = self.place_expr_root(expr);
                    }
                    self.check_expr_consuming_inner(object, states, param_types, param_usage);
                    if outer {
                        self.moving_place = None;
                    }
                }
            }
            // D5 migration: moving `self` (or a part of it, through the
            // projection arm above) needs an owned receiver. Only tracked
            // when the migration walk put `self` in `param_usage`.
            ExprKind::SelfValue if param_usage.contains_key("self") => {
                let is_copy = self
                    .typecheck_result
                    .expr_type(expr)
                    .is_some_and(|t| self.is_copy_type(t));
                if !is_copy {
                    param_usage.insert("self".to_string(), ParamUsage::Consumed);
                }
                self.check_expr_reading(expr, states, param_types, param_usage);
            }
            // For compound expressions, delegate to reading (they don't consume at top level)
            _ => self.check_expr_reading(expr, states, param_types, param_usage),
        }
    }

    /// If `name`'s state is Uninit at this read, push a UseOfUninitialized
    /// error and return `true` (caller should bail out — no point trying to
    /// classify the read further). Definite-assignment failure.
    ///
    /// When the binding's declared type is `Array[T, N]` the message and
    /// suggestion are array-specific: per design.md §1097 the v1 DA analyser
    /// tracks whole-value assignment only — per-slot fills like `arr[0] = ...`
    /// do not satisfy DA — so the suggestion points users at the canonical
    /// fully-initialized constructors (the `[v; N]` literal, `Array.from_fn`;
    /// docs/library/collections.md, B-2026-10-21-30).
    pub(crate) fn handle_uninit_read(
        &mut self,
        name: &str,
        use_span: &Span,
        states: &HashMap<String, ValueState>,
    ) -> bool {
        let Some(ValueState::Uninit { let_span, .. }) = states.get(name) else {
            return false;
        };
        let is_array = matches!(self.binding_types.get(name), Some(Type::Array { .. }));
        let (message, suggestion) = if is_array {
            (
                format!(
                    "read of uninitialized array `{}` (declared at line {}:{})",
                    name, let_span.line, let_span.column
                ),
                format!(
                    "assign the whole value first — try `{} = [v; N]` or `{} = Array.from_fn(N, |i| ...)`",
                    name, name
                ),
            )
        } else {
            (
                format!(
                    "use of uninitialized binding `{}` (declared at line {}:{})",
                    name, let_span.line, let_span.column
                ),
                format!("assign to `{}` before reading it", name),
            )
        };
        self.errors.push(OwnershipError {
            message,
            span: *use_span,
            kind: OwnershipErrorKind::UseOfUninitialized,
            suggestion: Some(suggestion),
            replacement: None,
            consume_span: None,
        });
        true
    }

    /// Examine `states[name]`. Returns `true` when the binding is in
    /// `Moved` state (so the caller should bail out of further
    /// processing of this expression). All UAM and RC fallback
    /// diagnostic emission is driven by the predicate pre-pass in
    /// `populate_predicate_outputs` — round 12.17 collapsed the RC
    /// kinds; round 12.21 collapsed the `Direct` UAM kind; round
    /// 12.42 collapsed `MoveKind` into the binary
    /// `ValueState::Moved`. The legacy state machine's only remaining
    /// jobs are this short-circuit (so descendant expressions inside
    /// an already-moved identifier don't emit cascading reads) and
    /// closure-capture mode classification in `check_expr_consuming`'s
    /// `Closure` arm.
    #[allow(clippy::unused_self)]
    pub(crate) fn handle_moved_use(
        &mut self,
        name: &str,
        _use_span: &Span,
        states: &HashMap<String, ValueState>,
    ) -> bool {
        matches!(states.get(name), Some(ValueState::Moved { .. }))
    }

    /// Handle the callee position of a `Call` expression.
    ///
    /// For once-callable closure bindings (those whose body consumed
    /// at least one captured owned non-Copy value), calling the
    /// closure is itself a consuming operation. Per round 12.38, the
    /// once-callable state-machine bookkeeping moved to the predicate
    /// pipeline: `UseClassifier` (round 12.20) tags every call site
    /// of a once-callable binding as `UseKind::Consume`, the predicate
    /// pairs the first/second call as a UAM witness (or as an RC
    /// witness when the calls are dominance-incomparable), and
    /// `populate_predicate_outputs` emits the diagnostic. The legacy
    /// state-machine still walks the body for parent-state propagation
    /// and the K2 closure-capture retag, but it no longer mutates
    /// `states` for the closure binding itself on call — the predicate
    /// owns that. The callee is walked through the regular reading
    /// path so any nested non-callee subexpressions (turbofish,
    /// receiver projections) still record their use sites for inference.
    pub(crate) fn check_call_callee(
        &mut self,
        callee: &Expr,
        states: &mut HashMap<String, ValueState>,
        param_types: &HashMap<String, Type>,
        param_usage: &mut HashMap<String, ParamUsage>,
    ) {
        // Normal callee: just read it (functions are not consumed by being called).
        self.check_expr_reading(callee, states, param_types, param_usage);
    }

    /// Check an expression in a "reading" context. Values are not moved.
    /// The expression whose value a branch arm yields: a block's tail,
    /// followed through nested blocks.
    pub(crate) fn value_tail(e: &Expr) -> &Expr {
        match &e.kind {
            ExprKind::Block(b) => b.final_expr.as_deref().map_or(e, Self::value_tail),
            _ => e,
        }
    }

    pub(crate) fn check_expr_reading(
        &mut self,
        expr: &Expr,
        states: &mut HashMap<String, ValueState>,
        param_types: &HashMap<String, Type>,
        param_usage: &mut HashMap<String, ParamUsage>,
    ) {
        match &expr.kind {
            ExprKind::Identifier(name) => {
                if self.handle_uninit_read(name, &expr.span, states) {
                    return;
                }
                if self.handle_moved_use(name, &expr.span, states) {
                    return;
                }
                // Track as read for param mode inference
                if let Some(usage) = param_usage.get_mut(name) {
                    if *usage == ParamUsage::Unused {
                        *usage = ParamUsage::Read;
                    }
                }
            }
            ExprKind::SelfValue => {
                self.handle_moved_use("self", &expr.span, states);
            }
            ExprKind::Binary { left, right, op } => {
                // A comparison or a logical operator reads its operands and
                // keeps nothing, so a view one of them takes
                // (`v.as_slice() < s`) ends with it, as a call argument's
                // does (kata 1053).
                let keeps_nothing = matches!(
                    op,
                    BinOp::Eq
                        | BinOp::NotEq
                        | BinOp::Lt
                        | BinOp::LtEq
                        | BinOp::Gt
                        | BinOp::GtEq
                        | BinOp::And
                        | BinOp::Or
                );
                let snapshot = keeps_nothing.then(|| self.snapshot_active_borrow_lens());
                self.check_expr_reading(left, states, param_types, param_usage);
                self.check_expr_reading(right, states, param_types, param_usage);
                if let Some(snapshot) = snapshot {
                    self.restore_active_borrows_to_snapshot(&snapshot);
                }
            }
            ExprKind::Pipe { left, right } => {
                self.check_expr_reading(left, states, param_types, param_usage);
                self.check_expr_reading(right, states, param_types, param_usage);
            }
            ExprKind::Unary { op, operand } => {
                // `mut ref place` writes through its root, which must be
                // `let mut` like any other write (B-2026-10-15-14).
                if matches!(op, crate::ast::UnaryOp::MutRef) {
                    if let Some(root) = Self::root_identifier(operand) {
                        self.report_write_to_immutable_binding(
                            &root,
                            &expr.span,
                            OwnershipErrorKind::ReassignToImmutable,
                            format!("cannot borrow `{root}` as `mut ref`"),
                        );
                    }
                }
                self.check_expr_reading(operand, states, param_types, param_usage);
            }
            ExprKind::Call { callee, args } => {
                self.mark_mut_fn_call(callee);
                // Slice 2 — snapshot before arg walking so call-arg-
                // coerced slice borrows AND ref-formal transient borrows
                // are call-statement-scoped (drop at call return).
                // Conflicts mid-call still fire because the push side-
                // effects the diagnostic.
                let snapshot = self.snapshot_active_borrow_lens();
                self.check_call_callee(callee, states, param_types, param_usage);
                // Exclusive-borrow rule across the call's arguments (B-2026-06-17-6):
                // reject two overlapping arg places where one is `mut ref`/`mut Slice`.
                // A local shadows a function of its name (B-2026-10-30-2,
                // B-2026-12-04-41): see `check_expr_consuming`'s Call arm.
                let local_callee = matches!(&callee.kind, ExprKind::Identifier(n)
                    if states.contains_key(n) || param_types.contains_key(n));
                if !local_callee {
                    self.check_exclusive_borrow_arg_aliasing(callee, args);
                }
                for (i, arg) in args.iter().enumerate() {
                    // Step 2 (consume-predicate): see the analogous arm in
                    // `check_expr_consuming` for the rationale.
                    let is_borrow = arg.mut_marker
                        || if local_callee {
                            self.local_fn_value_arg_is_borrow(callee, i, param_types)
                        } else {
                            self.arg_is_borrow_position(callee, i)
                        };
                    if is_borrow {
                        self.check_expr_reading(&arg.value, states, param_types, param_usage);
                    } else {
                        self.check_expr_consuming(&arg.value, states, param_types, param_usage);
                    }
                    // B-2026-08-21-7 — the marker is a write; both Call arms
                    // route through the one helper so they cannot drift.
                    self.report_mut_marked_arg_write(arg);
                    // Slice 1: site (iii) call-arg coercion. When the
                    // formal slot is `Slice[T]` / `mut Slice[T]` and the
                    // arg flows in as a `Vec` / `Array` / `Slice`, the
                    // typechecker inserts an implicit slice view. Record
                    // the source attribution against the arg's span.
                    // The formal tables below are keyed on the callee's
                    // name, so they do not speak for a local (B-2026-12-04-41).
                    if local_callee {
                        continue;
                    }
                    if let Some(formal_mutable) = self.arg_formal_slice_kind(callee, i) {
                        self.record_slice_creation(&arg.value.span, &arg.value, formal_mutable);
                    } else if let Some(borrow_kind) = self.arg_formal_ref_borrow_kind(callee, i) {
                        // Slice 2 follow-up — non-slice `ref T` / `mut ref T`
                        // formal at this position. Push a transient borrow
                        // on the arg's root so cross-borrow detection fires
                        // against any live slice on the same source. The
                        // borrow drops at the call's snapshot-restore. A
                        // bare `None` names no place (B-2026-10-24-28).
                        if let Some(place) = self
                            .place_expr_root(&arg.value)
                            .filter(|p| states.contains_key(&p.root))
                        {
                            self.push_active_borrow(borrow_kind, place, arg.value.span);
                        }
                    }
                }
                self.restore_active_borrows_to_snapshot(&snapshot);
                // `impl Trait` slice 4 — for callees whose return-position
                // existential captures one or more input borrows, register
                // a slice-borrow-source entry keyed by the call's span so
                // the existing `slice_binding_sources` propagation at let
                // time and the source-scope-exit drain catch drops of the
                // captured source while the returned existential is still
                // bound. Pushed AFTER `restore_active_borrows_to_snapshot`
                // so the borrow persists past the call's transient
                // ref-formal pushes.
                if !local_callee {
                    self.record_existential_capture_borrows(callee, args, &expr.span);
                }
            }
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                // `unused_mut`: `ptr.mut(place)` needs the place mutable (it is
                // refused on a plain `let`), so taking it uses the root's
                // `mut`, whether or not the pointer is then written. Without
                // this the lint's fix deleted the `mut` and `karac fix` broke
                // a working program (B-2026-11-14-32).
                if method == "mut" && crate::ownership::is_ptr_place_call(expr) {
                    if let Some(root) = args.first().and_then(|a| Self::root_identifier(&a.value)) {
                        self.mark_mut_let_written(&root);
                        // A place rooted at a `let` without `mut` is not
                        // mutably reachable (design.md §15): a write through
                        // the pointer would change a binding declared
                        // immutable (B-2026-11-16-235).
                        self.report_write_to_immutable_binding(
                            &root,
                            &expr.span,
                            OwnershipErrorKind::PtrMutOfImmutableBinding,
                            format!(
                                "'ptr.mut' requires a mutably reachable place, and `{root}` \
                                 is not"
                            ),
                        );
                    }
                }
                // Step 1 (consume-predicate): receiver mode comes from the
                // resolved method's `self_param`, not from a name heuristic.
                // `bare self` → consume the receiver; `ref self` /
                // `mut ref self` → read. Falls back to read when the method
                // can't be resolved (e.g. typecheck error upstream).
                //
                // For a projection receiver like `c.inner.unwrap()`, walking
                // to the root identifier and consuming *that* is necessary
                // because the parser aliases `MethodCall.span == receiver
                // .span`, so the round-11.2 `expr_types`-driven Copy check
                // on the FieldAccess receiver would see the method's return
                // type instead of the field's type. Going via the root
                // identifier sidesteps the alias entirely.
                // B-2026-10-12-24 — `v[a..b].reverse()`: a range view as the
                // receiver of a `mut ref self` slice method is a `mut Slice[T]`
                // (the typechecker types it so). It is a write to `v`, needing
                // `let mut` like `flip(mut v[a..b])`, and the view lives for
                // this call only, so its borrow is taken inside the call's
                // snapshot rather than outliving the statement.
                let range_view_write = Self::is_range_view(object)
                    && crate::typechecker::SLICE_MUTATING_METHODS.contains(&method.as_str());
                let view_snapshot = range_view_write.then(|| self.snapshot_active_borrow_lens());
                if range_view_write {
                    if let ExprKind::Index { object: base, .. } = &object.kind {
                        self.record_slice_creation(&object.span, base, true);
                    }
                }
                if self.method_call_consumes_receiver(expr) {
                    if let Some(root_name) = Self::root_identifier(object) {
                        self.consume_named_binding(
                            &root_name,
                            &object.span,
                            states,
                            param_types,
                            param_usage,
                        );
                    } else {
                        self.check_expr_consuming(object, states, param_types, param_usage);
                    }
                } else {
                    self.check_expr_reading(object, states, param_types, param_usage);
                }
                // B-2026-07-27-9 — design.md § Variable Binding Rules: "`let`
                // declares an immutable binding. Reassigning the binding or
                // calling a method with `mut ref self` on it is a compile
                // error." `method_self_borrow_kind` resolves the receiver
                // mode for user `impl` methods AND the stdlib table, so
                // `seen.insert(k, v)` on a `let seen = Map.new()` — the exact
                // example in that section — is caught alongside user methods.
                // Unresolved methods yield `None` and are left alone.
                // A `shared` receiver is exempt for the same reason a write
                // through a shared handle is (see `place_writes_through_shared`):
                // reference semantics mean `let` freezes the handle, not the
                // reference-counted object it points at.
                // `unused_mut`: a call the strict check reads as writing its
                // receiver uses the root's `mut`, whatever the table below
                // knows of the method.
                if range_view_write
                    || matches!(self.method_self_borrow_kind(expr), Some(BorrowKind::MutRef))
                    || self
                        .typecheck_result
                        .receiver_write_calls
                        .contains_key(&SpanKey::from_span(&expr.span))
                {
                    if let Some(root) = Self::root_identifier(object) {
                        let whole = matches!(object.kind, ExprKind::Identifier(_));
                        self.mark_mut_let_written_through(&root, whole);
                    }
                }
                // A library method the table above does not list
                // (`VecDeque.push_back`) is read off its baked impl by the
                // strict check, which records the call (B-2026-11-09-101).
                if (range_view_write
                    || matches!(self.method_self_borrow_kind(expr), Some(BorrowKind::MutRef))
                    || self
                        .typecheck_result
                        .receiver_write_calls
                        .get(&SpanKey::from_span(&expr.span))
                        .is_some_and(|known| *known))
                    && !self.receiver_is_shared_handle(object)
                {
                    if let Some(root_name) = Self::root_identifier(object) {
                        if !self.report_write_to_constant(
                            &root_name,
                            &object.span,
                            method,
                            states,
                            param_types,
                        ) {
                            self.report_write_to_immutable_binding(
                                &root_name,
                                &object.span,
                                OwnershipErrorKind::MutateImmutableBinding,
                                format!("cannot call `{}` on `{}`", method, root_name),
                            );
                        }
                    }
                }
                // Slice 1: `.as_slice()` / `.as_slice_mut()` are slice
                // creation site (i). Record the source attribution so
                // Slice 2's conflict detector can match later uses against
                // the original storage binding. No-op when the receiver
                // is a temporary (function call result, etc.). Recorded
                // BEFORE the receiver-side push snapshot so the slice
                // borrow persists past the method call.
                if (method == "as_slice" || method == "as_slice_mut") && args.is_empty() {
                    self.record_slice_creation(&expr.span, object, method == "as_slice_mut");
                }
                // Slice 2 — receiver-side borrow push for instance methods.
                // The push fires the conflict matrix against any existing
                // borrows on the receiver's root, surfacing CrossBorrowConflict
                // when a slice into the receiver is already live (e.g.,
                // `let _s = h.v.as_slice_mut(); h.modify();`). Skipped for
                // `.as_slice` / `.as_slice_mut` (the slice creation push
                // above is the correct representation; a redundant
                // receiver-side ref push would false-positive on the
                // method's own slice result). Snapshot taken AFTER the
                // slice creation push so persistent slice borrows survive
                // the restore at end-of-call. Static methods, bare-self
                // consumes, and unresolved methods (stdlib impls etc.) all
                // return None from `method_self_borrow_kind` and skip.
                let receiver_snapshot = self.snapshot_active_borrow_lens();
                // A range-view receiver's borrow is the `mut Slice[T]` taken
                // above; a second, whole-`v` push would conflict with it.
                // A slice binding's own method acts through the view it
                // already holds (`let s = v.as_slice_mut(); s.len()`), so it
                // takes no second borrow of the source to conflict with.
                let through_view = matches!(&object.kind,
                    ExprKind::Identifier(n) if self.slice_binding_sources.contains_key(n));
                if !matches!(method.as_str(), "as_slice" | "as_slice_mut")
                    && !range_view_write
                    && !through_view
                {
                    if let Some(borrow_kind) = self.method_self_borrow_kind(expr) {
                        if let Some(place) = self.place_expr_root(object) {
                            self.push_active_borrow(borrow_kind, place, expr.span);
                        }
                    }
                }
                // Trigger 3 (container store + subsequent use) was
                // formerly routed by snapshotting Live arg-rooted
                // bindings, walking the args, and retagging any that
                // flipped to `MoveKind::Direct` as `ContainerStore` so
                // a later sequential use landed in RC fallback. Round
                // 12.42 removed the retag — the predicate pipeline's
                // `use_classifier` already tags each owned (no
                // `mut`-marker) arg of a `mut ref self` method call as
                // `ConsumeOrigin::ContainerStore` (round 12.12), and
                // `populate_predicate_outputs` emits the flavor-correct
                // `RcEntry` directly. The call-arg consume walk below
                // is now the only ownership-side action.
                for (i, arg) in args.iter().enumerate() {
                    // A `ref`/`mut ref`/`mut Slice` method param is a borrow
                    // position — read, not consume — even though method calls
                    // never carry a call-site `mut` marker (Part 1½: only
                    // free-fn args mark). Mirrors the `Call` arm's
                    // `arg_is_borrow_position` check; without it a borrowed
                    // struct arg was consumed and RC-promoted (B-2026-06-12-8).
                    if arg.mut_marker
                        || self.method_arg_is_borrow_position(expr, i)
                        || self.is_gpu_dispatch_buffer_borrow(expr, i)
                    {
                        self.check_expr_reading(&arg.value, states, param_types, param_usage);
                    } else {
                        self.check_expr_consuming(&arg.value, states, param_types, param_usage);
                    }
                    // A marked argument is a write, as in the `Call` arms
                    // (design.md §7: the marker does not grant mutability).
                    self.report_mut_marked_arg_write(arg);
                    if arg.mut_marker {
                        self.note_marked_method_non_mut_arg(expr, i, arg);
                    }
                    // An unmarked one at a `mut ref` parameter writes its
                    // place too: it uses a `let mut` (`unused_mut`).
                    if !arg.mut_marker && self.method_arg_is_mut_ref(expr, i) {
                        if let Some(root) = Self::root_identifier(&arg.value) {
                            let whole = matches!(arg.value.kind, ExprKind::Identifier(_));
                            self.mark_mut_let_written_through(&root, whole);
                        }
                        self.note_unmarked_method_mut_arg(expr, i, &arg.value, param_types);
                    }
                }
                // B-2026-10-15-12: a closure
                // literal handed to a method that runs it and keeps nothing
                // (`any`, `position`, `fold`, ..) is gone when the call
                // returns, so its captures stop borrowing there.
                if crate::ownership::method_runs_closure_without_keeping_it(method) {
                    for arg in args {
                        if matches!(arg.value.kind, ExprKind::Closure { .. }) {
                            self.release_closure_capture_borrows(&arg.value.span);
                        }
                    }
                }
                // B-2026-11-14-60: a closure literal handed to a lazy adaptor
                // lives in the iterator the adaptor makes, and that iterator
                // is a temporary when a call that drains it (`collect`,
                // `sum`, `any`, ..) sits on the end of the chain. The
                // closure is gone when that call returns, so its captures
                // stop borrowing there: `(0..n).map(|i| f(p.v)).collect()`
                // leaves `p.v` free for the next statement.
                if crate::ownership::method_drops_iterator_chain(method) {
                    let mut link: &Expr = object;
                    while let ExprKind::MethodCall {
                        object: inner,
                        method: adaptor,
                        args: adaptor_args,
                        ..
                    } = &link.kind
                    {
                        if !crate::ownership::method_is_lazy_adaptor(adaptor) {
                            break;
                        }
                        for arg in adaptor_args {
                            if matches!(arg.value.kind, ExprKind::Closure { .. }) {
                                self.release_closure_capture_borrows(&arg.value.span);
                            }
                        }
                        link = inner;
                    }
                }
                // Slice 2 — drop the receiver-side ref borrow + any call-
                // arg-coerced slice borrows added during the args walk.
                // The `.as_slice` / `.as_slice_mut` slice creation push
                // happens BEFORE the snapshot so it's preserved.
                self.restore_active_borrows_to_snapshot(&receiver_snapshot);
                if let Some(view_snapshot) = view_snapshot {
                    self.restore_active_borrows_to_snapshot(&view_snapshot);
                }
                // B-2026-10-18-5 — `path[..i].to_string()`: a method that
                // copies an owned value out of a range view ends the view's
                // borrow here, wherever the call sits (a `match` arm, an
                // argument), not only as a `let`'s whole right-hand side.
                if !range_view_write
                    && Self::is_range_view(object)
                    && RANGE_VIEW_COPY_OUT_METHODS.contains(&method.as_str())
                    && self
                        .typecheck_result
                        .expr_type(expr)
                        .is_some_and(crate::ownership::type_is_deeply_owned)
                {
                    self.end_copied_out_slice_borrow(&SpanKey::from_span(&object.span));
                }
            }
            ExprKind::FieldAccess { object, .. } => {
                self.check_expr_reading(object, states, param_types, param_usage);
            }
            ExprKind::TupleIndex { object, .. } => {
                self.check_expr_reading(object, states, param_types, param_usage);
            }
            ExprKind::Index { object, index } => {
                self.check_expr_reading(object, states, param_types, param_usage);
                self.check_expr_reading(index, states, param_types, param_usage);
                // Slice 1: range-indexing produces a slice view (site (ii)).
                // The typechecker types `v[a..b]` as `Slice[T]` (immutable
                // — see typechecker.rs:7244-7282); record the source
                // attribution against the index expression's span.
                if matches!(&index.kind, ExprKind::Range { .. }) {
                    self.record_slice_creation(&expr.span, object, false);
                }
            }
            ExprKind::Block(block) | ExprKind::Comptime(block) => {
                self.check_block(block, states, param_types, param_usage);
            }
            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                self.check_expr_reading(condition, states, param_types, param_usage);
                // Clone states for branches — conservative: if moved in either branch,
                // consider moved after the if
                let mut then_states = states.clone();
                self.check_block(then_block, &mut then_states, param_types, param_usage);
                if let Some(ref else_expr) = else_branch {
                    let mut else_states = states.clone();
                    self.check_expr_reading(else_expr, &mut else_states, param_types, param_usage);
                    // Merge: if moved in EITHER branch, it's moved
                    merge_states(states, &then_states, &else_states);
                    // A branch that diverges (`return`, `panic`, `break`)
                    // never reaches the code after the `if`, so definite
                    // assignment takes the other branch alone
                    // (design.md §6 Definite assignment; B-2026-11-05-22).
                    match (
                        self.block_diverges(then_block),
                        self.expr_diverges(else_expr),
                    ) {
                        (true, false) => merge_states(states, &else_states, &else_states),
                        (false, true) => merge_states(states, &then_states, &then_states),
                        _ => {}
                    }
                } else {
                    // Only then branch ran — promote any conditional move
                    // to BranchMerged so the next use lands in RC fallback
                    // rather than firing a use-after-move error.
                    merge_branch_into(states, &then_states);
                }
            }
            ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_branch,
            } => {
                // D5 migration: a binding moves its part out of an owned
                // scrutinee, as `match` below treats it, so a bare parameter
                // matched this way keeps `own`. Legacy reads it.
                let moves = self.d5.is_some()
                    && self.pattern_binds_anything(pattern)
                    && !self.is_borrow_typed_scrutinee(value, param_types);
                // A place scrutinee moves only on the path where the pattern
                // matched and bound (core-semantics.md §4.6; B-2026-10-15-32).
                let on_match = moves && crate::ownership::is_place_projection(value);
                let errors = self.errors.len();
                let before_value = self.snapshot_active_borrow_lens();
                if moves && !on_match {
                    self.check_expr_consuming(value, states, param_types, param_usage);
                } else {
                    self.check_expr_reading(value, states, param_types, param_usage);
                }
                self.end_scrutinee_views_copied_out(value, &before_value);
                self.report_mut_ref_pattern_write(pattern, value);
                let mut then_states = states.clone();
                if on_match && self.errors.len() == errors {
                    self.check_expr_consuming(value, &mut then_states, param_types, param_usage);
                }
                self.define_pattern_states(pattern, &mut then_states);
                self.check_block(then_block, &mut then_states, param_types, param_usage);
                self.reject_shared_enum_drop_payload_move(
                    value,
                    pattern,
                    &then_states,
                    then_block.final_expr.as_deref().map(Self::value_tail),
                );
                if let Some(ref else_expr) = else_branch {
                    let mut else_states = states.clone();
                    self.check_expr_reading(else_expr, &mut else_states, param_types, param_usage);
                    merge_states(states, &then_states, &else_states);
                } else {
                    merge_branch_into(states, &then_states);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                // Step 4 (consume-predicate): classify the scrutinee as
                // consume iff *any* arm pattern binds at least one name
                // by-move. All Kāra pattern bindings are by-move, so a
                // pattern that binds anything pulls part of the scrutinee
                // out. Wildcard / literal / range / pure unit-variant
                // arms read only. `pattern_binds_anything` filters unit
                // variants like `None` (parsed as `Binding("None")`) so
                // an all-`Some(_) | None`-style match doesn't false-
                // positive consume.
                //
                // Match-ergonomics exception (design.md § Match Arm
                // Binding Modes): when the scrutinee's type is
                // `ref T` / `mut ref T`, bindings borrow rather than
                // move, so the scrutinee is always read — never
                // consumed — regardless of what the arms bind. The
                // typechecker has already wrapped each arm binding's
                // type in the corresponding borrow form (see
                // `ScrutineeMode::wrap_binding_ty` in
                // `typechecker.rs`); we mirror that decision here so
                // the scrutinee's source binding (typically a `ref T`
                // parameter) doesn't get falsely marked `Moved`.
                let scrut_is_borrow = self.is_borrow_typed_scrutinee(scrutinee, param_types);
                let any_arm_binds = arms
                    .iter()
                    .any(|arm| self.pattern_binds_anything(&arm.pattern));
                // A place scrutinee moves only in the arms whose pattern
                // binds a part of it (core-semantics.md §4.6;
                // B-2026-10-15-32).
                let per_arm = self.d5.is_some()
                    && any_arm_binds
                    && !scrut_is_borrow
                    && crate::ownership::is_place_projection(scrutinee);
                let errors = self.errors.len();
                let before_scrutinee = self.snapshot_active_borrow_lens();
                if any_arm_binds && !scrut_is_borrow && !per_arm {
                    self.check_expr_consuming(scrutinee, states, param_types, param_usage);
                } else {
                    self.check_expr_reading(scrutinee, states, param_types, param_usage);
                }
                self.end_scrutinee_views_copied_out(scrutinee, &before_scrutinee);
                let per_arm = per_arm && self.errors.len() == errors;
                let mut all_arm_states: Vec<HashMap<String, ValueState>> = Vec::new();
                for arm in arms {
                    self.report_mut_ref_pattern_write(&arm.pattern, scrutinee);
                    let mut arm_states = states.clone();
                    if per_arm && self.pattern_binds_anything(&arm.pattern) {
                        self.check_expr_consuming(
                            scrutinee,
                            &mut arm_states,
                            param_types,
                            param_usage,
                        );
                    }
                    self.define_pattern_states(&arm.pattern, &mut arm_states);
                    if let Some(guard) = &arm.guard {
                        self.check_expr_reading(guard, &mut arm_states, param_types, param_usage);
                    }
                    // D5 migration: an arm's value is the match's, which
                    // this walk consumes (`true => a` returns `a`), as an
                    // `if` branch's block tail is. Legacy reads it.
                    if self.d5.is_some() {
                        self.check_expr_consuming(
                            &arm.body,
                            &mut arm_states,
                            param_types,
                            param_usage,
                        );
                    } else {
                        self.check_expr_reading(
                            &arm.body,
                            &mut arm_states,
                            param_types,
                            param_usage,
                        );
                    }
                    self.reject_shared_enum_drop_payload_move(
                        scrutinee,
                        &arm.pattern,
                        &arm_states,
                        Some(Self::value_tail(&arm.body)),
                    );
                    all_arm_states.push(arm_states);
                }
                // Merge all arm states — moved in any arm → BranchMerged.
                for arm_states in &all_arm_states {
                    merge_branch_into(states, arm_states);
                }
                // DA promotion across an exhaustive match: if every arm
                // initialized a previously-Uninit binding, the join is
                // initialized. Match exhaustiveness is enforced by the
                // typechecker, so all reachable arms run at least one path.
                let to_check: Vec<String> = states
                    .iter()
                    .filter(|(_, s)| matches!(s, ValueState::Uninit { .. }))
                    .map(|(n, _)| n.clone())
                    .collect();
                for name in to_check {
                    if all_arm_states.is_empty() {
                        break;
                    }
                    let mut merged: Option<ValueState> = None;
                    let mut all_init = true;
                    // An arm that diverges never reaches the code after the
                    // match, so it does not have to assign (B-2026-11-05-22);
                    // when every arm diverges nothing after it runs at all.
                    let live: Vec<&HashMap<String, ValueState>> = all_arm_states
                        .iter()
                        .zip(arms.iter())
                        .filter(|(_, arm)| !self.expr_diverges(&arm.body))
                        .map(|(st, _)| st)
                        .collect();
                    if live.is_empty() {
                        continue;
                    }
                    for arm_states in live {
                        match arm_states.get(&name) {
                            Some(v @ ValueState::Live) | Some(v @ ValueState::InitOnce { .. }) => {
                                merged = Some(match (&merged, v) {
                                    (Some(ValueState::Live), _) | (_, ValueState::Live) => {
                                        ValueState::Live
                                    }
                                    _ => v.clone(),
                                });
                            }
                            _ => {
                                all_init = false;
                                break;
                            }
                        }
                    }
                    if all_init {
                        if let Some(state) = merged {
                            states.insert(name, state);
                        }
                    }
                }
            }
            ExprKind::While {
                label,
                condition,
                body,
                ..
            } => {
                self.check_expr_reading(condition, states, param_types, param_usage);
                let pre_uninit = snapshot_uninit(states);
                // Non-collecting frame: a zero-iteration entry is always
                // possible, so the blanket restore below stays — the frame
                // exists only so an unlabeled `break` inside resolves HERE
                // rather than to an enclosing bare `loop`
                // (B-2026-08-17-17).
                self.loop_da_stack
                    .push(LoopDaFrame::non_collecting(label.clone()));
                self.check_block(body, states, param_types, param_usage);
                self.loop_da_stack.pop();
                restore_uninit_after_loop(pre_uninit, states);
            }
            ExprKind::WhileLet {
                label,
                value,
                pattern,
                body,
                ..
            } => {
                self.check_expr_reading(value, states, param_types, param_usage);
                self.report_mut_ref_pattern_write(pattern, value);
                let pre_uninit = snapshot_uninit(states);
                self.define_pattern_states(pattern, states);
                self.loop_da_stack
                    .push(LoopDaFrame::non_collecting(label.clone()));
                self.check_block(body, states, param_types, param_usage);
                self.loop_da_stack.pop();
                self.reject_shared_enum_drop_payload_move(value, pattern, states, None);
                restore_uninit_after_loop(pre_uninit, states);
            }
            ExprKind::For {
                label,
                pattern,
                iterable,
                body,
                ..
            } => {
                let before_iterable = self.snapshot_active_borrow_lens();
                if self
                    .typecheck_result
                    .core_consuming_for_iterables
                    .contains(&SpanKey::from_span(&iterable.span))
                {
                    self.check_expr_consuming(iterable, states, param_types, param_usage);
                } else {
                    self.check_expr_reading(iterable, states, param_types, param_usage);
                }
                // B-2026-10-18-14 — a range view in the header
                // (`for x in v[1..].iter()`) is borrowed for the loop and
                // released when it ends; the body still sees it.
                let header_views: Vec<SpanKey> = self
                    .active_borrows
                    .iter()
                    .flat_map(|(root, bs)| {
                        let from = before_iterable.get(root).copied().unwrap_or(0);
                        bs.iter().skip(from)
                    })
                    .filter(|b| b.kind.is_slice())
                    .map(|b| SpanKey::from_span(&b.span))
                    .collect();
                let pre_uninit = snapshot_uninit(states);
                self.define_pattern_states(pattern, states);
                self.loop_da_stack
                    .push(LoopDaFrame::non_collecting(label.clone()));
                self.check_block(body, states, param_types, param_usage);
                self.loop_da_stack.pop();
                restore_uninit_after_loop(pre_uninit, states);
                for key in &header_views {
                    self.end_copied_out_slice_borrow(key);
                }
            }
            ExprKind::Loop { label, body, .. } => {
                // B-2026-08-17-17 — a bare `loop` runs its body at least
                // once, and its post-loop code is reachable only through
                // `break`s that target it. So instead of the blanket
                // zero-iteration restore, collect the break-site states
                // and let `apply_loop_break_dominance` decide definite
                // assignment per binding.
                let pre_uninit = snapshot_uninit(states);
                self.loop_da_stack.push(LoopDaFrame {
                    label: label.clone(),
                    is_loop: true,
                    collects: true,
                    pre_uninit_keys: pre_uninit.keys().cloned().collect(),
                    break_snapshots: Vec::new(),
                });
                self.check_block(body, states, param_types, param_usage);
                let frame = self
                    .loop_da_stack
                    .pop()
                    .expect("loop frame pushed above is still on the stack");
                apply_loop_break_dominance(frame, pre_uninit, states);
            }
            ExprKind::LabeledBlock { body, .. } => {
                self.check_block(body, states, param_types, param_usage);
            }
            ExprKind::Unsafe(body)
            | ExprKind::Try(body)
            | ExprKind::Seq(body)
            | ExprKind::Par(body) => {
                self.check_block(body, states, param_types, param_usage);
            }
            ExprKind::Lock { body, .. } => {
                self.check_block(body, states, param_types, param_usage);
            }
            ExprKind::Closure {
                params: closure_params,
                body,
                capture_mode,
                prefix_span,
            } => {
                // Snapshot live bindings so we can identify which captures
                // the body consumed and retag them as ClosureCapture moves.
                // This is what routes "consume inside closure body + outer
                // use" to RC trigger 2 instead of a use-after-move error.
                // Only names the body references can be captures;
                // cloning every live binding per closure is quadratic
                // (B-2026-12-04-75).
                let mut pre_live: Vec<String> = self
                    .classify_capture_body_uses(body, &[])
                    .keys()
                    .filter(|n| matches!(states.get(*n), Some(ValueState::Live)))
                    .cloned()
                    .collect();
                if let Some(consumes) = self.current_classification.as_ref().and_then(|c| {
                    c.closure_capture_consumes
                        .get(&SpanKey::from_span(&expr.span))
                }) {
                    for n in consumes.keys() {
                        if matches!(states.get(n), Some(ValueState::Live)) && !pre_live.contains(n)
                        {
                            pre_live.push(n.clone());
                        }
                    }
                }

                // Round 12.23 — Closure ownership Step 1: bind closure
                // parameters into `states` / `param_usage` for the
                // duration of the body walk so the same use-predicate
                // scan that infers fn-param modes classifies closure
                // params too. Snapshot any pre-existing entries with
                // the same name so shadowing of an outer binding is
                // reversible at the end of the walk. Build a fresh
                // `param_types` map for the body walk so the
                // copy-vs-non-copy gate at `check_expr_consuming` reads
                // the closure-local parameter type, not a shadowed
                // outer-scope type.
                let closure_param_names: Vec<String> = closure_params
                    .iter()
                    .flat_map(|cp| cp.pattern.binding_names())
                    .collect();
                let mut prev_states: Vec<(String, Option<ValueState>)> = Vec::new();
                let mut prev_usage: Vec<(String, Option<ParamUsage>)> = Vec::new();
                for name in &closure_param_names {
                    prev_states.push((name.clone(), states.remove(name)));
                    prev_usage.push((name.clone(), param_usage.remove(name)));
                    states.insert(name.clone(), ValueState::Live);
                    param_usage.insert(name.clone(), ParamUsage::Unused);
                }
                let mut closure_param_types: HashMap<String, Type> = param_types.clone();
                let closure_fn_type = self.typecheck_result.expr_type(expr).cloned();
                let inferred_param_types: Vec<Option<Type>> = match &closure_fn_type {
                    Some(Type::Function { params, .. })
                    | Some(Type::OnceFunction { params, .. }) => {
                        params.iter().cloned().map(Some).collect()
                    }
                    _ => vec![None; closure_params.len()],
                };
                for (i, cp) in closure_params.iter().enumerate() {
                    let ty = if let Some(annot) = &cp.ty {
                        self.lower_type_for_ownership(annot)
                    } else if let Some(Some(t)) = inferred_param_types.get(i) {
                        t.clone()
                    } else {
                        Type::Error
                    };
                    for name in cp.pattern.binding_names() {
                        closure_param_types.insert(name, ty.clone());
                    }
                }

                // D5 migration: the body's value is the closure's result, so
                // `|| w` takes `w` (legacy reads it).
                if self.d5.is_some() {
                    self.check_expr_consuming(body, states, &closure_param_types, param_usage);
                } else {
                    self.check_expr_reading(body, states, &closure_param_types, param_usage);
                }

                // Harvest closure-param mode classifications. Each
                // `param_usage` entry was zeroed before the walk, so
                // its post-walk state reflects only the closure body's
                // contribution. Map to `OwnershipMode` with the same
                // rule used for fn-param inference at `check_function`.
                let mut closure_modes: Vec<(String, OwnershipMode)> = Vec::new();
                for cp in closure_params {
                    for name in cp.pattern.binding_names() {
                        let usage = param_usage
                            .get(&name)
                            .cloned()
                            .unwrap_or(ParamUsage::Unused);
                        let mode = match usage {
                            ParamUsage::Unused | ParamUsage::Read => OwnershipMode::Ref,
                            ParamUsage::Mutated => OwnershipMode::MutRef,
                            ParamUsage::Consumed => OwnershipMode::Own,
                        };
                        closure_modes.push((name, mode));
                    }
                }
                let closure_key = SpanKey::from_span(&expr.span);
                self.closure_param_modes.insert(closure_key, closure_modes);
                // Round 12.25: record the enclosing function so
                // `karac query ownership <fn>` can filter to
                // closures created inside that function. Also stash
                // the full span so consumers can render line/column.
                self.closure_function
                    .insert(closure_key, self.current_function.clone());
                self.closure_spans.insert(closure_key, expr.span);

                // Restore the outer scope: drop closure-param entries
                // that didn't pre-exist and reinstate any shadowed
                // outer bindings.
                for (name, prev) in prev_states {
                    match prev {
                        Some(s) => {
                            states.insert(name, s);
                        }
                        None => {
                            states.remove(&name);
                        }
                    }
                }
                for (name, prev) in prev_usage {
                    match prev {
                        Some(u) => {
                            param_usage.insert(name, u);
                        }
                        None => {
                            param_usage.remove(&name);
                        }
                    }
                }

                // Round 12.24 — Closure ownership Step 2: identify
                // captures. A capture is an outer-scope binding that
                // the closure body references. Names lexically
                // shadowed by the closure's own parameter list are
                // excluded — body references to those names are to
                // the closure-local, not the outer binding. Detection
                // runs after the outer-scope restore so `states[N]`
                // for non-shadowed names reflects the body walk's
                // effect (consumed → `Moved`) for legacy fallback
                // purposes; shadowed names' outer-scope state was
                // restored to its pre-walk value, which is what we
                // want (body did not consume the outer binding, the
                // closure-local has gone out of scope). Read/mutate
                // signals come from `classify_capture_body_uses`'s AST
                // walk. Consume signals — phase-7-codegen.md line 45
                // — come from the use-classifier's
                // `closure_capture_consumes` map keyed on the closure
                // expression's `SpanKey`. The map already filters out
                // closure-param shadowing (the classifier sees the
                // outer scope; closure params don't appear in
                // `pre_live`) but we re-filter via `closure_param_set`
                // below for defense in depth.
                let captures_usage = self.classify_capture_body_uses(body, &pre_live);
                let closure_param_set: HashSet<String> =
                    closure_param_names.iter().cloned().collect();
                let closure_key = SpanKey::from_span(&expr.span);
                // Snapshot the classifier's per-closure consume map for
                // this expression. Cloning sidesteps the borrow of
                // `self.current_classification` so the surrounding K2
                // emission + `push_closure_capture_borrows` mutations
                // remain unrestricted. The map is small (one entry per
                // captured name) so the clone is negligible.
                let captured_consumes: HashMap<String, Span> = self
                    .current_classification
                    .as_ref()
                    .and_then(|c| c.closure_capture_consumes.get(&closure_key))
                    .cloned()
                    .unwrap_or_default();
                let mut captures: Vec<(String, OwnershipMode)> = Vec::new();
                let pre_live_set: HashSet<&str> = pre_live.iter().map(String::as_str).collect();
                let capture_names: Vec<String> = captures_usage
                    .keys()
                    .chain(captured_consumes.keys())
                    .filter(|n| pre_live_set.contains(n.as_str()))
                    .cloned()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                for name in &capture_names {
                    if closure_param_set.contains(name) {
                        continue;
                    }
                    let consumed = captured_consumes.contains_key(name);
                    let body_usage = captures_usage.get(name).copied().unwrap_or_default();
                    if !body_usage.referenced && !consumed {
                        continue;
                    }
                    let mode = if consumed {
                        OwnershipMode::Own
                    } else if body_usage.mutated {
                        OwnershipMode::MutRef
                    } else {
                        OwnershipMode::Ref
                    };
                    captures.push((name.clone(), mode));
                }
                captures.sort_by(|a, b| a.0.cmp(&b.0));
                // Rule 2½ prefix pinning applies to the per-NAME capture
                // map too, not just the per-path map below — the closure-
                // escape check (`check_closure_ref_capture_escapes`) reads
                // THIS map, so without the pin an `own |x| x + k` closure
                // still registered `k` as `Ref` and E0508 fired on the
                // design-blessed clean-escape spelling (design.md Rule 2
                // sub-case (i): own captures move into the closure; the
                // escape is clean). B-2026-07-02-20.
                if let Some(declared) = capture_mode {
                    let pinned = match declared {
                        CaptureMode::Own => OwnershipMode::Own,
                        CaptureMode::Ref => OwnershipMode::Ref,
                        CaptureMode::MutRef => OwnershipMode::MutRef,
                    };
                    for (_, m) in captures.iter_mut() {
                        *m = pinned.clone();
                    }
                }
                self.closure_captures
                    .insert(SpanKey::from_span(&expr.span), captures);

                // Disjoint capture slice 1 (line 353 phase-5
                // checklist) — record the set of distinct capture
                // paths the body touches against each pre-live root.
                // Shares `pre_live` with the per-name walker above and
                // applies the closure-param shadow filter identically.
                // Slice 2 (below) consumes this set to infer per-path
                // modes; slice 3 will pass the mode-tagged set to the
                // borrow checker so outer-scope sibling-path access
                // is permitted.
                let path_pre_live: Vec<String> = capture_names
                    .iter()
                    .filter(|name| !closure_param_set.contains(*name))
                    .cloned()
                    .collect();
                let (capture_paths, whole_root_reasons) =
                    self.classify_capture_body_paths(body, &path_pre_live);

                // Disjoint capture slice 2 — per-path mode inference.
                // Run the use-predicate scan from Rule 2 against each
                // recorded path independently: a path overlapping any
                // mutation event in the body is `MutRef`; an empty-
                // projection path whose root was consumed whole is
                // `Own` (only whole-root consume promotes to Own here
                // — sub-place consumes either re-route through the
                // typechecker or surface via the mutation walker's
                // assign-target arm); everything else is `Ref`. The
                // disjointness check is the existing place-expression
                // algebra (root + projection prefix overlap), per
                // spec: "no new logic". Slice 3 will consume the
                // mode-tagged set in the borrow checker.
                let path_mutations = self.classify_capture_path_mutations(body, &capture_paths);
                let mut path_modes: Vec<(CapturePath, OwnershipMode)> =
                    Vec::with_capacity(capture_paths.len());
                // v2 core §9.3: an escaping closure captures every place by
                // move, a `Copy` one as a copy, so it holds no borrow of the
                // binding (B-2026-11-19-97); its moves are the use
                // classifier's consumes.
                let escaping = crate::ownership::core_rules()
                    && self
                        .typecheck_result
                        .core_escaping_closures
                        .contains(&SpanKey::from_span(&expr.span));
                for path in &capture_paths {
                    // Phase-7-codegen.md line 45 — root-consume signal
                    // routes through the classifier's per-closure
                    // consume map for parity with the per-name mode
                    // path above.
                    let root_consumed = captured_consumes.contains_key(&path.root);
                    let mode = if escaping || (path.projection.is_empty() && root_consumed) {
                        OwnershipMode::Own
                    } else if path_mutations.contains(path) {
                        OwnershipMode::MutRef
                    } else {
                        OwnershipMode::Ref
                    };
                    path_modes.push((path.clone(), mode));
                }
                self.closure_capture_paths
                    .insert(SpanKey::from_span(&expr.span), capture_paths);
                if !whole_root_reasons.is_empty() {
                    self.whole_root_capture_reasons
                        .insert(SpanKey::from_span(&expr.span), whole_root_reasons);
                }

                // Disjoint capture slice 5 — Rule 2½ prefix interaction.
                // When the closure carries an explicit `own` / `ref` /
                // `mut ref` prefix, every enumerated capture path is
                // pinned to the declared mode regardless of the body-
                // usage inference above. Spec: design.md § Rule 2¼
                // Interaction with Rule 2½ — "Disjoint-path detection
                // still runs first to enumerate the paths; the prefix
                // then pins the mode of each path to the declared one."
                // Applied before slice 3 so the borrow checker sees the
                // pinned modes (a `ref` prefix downgrades a body-mutated
                // path to `Ref`, surfacing as the read-only borrow flavor
                // in `ClosureCaptureBorrowConflict`; body-vs-prefix
                // conflicts still surface via the existing K2 consume
                // error at the closure expression site).
                if let Some(declared) = capture_mode {
                    let pinned = match declared {
                        CaptureMode::Own => OwnershipMode::Own,
                        CaptureMode::Ref => OwnershipMode::Ref,
                        CaptureMode::MutRef => OwnershipMode::MutRef,
                    };
                    for (_, m) in path_modes.iter_mut() {
                        *m = pinned.clone();
                    }
                }

                // Disjoint capture slice 3 — register a closure-induced
                // borrow per `Ref` / `MutRef` capture path so a later
                // consume of an overlapping place under the same root
                // fires `ClosureCaptureBorrowConflict`. `Own` paths are
                // skipped (the consume machinery already routes them
                // via the `Moved` state). The borrow is scope-stamped
                // with the current scope depth so the standard borrow
                // drain at block exit retires it when the holding
                // scope ends — matches the slice-borrow scope model.
                self.push_closure_capture_borrows(&expr.span, &path_modes);
                self.closure_capture_path_modes
                    .insert(SpanKey::from_span(&expr.span), path_modes);

                // K2 conflict-table row "mut ref + reads only" (Rule 2½):
                // if the closure declared `mut ref` but the body never
                // mutates a referenced capture, emit a Tier 2 perf note.
                // Done before the consume-pass below so a body that *also*
                // consumes a different capture (which fires the K2 error
                // path) still emits the unused-mut note for any read-only
                // siblings.
                // v2 core (§9.6) removes the prefix itself, and its error's
                // fix deletes it; a rewrite to `ref` would fight that edit.
                if matches!(capture_mode, Some(CaptureMode::MutRef)) && !super::core_rules() {
                    let usage = self.classify_capture_body_uses(body, &pre_live);
                    for name in &pre_live {
                        let u = match usage.get(name) {
                            Some(u) => u,
                            None => continue,
                        };
                        if u.referenced && !u.mutated {
                            // The parser stored the prefix span on the
                            // Closure expression — when present, attach a
                            // machine-applicable rewrite that swaps `mut ref`
                            // for `ref` over exactly those tokens. Multiple
                            // unused-mut captures on the same closure
                            // produce one note per capture, each carrying
                            // the same edit (the dispatcher in `cmd_fix`
                            // dedupes overlapping edits before applying).
                            let replacement = prefix_span.as_ref().map(|sp| {
                                Box::new(crate::resolver::TextEdit {
                                    offset: sp.offset,
                                    length: sp.length,
                                    replacement: "ref".to_string(),
                                })
                            });
                            self.notes.push(OwnershipError {
                                message: format!(
                                    "capture `{name}` declared `mut ref` but never mutated — consider `ref`",
                                ),
                                span: expr.span,
                                kind: OwnershipErrorKind::UnusedMutCaptureNote,
                                suggestion: Some(
                                    "change the closure prefix from `mut ref` to `ref`"
                                        .to_string(),
                                ),
                                replacement,
                                consume_span: None,
                            });
                        }
                    }
                }
                for name in capture_names {
                    // Phase-7-codegen.md line 45 — closure-param
                    // shadowing filter. The classifier walks the body
                    // and tags Consume identifier-leaves by name; if
                    // an outer binding `N` is shadowed by a closure
                    // param of the same name, the classifier's
                    // capture-consume entry actually refers to the
                    // closure-local, not the outer binding. The
                    // legacy state machine handled this implicitly
                    // via the post-walk outer-scope restore (states
                    // come back to Live); we filter explicitly.
                    if closure_param_set.contains(&name) {
                        continue;
                    }
                    if let Some(at) = captured_consumes.get(&name) {
                        // A consume that happened inside the closure body
                        // is a closure-capture-by-move from the outer
                        // function's perspective. Round 12.42 removed
                        // the post-K2 retag (formerly Direct / ContainerStore
                        // → ClosureCapture) — RC trigger 2 routing now
                        // lives entirely in the predicate pipeline:
                        // `use_classifier` tags capture-position
                        // identifier-leaves with
                        // `ConsumeOrigin::ClosureCapture` (round 12.14)
                        // and `populate_predicate_outputs` emits the
                        // flavor-correct `RcEntry`. The K2 enforcement
                        // below fires the explicit-ref / mut-ref-mode
                        // diagnostic, which is the only ownership-side
                        // action remaining for this pre-live walk.
                        // Phase-7-codegen.md line 45 — `at` now comes
                        // from the classifier's `closure_capture_consumes`
                        // map instead of `ValueState::Moved { at }`.
                        let at = *at;
                        // K2 enforcement (design.md § Closure Behavior,
                        // Rule 2½): an explicit `ref` / `mut ref` prefix
                        // forbids consume of any captured name. Fire the
                        // error at the closure expression, naming the
                        // capture and the consume site. `own` declares
                        // consume, so a consuming body is consistent.
                        if let Some(declared @ (CaptureMode::Ref | CaptureMode::MutRef)) =
                            capture_mode
                        {
                            let declared_str = match declared {
                                CaptureMode::Ref => "ref",
                                CaptureMode::MutRef => "mut ref",
                                CaptureMode::Own => unreachable!(),
                            };
                            let fix = match declared {
                                CaptureMode::Ref => {
                                    "drop the `ref` prefix (use `own` or bare) or remove the consume"
                                }
                                CaptureMode::MutRef => {
                                    "drop the `mut ref` prefix and use `own`"
                                }
                                CaptureMode::Own => unreachable!(),
                            };
                            self.errors.push(OwnershipError {
                                message: format!(
                                    "capture `{name}` declared `{declared_str}` but consumed in closure body at {}:{} — {fix}",
                                    at.line, at.column,
                                ),
                                span: expr.span,
                                kind: OwnershipErrorKind::CaptureModeViolation,
                                suggestion: Some(fix.to_string()),
                                replacement: None,
                                consume_span: None,
                            });
                        }
                    }
                }
            }
            ExprKind::Return(Some(inner)) => {
                self.check_expr_consuming(inner, states, param_types, param_usage);
            }
            ExprKind::Break { label, value } => {
                if let Some(inner) = value {
                    self.check_expr_reading(inner, states, param_types, param_usage);
                }
                // B-2026-08-17-17 — record the break-site states into the
                // frame this break targets, feeding post-`loop`
                // break-dominance definite assignment.
                self.record_break_for_loop_da(label.as_deref(), states);
            }
            ExprKind::Question(inner) | ExprKind::OptionalChain { object: inner, .. } => {
                self.check_expr_reading(inner, states, param_types, param_usage);
            }
            ExprKind::NilCoalesce { left, right } => {
                self.check_expr_reading(left, states, param_types, param_usage);
                self.check_expr_reading(right, states, param_types, param_usage);
            }
            ExprKind::Tuple(exprs) => {
                for e in exprs {
                    self.check_expr_consuming(e, states, param_types, param_usage);
                }
            }
            ExprKind::StructLiteral { fields, spread, .. } => {
                for field in fields {
                    self.check_expr_consuming(&field.value, states, param_types, param_usage);
                }
                if let Some(ref s) = spread {
                    self.check_expr_consuming(s, states, param_types, param_usage);
                }
            }
            ExprKind::Cast { expr: inner, .. } => {
                self.check_expr_reading(inner, states, param_types, param_usage);
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.check_expr_reading(s, states, param_types, param_usage);
                }
                if let Some(e) = end {
                    self.check_expr_reading(e, states, param_types, param_usage);
                }
            }
            // D5 migration: a literal's elements move into it (`[x]`), as a
            // tuple's and a struct literal's do. Legacy reads them.
            ExprKind::ArrayLiteral(elements) => {
                for elem in elements {
                    if self.d5.is_some() {
                        self.check_expr_consuming(elem, states, param_types, param_usage);
                    } else {
                        self.check_expr_reading(elem, states, param_types, param_usage);
                    }
                }
            }
            ExprKind::RepeatLiteral { value, count, .. } => {
                if self.d5.is_some() {
                    self.check_expr_consuming(value, states, param_types, param_usage);
                } else {
                    self.check_expr_reading(value, states, param_types, param_usage);
                }
                self.check_expr_reading(count, states, param_types, param_usage);
            }
            ExprKind::PrefixCollectionLiteral { items, .. } => {
                for elem in items {
                    if self.d5.is_some() {
                        self.check_expr_consuming(elem, states, param_types, param_usage);
                    } else {
                        self.check_expr_reading(elem, states, param_types, param_usage);
                    }
                }
            }
            ExprKind::MapLiteral { entries, .. } => {
                for (key, val) in entries {
                    if self.d5.is_some() {
                        self.check_expr_consuming(key, states, param_types, param_usage);
                        self.check_expr_consuming(val, states, param_types, param_usage);
                    } else {
                        self.check_expr_reading(key, states, param_types, param_usage);
                        self.check_expr_reading(val, states, param_types, param_usage);
                    }
                }
            }
            ExprKind::Providers { bindings, body } => {
                for b in bindings {
                    self.check_expr_reading(&b.value, states, param_types, param_usage);
                }
                self.check_block(body, states, param_types, param_usage);
            }
            // B-2026-08-17-13 — an f-string's interpolation holes are READS
            // and must flow through the state machine like any other
            // expression position. This arm sat in the leaf-literal group
            // below since the walk was written, which made `println(f"{x}")`
            // the one read position definite-assignment never saw: every
            // "reads an uninitialized binding" probe routed through an
            // f-string reported ACCEPT while the same read written bare was
            // correctly rejected — the whole of the row's apparent
            // "DA is unenforced" was this arm. (Third occurrence of the
            // unvisited-position class after B-2026-08-16-12 / B-2026-08-17-2,
            // and the first where the masked diagnostic is a soundness one.)
            ExprKind::InterpolatedStringLit(parts) => {
                for part in parts {
                    if let ParsedInterpolationPart::Expr(inner, _) = part {
                        self.check_expr_reading(inner, states, param_types, param_usage);
                        // B-2026-12-05-3 — formatting a range view copies
                        // its contents into the new `String`, so the view's
                        // borrow ends with the hole, as it does at a
                        // copy-out method call (B-2026-10-18-5). A view of
                        // a view ends each step's borrow.
                        let mut view = inner;
                        while Self::is_range_view(view) {
                            self.end_copied_out_slice_borrow(&SpanKey::from_span(&view.span));
                            let ExprKind::Index { object, .. } = &view.kind else {
                                break;
                            };
                            view = object;
                        }
                    }
                }
            }
            ExprKind::Path { .. }
            | ExprKind::SelfType
            | ExprKind::Integer(_, _)
            | ExprKind::Float(_, _)
            | ExprKind::CharLit(_)
            | ExprKind::ByteLit(_)
            | ExprKind::ByteStringLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CStringLit { .. }
            | ExprKind::Bool(_)
            | ExprKind::Continue { .. }
            | ExprKind::Return(None)
            | ExprKind::PipePlaceholder
            | ExprKind::OffsetOf { .. }
            | ExprKind::Error => {}
        }
    }
}

impl super::OwnershipChecker<'_> {
    /// Whether control never leaves `e` normally: a `return`, `break` or
    /// `continue`, a call typed `Never` (`panic`, `unreachable`), or a block,
    /// `if` or `match` all of whose ways out are those (B-2026-11-05-22).
    pub(crate) fn expr_diverges(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Return(_) | ExprKind::Break { .. } | ExprKind::Continue { .. } => true,
            ExprKind::Block(b) => self.block_diverges(b),
            ExprKind::If {
                then_block,
                else_branch: Some(else_expr),
                ..
            } => self.block_diverges(then_block) && self.expr_diverges(else_expr),
            ExprKind::Match { arms, .. } => {
                !arms.is_empty() && arms.iter().all(|a| self.expr_diverges(&a.body))
            }
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => matches!(
                self.typecheck_result.expr_type(e),
                Some(crate::typechecker::Type::Never)
            ),
            _ => false,
        }
    }

    /// Whether a block diverges: one of its statements, or its tail, does.
    pub(crate) fn block_diverges(&self, b: &Block) -> bool {
        b.stmts.iter().any(|st| match &st.kind {
            StmtKind::Expr(e) => self.expr_diverges(e),
            _ => false,
        }) || b
            .final_expr
            .as_deref()
            .is_some_and(|e| self.expr_diverges(e))
    }
}
