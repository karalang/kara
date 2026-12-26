//! Call-site effect subtyping check (Phase D).
//!
//! Verifies that every Fn-typed argument's actual effect set is a
//! subset of the callee's declared `with [effects...]` constraint
//! on that parameter slot. Drives E0404 / E0410 diagnostics with
//! a structured subtype-trace.
//!
//! Houses `check_call_site_subtyping` (the driver) and the
//! three-way body walker (`check_subtyping_in_block`,
//! `check_subtyping_in_stmt`, `check_subtyping_in_expr`)
//! plus the per-call-args check (`check_call_args_subtyping`).
//!
//! Lives in a sibling `impl<'a> super::EffectChecker<'a>` block.

use std::collections::HashSet;

use crate::ast::*;
use crate::intern::Symbol;
use crate::resolver::SpanKey;
use crate::token::Span;

use super::effect_vars::effect_text;

mod spelled_fit;
use super::{
    declared_admits, format_monomorphized_signature, Effect, EffectError, EffectErrorKind,
    EffectSubtypeTrace,
};

/// The `subject` string for a binding's diagnostic. Shared so the `let`,
/// `let else` and assignment positions all name the binding the same way.
fn binding_subject(pattern: &Pattern) -> String {
    match &pattern.kind {
        PatternKind::Binding(name) => format!("binding `{name}`"),
        _ => "binding".to_string(),
    }
}

/// What indexing a container yields, when the container's head is one whose
/// index semantics are known.
///
/// The list is short and closed on purpose. For a sequence the element is
/// generic argument 0; for a `Map` it is argument 1, because `m[k]` yields the
/// VALUE while argument 0 is the key. An unknown head returns `None` rather
/// than guessing argument 0 — a user type with its own `Index` impl can yield
/// anything at all, and inventing an element type is how a false positive gets
/// in. Same discipline as [`stdlib_stored_arg_slots`], and the same reason.
fn indexed_element_type(ty: &TypeExpr) -> Option<TypeExpr> {
    match &ty.kind {
        // `Array[T, N]` keeps its element in a field, not a generic argument.
        TypeKind::Array { element, .. } => Some((**element).clone()),
        TypeKind::MutSlice(element) => Some((**element).clone()),
        TypeKind::Path(p) => {
            let args = p.generic_args.as_ref()?;
            let idx = match p.segments.last()?.as_str() {
                "Vec" | "VecDeque" | "Slice" => 0,
                "Map" | "SortedMap" => 1,
                _ => return None,
            };
            match args.get(idx)? {
                GenericArg::Type(t) => Some(t.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Strip the borrow/immutability wrappers off a RECEIVER's declared type.
///
/// `mut ref Vec[Fn(i64) -> i64]` names the same element slot as
/// `Vec[Fn(i64) -> i64]` — the borrow says how the receiver is held, not what
/// it contains — and a parameter is the common way to meet the wrapped form.
/// Only receiver resolution peels: a `let f: ref Fn(..)` annotation is still
/// compared exactly as written, because there the wrapper is part of the thing
/// being declared rather than part of how a container is reached.
fn peel_borrow(ty: TypeExpr) -> TypeExpr {
    match ty.kind {
        TypeKind::Ref(inner) | TypeKind::MutRef(inner) | TypeKind::Frozen(inner) => {
            peel_borrow(*inner)
        }
        _ => ty,
    }
}

/// The receiver written as a place: `b`, `self`, `self.items`. `None` for
/// every shape [`super::EffectChecker::receiver_declared_type`] declines, so
/// the two stay in step by construction.
fn receiver_place(expr: &Expr) -> Option<String> {
    // Write each suffix onto the same string. Formatting a new prefix at
    // every node copies the entire earlier chain again (B-2026-12-05-2).
    fn append(expr: &Expr, out: &mut String) -> Option<()> {
        match &expr.kind {
            ExprKind::Identifier(name) => out.push_str(name),
            ExprKind::SelfValue => out.push_str("self"),
            ExprKind::FieldAccess { object, field } => {
                append(object, out)?;
                out.push('.');
                out.push_str(field);
            }
            // Elide indices and arguments: the slot does not depend on
            // their values, and the diagnostic span points at the value.
            ExprKind::Index { object, .. } => {
                append(object, out)?;
                out.push_str("[..]");
            }
            ExprKind::Call { callee, .. } => {
                append(callee, out)?;
                out.push_str("(..)");
            }
            ExprKind::MethodCall { object, method, .. } => {
                append(object, out)?;
                out.push('.');
                out.push_str(method);
                out.push_str("(..)");
            }
            _ => return None,
        }
        Some(())
    }
    let mut out = String::new();
    append(expr, &mut out)?;
    Some(out)
}

/// How a receiver is named in a slot diagnostic. A local is a `binding` (the
/// wording every other position in this family uses); anything reached through
/// a `.` is a `field`, because calling `self.items` a binding would point the
/// reader at a local that does not exist.
fn receiver_subject(expr: &Expr) -> Option<String> {
    let place = receiver_place(expr)?;
    Some(match &expr.kind {
        ExprKind::Identifier(_) => format!("binding `{place}`"),
        ExprKind::FieldAccess { .. } => format!("field `{place}`"),
        _ => format!("receiver `{place}`"),
    })
}

/// Record a simple binding's declared type so a later assignment to it can
/// find the slot. Only `PatternKind::Binding` — a destructuring pattern
/// binds no name whose annotation is the whole `TypeExpr`, and guessing
/// which sub-type belongs to which name is how a false positive gets in.
fn remember_slot(w: &mut SubtypingWalk, pattern: &Pattern, ty: &TypeExpr) {
    if let PatternKind::Binding(name) = &pattern.kind {
        w.slots.push((name.clone(), ty.clone()));
    }
}

/// Which argument of a BAKED stdlib container method is STORED into which of
/// the receiver's generic-argument slots, and what to call that slot in a
/// diagnostic: `(head type, method) -> [(arg index, generic-arg index, role)]`.
///
/// This is the one place the effect checker holds stdlib knowledge, and it is
/// here because there is nothing else to read. `Vec` and `Map` are declared in
/// `runtime/stdlib/*.kara` as SHAPES only — `struct Vec[=T] { }` — while the
/// method surface is hand-written `match` arms in the typechecker
/// (`infer_vec_method`, `infer_map_method`, `method_vec_mutation.rs`). There is
/// no `TypeExpr` for `push`'s parameter anywhere in the program, so the
/// "argument 0 lands in slot T" fact cannot be derived; it can only be stated.
///
/// The alternative considered and rejected was a heuristic: check EVERY
/// argument against the receiver's sole `Fn`-typed generic slot. That is a
/// false-positive generator — `v.map(g)` on a `v: Vec[Fn(i64) -> i64]` passes a
/// function value that is NOT stored in the element slot, and this family must
/// not acquire a false positive. Naming the storing methods explicitly is both
/// safer and more honest about what is known.
///
/// SET and SORTEDSET are absent deliberately, not by oversight: their element
/// must be `Hash + Eq` / `Ord`, and a function type is neither, so
/// `Set[Fn(i64) -> i64]` is rejected by the typechecker before this pass runs
/// (measured — the error is "element type does not implement `Hash + Eq`").
/// `Map`'s KEY slot is listed anyway, for the same reason in reverse: the table
/// describes what the METHOD stores, which stays true, rather than what happens
/// to be reachable today, which would silently rot if function types ever gain
/// a hash.
fn stdlib_stored_arg_slots(head: &str, method: &str) -> &'static [(usize, usize, &'static str)] {
    match (head, method) {
        ("Vec", "push") => &[(0, 0, "element")],
        // `insert(index, value)` — the ELEMENT is argument 1.
        ("Vec", "insert") => &[(1, 0, "element")],
        ("VecDeque", "push_back") | ("VecDeque", "push_front") => &[(0, 0, "element")],
        ("Map", "insert") | ("SortedMap", "insert") => &[(0, 0, "key"), (1, 1, "value")],
        _ => &[],
    }
}

/// Walk-scoped state for the Fn-slot subtyping pass (B-2026-08-24-1).
///
/// Held in a parameter rather than on [`super::EffectChecker`] because it
/// is per-BODY, not per-program: a field would have to be reset at every
/// body boundary, and forgetting that is a cross-function false positive —
/// the one failure mode this family must not acquire.
#[derive(Default)]
struct SubtypingWalk {
    /// Locals whose DECLARATION carried an `Fn(..)` annotation, innermost
    /// last, so a later `f = save;` can find the slot the annotation named.
    /// A stack, not a flat map: an inner `f: Fn() with writes` must not
    /// outlive its block and reject an outer, legitimate `f = save`.
    slots: Vec<(String, TypeExpr)>,
    /// The enclosing function's declared return type, for the tail
    /// expression and every `return`.
    return_ty: Option<TypeExpr>,
    /// The type `self` names inside a method body, taken from the
    /// `method_bodies` key (`"Registry.add"` → `Registry`). `None` in a free
    /// function, where `self` is not in scope at all (B-2026-08-24-17).
    self_type: Option<String>,
    /// Each value's solution for its type's effect variable, by the place
    /// holding the value (`effect_vars.rs`).
    instances: super::effect_vars::Instances,
    /// The names the body's parameters bind.
    params: HashSet<String>,
    /// What each local holds, by what the body put into it
    /// (`spelled_fit.rs`).
    held: rustc_hash::FxHashMap<String, Vec<spelled_fit::Held>>,
    /// The values put where a type spells its set, judged once the whole
    /// body is walked (B-2026-12-03-60).
    pending: Vec<spelled_fit::PendingFit>,
    /// The effects of each local a closure was bound to.
    fn_locals: rustc_hash::FxHashMap<String, HashSet<Effect>>,
}

impl SubtypingWalk {
    /// Innermost-wins, matching Kāra's shadowing.
    fn slot(&self, name: &str) -> Option<&TypeExpr> {
        self.slots
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, t)| t)
    }
}

impl<'a> super::EffectChecker<'a> {
    pub(crate) fn check_call_site_subtyping(&mut self) {
        // Free functions carry no `self`; a method's key is `Type.method`, and
        // its head is exactly what `self` names in that body — the one piece
        // of context a receiver like `self.items` needs and a name-keyed slot
        // stack cannot hold (B-2026-08-24-17).
        let bodies: Vec<(Option<String>, super::FnHandle)> = self
            .function_bodies
            .values()
            .map(|f| (None, f.clone()))
            .chain(self.method_bodies.iter().map(|(k, f)| {
                let key = self.interner.resolve(*k);
                let head = key.split('.').next().map(str::to_string);
                (head, f.clone())
            }))
            .collect();
        for (self_type, f) in bodies {
            // `FnHandle` derefs to the decl, so the declared return type is
            // in hand at the top of every walk — that is what makes the
            // RETURN-position slot (B-2026-08-24-1 case 3) cheap.
            let mut w = SubtypingWalk {
                slots: Vec::new(),
                return_ty: f.return_type.clone(),
                self_type,
                instances: Vec::new(),
                params: f
                    .params
                    .iter()
                    .filter_map(|p| match &p.pattern.kind {
                        PatternKind::Binding(n) => Some(n.clone()),
                        _ => None,
                    })
                    .collect(),
                ..SubtypingWalk::default()
            };
            // PARAMETERS are declared slots too, and were missed by every
            // position in this family until now: the stack was filled only by
            // `let`, so `fn f(v: mut ref Vec[Fn(i64) -> i64]) { v.push(save) }`
            // — a slot written just as plainly as an annotation, one line
            // further up — had no entry to find. Seeded here rather than in
            // `check_subtyping_in_block` because a nested block's scope is a
            // push/truncate window and the parameter scope is the whole body.
            for param in &f.params {
                remember_slot(&mut w, &param.pattern, &param.ty);
            }
            // The body's TAIL is a return position too, and the commoner
            // spelling: `fn get() -> Fn(i64) -> i64 { save }` has no
            // `return` node at all. Done here rather than in
            // `check_subtyping_in_block` because only the FUNCTION body's
            // tail returns — a nested block's tail is just a value.
            if let (Some(ret), Some(tail)) = (w.return_ty.clone(), f.body.final_expr.as_ref()) {
                self.check_return_tail_subtyping(&ret, tail);
                if !matches!(tail.kind, ExprKind::Return(_)) {
                    self.fit_spelled(&ret, "returned value".to_string(), tail, &mut w);
                }
            }
            self.check_subtyping_in_block(&f.body, &mut w);
            self.judge_spelled_fits(&mut w);
        }
    }

    /// Check a function body's tail expression against the declared return
    /// type, following the tail through the forms that have one
    /// (B-2026-08-24-1 case 3).
    ///
    /// `if` / `match` / `if let` recurse into their branch tails, because
    /// `fn get() -> Fn(i64) -> i64 { if c { save } else { pure_fn } }`
    /// returns from either arm and only one of them may be a lie.
    ///
    /// `ExprKind::Return` is deliberately NOT followed: the walker's own
    /// `Return` arm checks it, and following it here too would report the
    /// same violation twice for `fn get() -> ... { return save; }`, whose
    /// body tail IS the return node.
    fn check_return_tail_subtyping(&mut self, ret: &TypeExpr, tail: &Expr) {
        match &tail.kind {
            ExprKind::Return(_) => {}
            ExprKind::Block(b) | ExprKind::LabeledBlock { body: b, .. } => {
                if let Some(inner) = b.final_expr.as_ref() {
                    self.check_return_tail_subtyping(ret, inner);
                }
            }
            ExprKind::If {
                then_block,
                else_branch,
                ..
            } => {
                if let Some(inner) = then_block.final_expr.as_ref() {
                    self.check_return_tail_subtyping(ret, inner);
                }
                if let Some(e) = else_branch {
                    self.check_return_tail_subtyping(ret, e);
                }
            }
            ExprKind::IfLet {
                then_block,
                else_branch,
                ..
            } => {
                if let Some(inner) = then_block.final_expr.as_ref() {
                    self.check_return_tail_subtyping(ret, inner);
                }
                if let Some(e) = else_branch {
                    self.check_return_tail_subtyping(ret, e);
                }
            }
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    self.check_return_tail_subtyping(ret, &arm.body);
                }
            }
            _ => self.check_binding_annotation_subtyping(ret, "returned value", tail),
        }
    }

    fn check_subtyping_in_block(&mut self, block: &Block, w: &mut SubtypingWalk) {
        let saved = w.slots.len();
        for stmt in &block.stmts {
            self.check_subtyping_in_stmt(stmt, w);
        }
        if let Some(expr) = &block.final_expr {
            self.check_subtyping_in_expr(expr, w);
        }
        w.slots.truncate(saved);
    }

    fn check_subtyping_in_stmt(&mut self, stmt: &Stmt, w: &mut SubtypingWalk) {
        match &stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let {
                ty, pattern, value, ..
            } => {
                if let Some(ty) = ty {
                    self.check_annotation_slots(ty, &binding_subject(pattern), value);
                    remember_slot(w, pattern, ty);
                } else if let Some(ty) = self.literal_struct_type(value) {
                    // `let mut bus = Bus { handlers: Vec.new() };` names its
                    // type as surely as an annotation does, so a later
                    // `bus.handlers.push(save)` finds the field's slot.
                    remember_slot(w, pattern, &ty);
                }
                self.check_subtyping_in_expr(value, w);
                if let PatternKind::Binding(name) = &pattern.kind {
                    self.bind_construction(name, ty.as_ref(), value, &mut w.instances);
                    self.note_let(name, ty.as_ref(), value, w);
                    if matches!(value.kind, ExprKind::Closure { .. }) {
                        let set = self.bound_effects(value);
                        w.fn_locals.insert(name.clone(), set);
                    }
                }
            }
            // `let f: Fn(..);` has no value to check against the slot HERE —
            // but it declares one, and the later `f = save;` fills it
            // (B-2026-08-24-1 case 2). Recording the annotation is the whole
            // of that case: the `Assign` arm below does the comparing.
            StmtKind::LetUninit { name, ty, .. } => {
                // `ty` is mandatory on this form — an uninitialised binding
                // has nothing to infer from — so there is no `Option` here.
                w.slots.push((name.clone(), ty.clone()));
            }
            StmtKind::LetElse {
                ty,
                pattern,
                value,
                else_block,
            } => {
                if let Some(ty) = ty {
                    self.check_annotation_slots(ty, &binding_subject(pattern), value);
                    remember_slot(w, pattern, ty);
                }
                self.check_subtyping_in_expr(value, w);
                self.check_subtyping_in_block(else_block, w);
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                self.check_subtyping_in_block(body, w);
            }
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                // ASSIGNMENT to a declared-`Fn` binding (B-2026-08-24-1 cases
                // 1 and 2). The annotation is on the DECLARATION, not here, so
                // the slot has to be looked up — hence the scope stack.
                //
                // `check_annotation_slots`, not the top-level-only
                // `check_binding_annotation_subtyping` it wraps: the `let`
                // position was upgraded to the DESCENDING walk by
                // B-2026-08-24-11 and this position was not, so
                // `let o: Option[Fn(i64) -> i64] = Some(save);` was caught
                // while the very same slot filled one line later by
                // `o = Some(save);` was silent. Same slot, same lie, two
                // different answers depending on which statement wrote it.
                // The descending walk is a strict superset — it checks this
                // level first and then recurses — so this is pure wiring.
                if let ExprKind::Identifier(name) = &target.kind {
                    if let Some(slot) = w.slot(name).cloned() {
                        self.check_annotation_slots(&slot, &format!("binding `{name}`"), value);
                        self.fit_spelled(&slot, format!("binding `{name}`"), value, w);
                    } else {
                        let held = self.held_by(value, w);
                        self.note_held(name, held, w);
                    }
                }
                self.check_subtyping_in_expr(target, w);
                self.check_subtyping_in_expr(value, w);
            }
            StmtKind::Expr(expr) => self.check_subtyping_in_expr(expr, w),
        }
    }

    /// Per-argument Fn-slot subtyping check, shared between `Call` and
    /// `MethodCall` arms of `check_subtyping_in_expr`. Resolves the
    /// callee's parameter list (via `function_bodies` or `method_bodies`)
    /// and emits `EffectSubtypeViolation` for any function-valued argument
    /// whose effect set exceeds its slot's declared effects.
    ///
    /// `args` indices align with `params` indices for both call shapes:
    /// method-call `args` exclude the receiver, and `method_bodies[k].params`
    /// excludes `self_param` (it is stored separately).
    ///
    /// `call_span` is the span of the call expression itself (not the args).
    /// Used to look up `call_type_subs` so the diagnostic can render a fully
    /// monomorphized callee signature when the call is generic.
    fn check_call_args_subtyping(
        &mut self,
        callee_name: Symbol,
        args: &[CallArg],
        call_span: &Span,
        solved: &[usize],
        w: &SubtypingWalk,
    ) {
        let params = self
            .function_bodies
            .get(&callee_name)
            .map(|f| f.params.clone())
            .or_else(|| {
                self.method_bodies
                    .get(&callee_name)
                    .map(|f| f.params.clone())
            });
        let Some(params) = params else {
            return;
        };
        let return_type = self
            .function_bodies
            .get(&callee_name)
            .map(|f| f.return_type.clone())
            .or_else(|| {
                self.method_bodies
                    .get(&callee_name)
                    .map(|f| f.return_type.clone())
            })
            .flatten();
        // Per-call bindings for `with E` slots: each named effect variable is
        // resolved to the union of effects supplied at every parameter
        // position that references it. A slot typed `Fn(...) with E` is then
        // checked against this concrete set rather than the empty set.
        // Round 9's unification check separately diagnoses disagreement
        // between positions.
        let var_bindings = self.compute_call_var_bindings(callee_name, args);
        // Phase 6 line 26 slice 8aa: persist the per-call-site
        // effect-variable substitutions into `call_effect_subs` so
        // slice 8ab can forward them to codegen (and slice 8y can
        // gate state-machine emission on whether the resolved
        // effects include any network-yield verb). Only record when
        // the callee has effect variables (`compute_call_var_bindings`
        // returns an empty map for non-polymorphic callees) — the
        // absence of an entry signals "no polymorphic-effect to
        // resolve" downstream, distinct from "resolved to ⊥".
        if !var_bindings.is_empty() {
            self.call_effect_subs
                .insert(SpanKey::from_span(call_span), var_bindings.clone());
        }
        // Look up type-parameter substitutions for this call (Round 10.3
        // step 7). Empty when the callee is non-generic or the typechecker
        // didn't run with `with_call_type_subs` wired in.
        let type_subs = self
            .call_type_subs
            .get(&SpanKey::from_span(call_span))
            .cloned()
            .unwrap_or_default();
        for (i, call_arg) in args.iter().enumerate() {
            let Some(param) = params.get(i) else {
                continue;
            };
            if solved.contains(&i) {
                continue;
            }
            self.check_dyn_clause_slot(&format!("argument {}", i + 1), &call_arg.value);
            if let TypeKind::MutRef(target) = &param.ty.kind {
                self.check_mut_ref_fn_invariance(i, target, &call_arg.value, w);
                continue;
            }
            let slot_effects = match &param.ty.kind {
                TypeKind::FnType {
                    effect_spec: Some(EffectSpec::Polymorphic),
                    ..
                } => continue,
                TypeKind::FnType {
                    effect_spec: Some(EffectSpec::Specific(list)),
                    ..
                } => self.resolve_effect_list_to_set(list, Some(&var_bindings)),
                TypeKind::FnType {
                    effect_spec: None, ..
                } => HashSet::new(),
                _ => continue,
            };
            let arg_effects = self.get_arg_effects(&call_arg.value);
            let arg_span = call_arg.value.span;

            // Pre-compute trace fields shared across all E0404 errors for
            // this argument position (slot / argument / offending sets).
            // Sorted for the same reason the binding-annotation path sorts:
            // `slot_effects` is a `HashSet`, so a slot declaring two or more
            // effects rendered them in a per-process-random order and the
            // shipped message differed between runs of one binary.
            let mut slot_str: Vec<String> = slot_effects.iter().map(effect_text).collect();
            slot_str.sort();
            let arg_str: Vec<String> = arg_effects
                .effects
                .iter()
                .filter(|te| !self.is_slot_transparent(&te.effect))
                .map(|te| effect_text(&te.effect))
                .collect();
            let offending_str: Vec<String> = arg_effects
                .effects
                .iter()
                .filter(|te| {
                    !self.is_slot_transparent(&te.effect)
                        && !declared_admits(&slot_effects, &te.effect)
                })
                .map(|te| effect_text(&te.effect))
                .collect();

            // Render the monomorphized callee signature (Round 10.3 step 7).
            // Only emitted when the callee has at least one type parameter
            // for which a substitution is known — otherwise it would just be
            // a verbose echo of the source.
            let monomorphized = if type_subs.is_empty() && var_bindings.is_empty() {
                None
            } else {
                Some(format_monomorphized_signature(
                    &self.interner.resolve(callee_name),
                    &params,
                    return_type.as_ref(),
                    &type_subs,
                    &var_bindings,
                ))
            };

            for te in &arg_effects.effects {
                let is_transparent = self.is_slot_transparent(&te.effect);
                if !declared_admits(&slot_effects, &te.effect) && !is_transparent {
                    let effect_str = effect_text(&te.effect);
                    let mut message = format!(
                        "argument {} has effect {} not declared in slot `with {}`",
                        i + 1,
                        effect_str,
                        slot_clause(&slot_str),
                    );
                    if let Some(ref sig) = monomorphized {
                        message.push_str(&format!("; callee: {sig}"));
                    }
                    self.errors.push(EffectError {
                        message,
                        span: arg_span,
                        kind: EffectErrorKind::EffectSubtypeViolation,
                        subtype_trace: Some(EffectSubtypeTrace {
                            slot_effects: slot_str.clone(),
                            argument_effects: arg_str.clone(),
                            offending_effects: offending_str.clone(),
                            monomorphized_signature: monomorphized.clone(),
                        }),
                        replacement: None,
                        undeclared: None,
                        help: Some(slot_help(&effect_str, &slot_str)),
                    });
                }
            }
        }
    }

    /// A `mut ref` to a function type is INVARIANT in its effect set
    /// (design.md §8 Subtyping and variance; review-thread ruling 2026-11-24,
    /// B-2026-11-24-16). Through the reference the callee may both call the
    /// place's function and store a new one, so the place's clause and the
    /// slot's must be the same set: a `with ()` place handed to a
    /// `mut ref Fn() with writes(Stdout)` slot would let the callee store a
    /// printing function that a later call through the `with ()` value runs
    /// as if it had no effects, and the reverse would let the callee call a
    /// function with more effects than its slot admits.
    ///
    /// A clause that is absent means every effect, so it equals only another
    /// absent clause. The check fails open, as the other positions here do,
    /// where a set is not in hand: an argument place with no written type, a
    /// target that is not a function type, `with _`, or an effect variable.
    fn check_mut_ref_fn_invariance(
        &mut self,
        index: usize,
        target: &TypeExpr,
        arg: &Expr,
        w: &SubtypingWalk,
    ) {
        if !matches!(target.kind, TypeKind::FnType { .. }) {
            return;
        }
        let Some(place) = self.receiver_declared_type(arg, w) else {
            return;
        };
        if !matches!(place.kind, TypeKind::FnType { .. }) {
            return;
        }
        let (Some(slot), Some(held)) = (self.fn_clause_set(target), self.fn_clause_set(&place))
        else {
            return;
        };
        if slot == held {
            return;
        }
        let render = |set: &Option<HashSet<Effect>>| match set {
            None => "no clause (every effect)".to_string(),
            Some(set) => {
                let mut v: Vec<String> = set.iter().map(effect_text).collect();
                v.sort();
                format!("`with {}`", slot_clause(&v))
            }
        };
        let (slot_s, held_s) = (render(&slot), render(&held));
        self.errors.push(EffectError {
            message: format!(
                "argument {} is a `mut ref` to a function value whose type has {held_s}, but the slot's function type has {slot_s}: a `mut ref` to a function type is invariant in its effect set (design.md §8 Subtyping and variance), because the callee may both call the function and store a new one. Give the place and the slot the same clause",
                index + 1
            ),
            span: arg.span,
            kind: EffectErrorKind::EffectSubtypeViolation,
            subtype_trace: None,
            replacement: None,
            undeclared: None,
            help: None,
        });
    }

    /// A function type's clause as a set, for the invariance check:
    /// `Some(None)` for no clause (every effect), `Some(Some(set))` for a
    /// concrete clause, `None` where no set is in hand (`with _`, a variable).
    fn fn_clause_set(&self, ty: &TypeExpr) -> Option<Option<HashSet<Effect>>> {
        match &ty.kind {
            TypeKind::FnType {
                effect_spec: None, ..
            } => Some(None),
            TypeKind::FnType { .. } => self.fn_annotation_slot_effects(ty).map(Some),
            _ => None,
        }
    }

    /// Effects admitted by an explicit `Fn(..)` / `OnceFn(..)` type annotation.
    ///
    /// `Some(set)` when the annotation is a function type whose effect clause
    /// resolves to a concrete set at this site; the empty clause `with ()` is
    /// the empty set, which admits only default-permitted effects.
    ///
    /// `None` -- meaning "no check here" -- in four cases:
    ///
    ///   * `ty` is not a function type at all, so there is no slot.
    ///   * the type has NO clause. A stored or returned function value whose
    ///     type declares none has every effect, and a call through it is
    ///     charged every effect (design.md § How a call through a function
    ///     value gets its effects, Gowtham 2026-11-03; MIR's effect pass
    ///     already charges it so). Reading the absent clause as pure refused
    ///     `struct R { h: Fn(i64) }` holding a printing closure, and a
    ///     `-> Fn(i64)` returning one (B-2026-11-04-66). A local `let f:
    ///     Fn(i64) = ..` is no escaping slot, so it is not checked either.
    ///   * `with _` ([`EffectSpec::Polymorphic`]) admits any effects by
    ///     definition, exactly as the argument path `continue`s on it.
    ///   * the clause names an effect VARIABLE (`with E`). Those are bound per
    ///     CALL SITE by `compute_call_var_bindings`, which needs a callee
    ///     symbol and an argument list; a binding annotation has neither. The
    ///     alternative -- resolving `E` against no bindings -- yields the EMPTY
    ///     set and would reject every effectful value assigned to a
    ///     legitimately polymorphic slot, so this fails open.
    fn fn_annotation_slot_effects(&self, ty: &TypeExpr) -> Option<HashSet<Effect>> {
        let TypeKind::FnType { effect_spec, .. } = &ty.kind else {
            return None;
        };
        match effect_spec {
            Some(EffectSpec::Polymorphic) => None,
            Some(EffectSpec::Specific(list)) => {
                let has_unresolvable_var = list
                    .items
                    .iter()
                    .any(|i| matches!(i, EffectItem::Variable(_) | EffectItem::Polymorphic));
                if has_unresolvable_var {
                    return None;
                }
                Some(self.resolve_effect_list_to_set(list, None))
            }
            None => None,
        }
    }

    /// Is `verb` ignored when comparing a value's effects against a declared
    /// `Fn(..)` SLOT? (B-2026-08-24-8, option (a).)
    ///
    /// The ordinary transparent set, plus `panics`. `panics` is inferred
    /// from any indexing, division or overflow-checked arithmetic, so under
    /// the old rule a closure as plain as `|w, i| w[i]` did not fit
    /// `Fn(ref Vec[u8], i64) -> u8` and had to be spelled `... with panics`.
    /// That made the annotation boilerplate on nearly every non-trivial
    /// function value — the shape users cargo-cult rather than read — and
    /// the standard library disagreed with its own rule in practice:
    /// 27 of its 33 `Fn(..)` slots are bare (`Vec.map`, `Pool.new`,
    /// `Once.get_or_init`, `autograd.grad`), and none was written with
    /// `panics`, yet an indexing callback could not fill any of them.
    ///
    /// SCOPED TO SLOTS ON PURPOSE. This does NOT make `panics` transparent
    /// anywhere else: it is still inferred, still declared on functions,
    /// still surfaced by the public-effect rule, and still reported by
    /// `karac explain`. Only the value-vs-slot comparison ignores it.
    ///
    /// `blocks` and `suspends` stay CHECKED. They are execution verbs that
    /// drive scheduler placement, so "this callback must not block" is a
    /// constraint a slot may really mean; "this callback must not panic" is
    /// not expressible in v1 anyway (design.md deliberately has no
    /// `forbids(verb)` predicate), so a bare slot was never a deliberate way
    /// to say it.
    ///
    /// PRECEDENT: the auto-par conflict rule already singles `panics` out as
    /// non-conflicting (`src/concurrency/conflicts.rs`), because a Kāra panic
    /// is a process exit rather than an unwind. Different question, same verb,
    /// same reason it behaves unlike the other five resource verbs.
    ///
    /// The default-permitted `allocates(Heap)` is ignored the same way
    /// (B-2026-10-14-58): design.md § Effects, "Default-permitted effects do
    /// not constrain a slot ... a value that allocates or may panic fits a
    /// slot whose clause omits them". It goes through
    /// [`Self::is_default_permitted_effect`], so the `embedded` / `kernel`
    /// profiles, which forbid it, still check it.
    pub(super) fn is_slot_transparent(&self, effect: &Effect) -> bool {
        matches!(effect.verb, EffectVerbKind::Panics)
            || self.is_transparent_verb(&effect.verb)
            || self.is_default_permitted_effect(effect)
    }

    /// A struct field's declared `TypeExpr`, by struct name and field name.
    ///
    /// Scans `self.program` rather than consulting an index: the effect
    /// checker holds no struct table (it is a call-graph pass), and the only
    /// caller is a struct literal whose field is a naked function value —
    /// rare enough that building and invalidating a table would cost more
    /// than it saves. Returns `None` for an unknown struct or field, which
    /// is the right answer for a literal the typechecker will reject anyway.
    /// The type a struct literal names, when the struct has no generic
    /// parameters: its fields' written types are then the slots, exactly as
    /// under an annotation. A generic struct's fields name its parameters,
    /// which a literal does not bind here, so it gets no slot.
    fn literal_struct_type(&self, value: &Expr) -> Option<TypeExpr> {
        let ExprKind::StructLiteral { path, .. } = &value.kind else {
            return None;
        };
        let name = path.last()?;
        let plain = self.program.items.iter().any(|item| {
            matches!(item, Item::StructDef(sd) if &sd.name == name && sd.generic_params.is_none())
        });
        plain.then(|| TypeExpr {
            kind: TypeKind::Path(PathExpr {
                segments: vec![name.clone()],
                generic_args: None,
                effect_args: None,
                span: value.span,
            }),
            span: value.span,
        })
    }

    pub(super) fn struct_field_type(&self, struct_name: &str, field: &str) -> Option<TypeExpr> {
        self.program.items.iter().find_map(|item| match item {
            Item::StructDef(sd) if sd.name == struct_name => sd
                .fields
                .iter()
                .find(|f| f.name == field)
                .map(|f| f.ty.clone()),
            _ => None,
        })
    }

    /// Check a binding's `Fn(..)` annotation against the effects of the
    /// function value assigned to it (B-2026-08-23-12).
    ///
    /// An annotation is a slot in exactly the sense `check_call_args_subtyping`
    /// means one: `let f: Fn(i64) -> i64 = save;` declares `f` pure and is
    /// handed a `save` that writes. Until this check existed the IDENTICAL
    /// parameter slot -- `fn apply(f: Fn(i64) -> i64)` called as `apply(save)`
    /// -- was rejected while the binding was accepted in silence, which is the
    /// same E0404 rule applied at one site and not the other.
    ///
    /// This is a PRECISION check, not a soundness one, and deliberately so:
    /// B-2026-08-23-7 makes the mere MENTION of `save` contribute its effects
    /// to the enclosing function, so a `pub fn` still cannot hide the write
    /// (measured on every shape this walker reaches, annotated and not). What
    /// was missing was any diagnostic for the annotation itself being a lie.
    ///
    /// POSITION-AGNOSTIC: `subject` is the only thing that varies between the
    /// five slots this now serves — a `let` annotation, an assignment to a
    /// declared binding, its `LetUninit` twin, a declared return type, and a
    /// struct field (B-2026-08-24-1). Finding the right `TypeExpr` is each
    /// caller's job; comparing it is entirely here, so there is one
    /// implementation of the rule and one wording of the diagnostic.
    /// Descend a declared annotation and its literal initializer TOGETHER,
    /// checking every `Fn(..)` slot found on the way down (B-2026-08-24-11).
    ///
    /// The five positions wired by B-2026-08-24-1 all read a slot whose
    /// annotation is an `Fn(..)` at the TOP. A container's element slot is
    /// one level in — `let v: Vec[Fn(i64) -> i64] = [save, dbl];` declares
    /// each element pure — and nothing looked there, so an effectful
    /// function inside a container was accepted in silence.
    ///
    /// Structural, not type-directed: it pairs an annotation shape with the
    /// literal shape that matches it and recurses, so `Vec[Option[Fn(..)]]`
    /// works for free. A mismatch (annotation says `Vec`, value is a call)
    /// simply stops the descent — the typechecker owns "does this value fit
    /// this type", and this walk only finds slots to compare. It must never
    /// be the thing that rejects a shape.
    ///
    /// Only LITERAL initializers are reachable this way. `v.push(save)`
    /// carries the same slot but reads it off the RECEIVER, which needs a
    /// per-method map from argument position to generic argument
    /// (`Vec.push` → arg 0 ↦ param 0, `Map.insert` → arg 1 ↦ param 1) —
    /// stdlib knowledge this pass does not otherwise hold. Measured and
    /// deferred rather than guessed; see the row.
    fn check_annotation_slots(&mut self, ty: &TypeExpr, subject: &str, value: &Expr) {
        // A slot at THIS level, if the annotation names one.
        self.check_binding_annotation_subtyping(ty, subject, value);

        match (&ty.kind, &value.kind) {
            (TypeKind::Path(path), _) => {
                let Some(args) = path.generic_args.as_ref() else {
                    return;
                };
                let arg_ty = |i: usize| match args.get(i) {
                    Some(GenericArg::Type(t)) => Some(t),
                    _ => None,
                };
                match &value.kind {
                    // `Vec[E] = [a, b]` — every element sits in the E slot.
                    //
                    // BOTH literal spellings are listed because `lower`
                    // rewrites a bare `[..]` into `PrefixCollectionLiteral`
                    // when the annotation is `Vec`/`Set`/`Map`, and leaves it
                    // an `ArrayLiteral` when the annotation is `Array[T, N]`.
                    // The effect checker runs AFTER `lower`, so the prefix
                    // form is the one it actually sees for a Vec — matching
                    // only `ArrayLiteral` looked correct against the parsed
                    // AST and silently covered nothing for the commonest
                    // container in the language.
                    ExprKind::ArrayLiteral(elems)
                    | ExprKind::PrefixCollectionLiteral { items: elems, .. } => {
                        if let Some(e) = arg_ty(0) {
                            for (i, el) in elems.iter().enumerate() {
                                self.check_annotation_slots(
                                    e,
                                    &format!("{subject} element {i}"),
                                    el,
                                );
                            }
                        }
                    }
                    // `Option[E] = Some(x)` / `Result[E, _] = Ok(x)` — the
                    // payload sits in a type argument's slot. Keyed on the
                    // constructor NAME, since these are ordinary calls here.
                    ExprKind::Call {
                        callee,
                        args: cargs,
                    } => {
                        let ctor = match &callee.kind {
                            ExprKind::Identifier(n) => Some(n.as_str()),
                            ExprKind::Path { segments, .. } => segments.last().map(|s| s.as_str()),
                            _ => None,
                        };
                        let payload_slot = match ctor {
                            Some("Some") | Some("Ok") => arg_ty(0),
                            Some("Err") => arg_ty(1),
                            _ => None,
                        };
                        if let (Some(slot), Some(first)) = (payload_slot, cargs.first()) {
                            self.check_annotation_slots(slot, subject, &first.value);
                        }
                    }
                    // `Map[K, V] = {k: v, ...}` — keys sit in the K slot,
                    // values in V. Both are checked: a function value is a
                    // legal map KEY as well as a map value.
                    ExprKind::MapLiteral { entries, .. } => {
                        for (i, (k, v)) in entries.iter().enumerate() {
                            if let Some(kt) = arg_ty(0) {
                                self.check_annotation_slots(kt, &format!("{subject} key {i}"), k);
                            }
                            if let Some(vt) = arg_ty(1) {
                                self.check_annotation_slots(vt, &format!("{subject} value {i}"), v);
                            }
                        }
                    }
                    // `[v; n]` / `Vec[v; n]` — one value, every element slot.
                    ExprKind::RepeatLiteral { value: rep, .. } => {
                        if let Some(e) = arg_ty(0) {
                            self.check_annotation_slots(e, &format!("{subject} element"), rep);
                        }
                    }
                    _ => {}
                }
            }
            // `Array[E, N] = [a, b]` — the fixed-size spelling, whose
            // element type is a field rather than a generic argument.
            (TypeKind::Array { element, .. }, ExprKind::ArrayLiteral(elems)) => {
                for (i, el) in elems.iter().enumerate() {
                    self.check_annotation_slots(element, &format!("{subject} element {i}"), el);
                }
            }
            // `(Fn(..), i64) = (save, 1)` — positional, and only when the
            // arities agree; a mismatch is the typechecker's to report.
            (TypeKind::Tuple(tys), ExprKind::Tuple(vals)) if tys.len() == vals.len() => {
                for (i, (t, v)) in tys.iter().zip(vals.iter()).enumerate() {
                    self.check_annotation_slots(t, &format!("{subject} element {i}"), v);
                }
            }
            _ => {}
        }
    }

    /// Check an argument that a stdlib container method STORES against the
    /// element slot the receiver's own annotation declared (B-2026-08-24-11's
    /// stated deferral, measured again and now closed for the baked half).
    ///
    /// `let mut v: Vec[Fn(i64) -> i64] = [dbl]; v.push(save);` declares every
    /// element pure and then stores an effectful function. The literal
    /// initializer half of that has been checked since B-2026-08-24-11; the
    /// `push` half was silent, so the SAME slot got two different answers
    /// depending on whether the value arrived at the declaration or after it.
    ///
    /// The receiver's declared `TypeExpr` comes from the walk's scope stack, so
    /// this only fires for a receiver that is a plain named binding with an
    /// annotation. `self.items.push(save)` carries the same slot on a struct
    /// FIELD and is not reachable this way — the field's type would have to be
    /// looked up from the receiver expression rather than a name. Left for a
    /// row of its own rather than half-wired here.
    ///
    /// Soundness is not what this adds: B-2026-08-23-7 makes the MENTION of
    /// `save` contribute its effects to the enclosing function either way. What
    /// this adds is a complaint about the ANNOTATION being a lie.
    fn check_stored_arg_slots(
        &mut self,
        recv_ty: &TypeExpr,
        subject: &str,
        method: &str,
        args: &[CallArg],
    ) {
        let TypeKind::Path(path) = &recv_ty.kind else {
            return;
        };
        let Some(head) = path.segments.last() else {
            return;
        };
        let Some(generic_args) = path.generic_args.as_ref() else {
            return;
        };
        for (arg_i, slot_i, role) in stdlib_stored_arg_slots(head, method) {
            let Some(arg) = args.get(*arg_i) else {
                continue;
            };
            let Some(GenericArg::Type(slot)) = generic_args.get(*slot_i) else {
                continue;
            };
            // The full descending walk, not the top-level check: the stored
            // value can itself be a container or an `Option`, as in
            // `vv.push([save])` on a `Vec[Vec[Fn(i64) -> i64]]`.
            self.check_annotation_slots(slot, &format!("{subject} {role}"), &arg.value);
        }
    }

    /// Check an argument against a USER generic method's parameter slot, with
    /// the impl's type parameter substituted from the receiver's declared type.
    ///
    /// ```kara
    /// struct Holder[T] { item: T }
    /// impl[T] Holder[T] { fn set(mut ref self, value: T) { self.item = value; } }
    ///
    /// let mut h: Holder[Fn(i64) -> i64] = Holder { item: dbl };
    /// h.set(save);        // `value: T` is `Fn(i64) -> i64` here — a PURE slot
    /// ```
    ///
    /// `check_call_args_subtyping` reads the parameter's written type and finds
    /// `T`, which is not an `FnType`, so it stops. The slot is real all the
    /// same: after substitution the parameter IS a pure `Fn(i64) -> i64`, and
    /// `save` writes.
    ///
    /// Unlike [`Self::check_stored_arg_slots`], this needs no notion of which
    /// arguments are STORED. A parameter's substituted type is a slot whether
    /// the callee keeps the value or merely calls it — the same rule
    /// `check_call_args_subtyping` already applies to a directly-written
    /// `Fn(..)` parameter. Storage only mattered for the baked containers,
    /// whose parameters have no written type to substitute into.
    ///
    /// The impl scan is on demand rather than cached because it only runs for a
    /// receiver whose declared head is NOT a baked container and DOES carry
    /// generic arguments — a rare shape, and one where a per-program side table
    /// would cost every compile to serve almost none of them.
    fn check_generic_param_slots(
        &mut self,
        recv_ty: &TypeExpr,
        subject: &str,
        method: &str,
        args: &[CallArg],
    ) {
        let TypeKind::Path(path) = &recv_ty.kind else {
            return;
        };
        let (Some(head), Some(generic_args)) = (path.segments.last(), path.generic_args.as_ref())
        else {
            return;
        };
        for item in &self.program.items {
            let Item::ImplBlock(imp) = item else {
                continue;
            };
            // Inherent impls only. A TRAIT impl's method parameters are typed
            // by the TRAIT's generics, not the impl header's, so mapping a
            // parameter name to a position in `imp.generic_params` would be
            // reading the wrong list.
            if imp.trait_name.is_some() {
                continue;
            }
            let TypeKind::Path(target) = &imp.target_type.kind else {
                continue;
            };
            if target.segments.last().map(|s| s.as_str()) != Some(head.as_str()) {
                continue;
            }
            let Some(gp) = imp.generic_params.as_ref() else {
                continue;
            };
            for impl_item in &imp.items {
                let ImplItem::Method(f) = impl_item else {
                    continue;
                };
                if f.name != method {
                    continue;
                }
                for (i, param) in f.params.iter().enumerate() {
                    let Some(arg) = args.get(i) else {
                        continue;
                    };
                    // Only a BARE mention of a type parameter — `value: T`.
                    // `value: Vec[T]` would need the substitution pushed inside
                    // the annotation, which is a different (and larger) job
                    // than looking one up.
                    let TypeKind::Path(pty) = &param.ty.kind else {
                        continue;
                    };
                    if pty.generic_args.is_some() || pty.segments.len() != 1 {
                        continue;
                    }
                    let Some(pos) = gp.params.iter().position(|g| g.name == pty.segments[0]) else {
                        continue;
                    };
                    let Some(GenericArg::Type(slot)) = generic_args.get(pos) else {
                        continue;
                    };
                    self.check_annotation_slots(
                        slot,
                        &format!("{subject} argument {i}"),
                        &arg.value,
                    );
                }
            }
        }
    }

    /// A callee's DECLARED return type, free function or method.
    ///
    /// The same two-table lookup `check_call_args_subtyping` already does, and
    /// the reason B-2026-08-24-20's recorded blocker was WRONG. That row argued
    /// a chained receiver's type could only come from the typechecker, whose
    /// `Type::Function` carries no effect row (B-2026-08-23-11) — so every
    /// chained receiver would read as a pure slot and the check would become a
    /// false-positive generator.
    ///
    /// It never needed the typechecker. This is the AST annotation the author
    /// WROTE, `with` clause and all, sitting on the declaration the effect
    /// checker already holds. Erasure happens at `lower_type_expr_inner`, which
    /// this side of the compiler never goes through.
    ///
    /// An undeclared return type yields `None` and the walk stops — correct,
    /// since there is then no annotation to call a lie. A generic return
    /// (`fn make[T]() -> Vec[T]`) resolves to the unbound parameter and every
    /// check downstream is a silent no-op, exactly as a generic struct field is.
    pub(in crate::effectchecker) fn callee_return_type(&self, callee: Symbol) -> Option<TypeExpr> {
        self.function_bodies
            .get(&callee)
            .or_else(|| self.method_bodies.get(&callee))
            .and_then(|f| f.return_type.clone())
    }

    /// The DECLARED type of a receiver expression, and the name to call it in
    /// a diagnostic (B-2026-08-24-17).
    ///
    /// B-2026-08-24-16 could only look a receiver up by NAME, because the
    /// walk's slot stack is keyed by name. That covered `items.push(save)` and
    /// missed `self.items.push(save)` — the same element slot, on a struct
    /// FIELD rather than a local. This resolves the two receiver shapes whose
    /// declared type is written down somewhere:
    ///
    /// - a plain binding, from the slot stack, exactly as before;
    /// - `self`, from the enclosing method's key;
    /// - a field access, by resolving the object and then reading the field's
    ///   declared type off the struct — which nests, so `self.inner.items`
    ///   works without a case of its own.
    ///
    /// Everything else returns `None` and is checked exactly as it was before:
    /// an index (`buckets[i].push(save)`) or a method chain would need an
    /// element type or a return type rather than a written annotation, and
    /// inventing one is how a false positive gets in.
    ///
    /// A GENERIC struct's field resolves to its type PARAMETER — `Holder[T]`'s
    /// `item` is `T` — which is not an `FnType` and carries no generic
    /// arguments, so every check downstream is a silent no-op. That is the
    /// correct answer, not a miss: inside the method the parameter is unbound,
    /// and substituting the caller's argument is the receiver-side job
    /// `check_generic_param_slots` already does from the call site.
    fn receiver_declared_type(&self, expr: &Expr, w: &SubtypingWalk) -> Option<TypeExpr> {
        match &expr.kind {
            // `SelfValue`, NOT `Identifier("self")`. `self` has its own AST node
            // and never parses as an identifier, so the obvious
            // `Identifier(name) if name == "self"` arm is DEAD CODE that
            // compiles, passes review, and silently covers nothing — the same
            // trap B-2026-08-24-11 hit with `ArrayLiteral` vs
            // `PrefixCollectionLiteral`, and caught the same way: a local
            // field receiver fired while the `self` one next to it stayed
            // silent, from two source lines of identical shape.
            ExprKind::SelfValue => {
                let head = w.self_type.as_ref()?;
                Some(TypeExpr {
                    kind: TypeKind::Path(PathExpr {
                        segments: vec![head.clone()],
                        generic_args: None,
                        effect_args: None,
                        span: expr.span,
                    }),
                    span: expr.span,
                })
            }
            ExprKind::Identifier(name) => w.slot(name).cloned().map(peel_borrow),
            ExprKind::FieldAccess { object, field } => {
                let obj_ty = self.receiver_declared_type(object, w)?;
                let TypeKind::Path(p) = &obj_ty.kind else {
                    return None;
                };
                self.struct_field_type(p.segments.last()?, field)
                    .map(peel_borrow)
            }
            // `buckets[i].push(save)` — the receiver is a container ELEMENT,
            // and the element type is written down in the container's own
            // annotation.
            ExprKind::Index { object, .. } => {
                let obj_ty = self.receiver_declared_type(object, w)?;
                indexed_element_type(&obj_ty).map(peel_borrow)
            }
            // `hand_out().push(save)` — a CALL's result. The declared return
            // type is the annotation its author wrote, so it carries the
            // effect row like any other (B-2026-08-24-20).
            ExprKind::Call { callee, .. } => {
                let name = self.extract_callee_name(callee)?;
                self.callee_return_type(name).map(peel_borrow)
            }
            ExprKind::MethodCall { .. } => {
                let key = self.resolve_method_callee_key(expr)?;
                self.callee_return_type(key).map(peel_borrow)
            }
            _ => None,
        }
    }

    fn check_binding_annotation_subtyping(&mut self, ty: &TypeExpr, subject: &str, value: &Expr) {
        self.check_dyn_clause_slot(subject, value);
        let Some(slot_effects) = self.fn_annotation_slot_effects(ty) else {
            return;
        };
        let value_effects = self.get_arg_effects(value);

        // Sorted, not raw `HashSet` order: the rendered slot list is user-facing
        // text, and an unsorted set makes the message vary between runs of the
        // same binary once a slot declares two or more effects.
        let mut slot_str: Vec<String> = slot_effects.iter().map(effect_text).collect();
        slot_str.sort();
        let value_str: Vec<String> = value_effects
            .effects
            .iter()
            .filter(|te| !self.is_slot_transparent(&te.effect))
            .map(|te| effect_text(&te.effect))
            .collect();
        let offending_str: Vec<String> = value_effects
            .effects
            .iter()
            .filter(|te| {
                !self.is_slot_transparent(&te.effect) && !declared_admits(&slot_effects, &te.effect)
            })
            .map(|te| effect_text(&te.effect))
            .collect();

        for te in &value_effects.effects {
            if declared_admits(&slot_effects, &te.effect) || self.is_slot_transparent(&te.effect) {
                continue;
            }
            let effect_str = effect_text(&te.effect);
            let message = format!(
                "{} has effect {} not declared in slot `with {}`",
                subject,
                effect_str,
                slot_clause(&slot_str),
            );
            self.errors.push(EffectError {
                message,
                span: value.span,
                kind: EffectErrorKind::EffectSubtypeViolation,
                subtype_trace: Some(EffectSubtypeTrace {
                    slot_effects: slot_str.clone(),
                    argument_effects: value_str.clone(),
                    offending_effects: offending_str.clone(),
                    monomorphized_signature: None,
                }),
                replacement: None,
                undeclared: None,
                help: Some(slot_help(&effect_str, &slot_str)),
            });
        }
    }

    fn check_subtyping_in_expr(&mut self, expr: &Expr, w: &mut SubtypingWalk) {
        match &expr.kind {
            ExprKind::Call { callee, args } => {
                if let Some(cname) = self.extract_callee_name(callee) {
                    self.check_call_args_subtyping(cname, args, &expr.span, &[], w);
                    self.fit_spelled_args(cname, args, w);
                }
                // Recurse into callee and args
                self.check_subtyping_in_expr(callee, w);
                for arg in args {
                    self.check_subtyping_in_expr(&arg.value, w);
                }
            }
            ExprKind::Block(block) | ExprKind::Comptime(block) => {
                self.check_subtyping_in_block(block, w)
            }
            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                self.check_subtyping_in_expr(condition, w);
                self.check_subtyping_in_block(then_block, w);
                if let Some(e) = else_branch {
                    self.check_subtyping_in_expr(e, w);
                }
            }
            ExprKind::IfLet {
                value,
                then_block,
                else_branch,
                ..
            } => {
                self.check_subtyping_in_expr(value, w);
                self.check_subtyping_in_block(then_block, w);
                if let Some(e) = else_branch {
                    self.check_subtyping_in_expr(e, w);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.check_subtyping_in_expr(scrutinee, w);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.check_subtyping_in_expr(g, w);
                    }
                    self.check_subtyping_in_expr(&arm.body, w);
                }
            }
            ExprKind::While {
                condition, body, ..
            } => {
                self.check_subtyping_in_expr(condition, w);
                self.check_subtyping_in_block(body, w);
            }
            ExprKind::WhileLet { value, body, .. } => {
                self.check_subtyping_in_expr(value, w);
                self.check_subtyping_in_block(body, w);
            }
            ExprKind::For { iterable, body, .. } => {
                self.check_subtyping_in_expr(iterable, w);
                self.check_subtyping_in_block(body, w);
            }
            ExprKind::Loop { body, .. }
            | ExprKind::Unsafe(body)
            | ExprKind::Try(body)
            | ExprKind::Seq(body)
            | ExprKind::Par(body) => {
                self.check_subtyping_in_block(body, w);
            }
            ExprKind::LabeledBlock { body, .. } => self.check_subtyping_in_block(body, w),
            ExprKind::Lock { body, .. } => self.check_subtyping_in_block(body, w),
            ExprKind::Closure { body, .. } => self.check_subtyping_in_expr(body, w),
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                // Mirror the `Call` branch: resolve to `Type.method` via the
                // typechecker side-table and run the same per-arg Fn-slot
                // subtyping check. Without this, an effectful closure could
                // satisfy a method's pure `Fn()` slot whenever the enclosing
                // caller declared the effects.
                if let Some(callee_key) = self.resolve_method_callee_key(expr) {
                    // A position naming a variable the callee's `impl`
                    // declares is solved per receiver value instead.
                    // Only a callee with receiver-bound effect variables
                    // uses these inputs. Avoid rendering receiver chains
                    // (or resolving their declared type) just to discard them.
                    let (solved, in_own_impl) =
                        if self.impl_effect_var_positions.contains_key(&callee_key) {
                            let place = receiver_place(object);
                            let in_own_impl = matches!(
                                place.as_deref(),
                                Some(p) if p == "self" || p.starts_with("self.")
                            ) && w.self_type.as_deref()
                                == self.interner.resolve(callee_key).split('.').next();
                            let written = self.receiver_declared_type(object, w);
                            (
                                self.bind_receiver_vars(
                                    callee_key,
                                    place,
                                    written,
                                    in_own_impl,
                                    args,
                                    &mut w.instances,
                                ),
                                in_own_impl,
                            )
                        } else {
                            (Vec::new(), false)
                        };
                    self.check_call_args_subtyping(callee_key, args, &expr.span, &solved, w);
                    self.fit_spelled_args(callee_key, args, w);
                    // `bus.register(h)` adds `h` to what `bus` holds.
                    if let (ExprKind::Identifier(name), false) = (&object.kind, in_own_impl) {
                        if let Some(held) = self.bound_by_call(callee_key, args, w) {
                            self.note_held(name, held, w);
                        }
                    }
                }
                // The check above reads the slot off the CALLEE's parameter
                // list, which a baked stdlib method does not have. This one
                // reads it off the RECEIVER's own annotation instead, which is
                // where `v.push(save)`'s slot actually lives.
                let slot = self.receiver_declared_type(object, w).and_then(|ty| {
                    // Both slot checks return immediately for a non-generic
                    // path. Only name the receiver when a slot can exist.
                    if !matches!(&ty.kind, TypeKind::Path(p) if p.generic_args.is_some() && !p.segments.is_empty()) {
                        return None;
                    }
                    receiver_subject(object).map(|subject| (ty, subject))
                });
                if let Some((recv_ty, subject)) = slot {
                    self.check_stored_arg_slots(&recv_ty, &subject, method, args);
                    self.check_generic_param_slots(&recv_ty, &subject, method, args);
                }
                self.check_subtyping_in_expr(object, w);
                for arg in args {
                    self.check_subtyping_in_expr(&arg.value, w);
                }
            }
            ExprKind::Binary { left, right, .. } => {
                self.check_subtyping_in_expr(left, w);
                self.check_subtyping_in_expr(right, w);
            }
            ExprKind::Pipe { left, right } => {
                self.check_subtyping_in_expr(left, w);
                self.check_subtyping_in_expr(right, w);
            }
            ExprKind::Unary { operand, .. } => self.check_subtyping_in_expr(operand, w),
            // RETURN position (B-2026-08-24-1 case 3): the slot is the
            // enclosing function's declared return type. This is the shape
            // that hands another module a function value whose declared type
            // lies about it -- `pub fn get() -> Fn(i64) -> i64 { save }`.
            ExprKind::Return(Some(e)) => {
                if let Some(ret) = w.return_ty.clone() {
                    self.check_binding_annotation_subtyping(&ret, "returned value", e);
                    self.fit_spelled(&ret, "returned value".to_string(), e, w);
                }
                self.check_subtyping_in_expr(e, w)
            }
            ExprKind::Question(e) => self.check_subtyping_in_expr(e, w),
            ExprKind::Break { value: Some(e), .. } => self.check_subtyping_in_expr(e, w),
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                self.check_subtyping_in_expr(object, w)
            }
            ExprKind::Index { object, index } => {
                self.check_subtyping_in_expr(object, w);
                self.check_subtyping_in_expr(index, w);
            }
            ExprKind::Tuple(exprs) => {
                for e in exprs {
                    self.check_subtyping_in_expr(e, w);
                }
            }
            ExprKind::ArrayLiteral(elems) => {
                for e in elems {
                    self.check_subtyping_in_expr(e, w);
                }
            }
            ExprKind::RepeatLiteral { value, count, .. } => {
                self.check_subtyping_in_expr(value, w);
                self.check_subtyping_in_expr(count, w);
            }
            ExprKind::PrefixCollectionLiteral { items, .. } => {
                for e in items {
                    self.check_subtyping_in_expr(e, w);
                }
            }
            ExprKind::StructLiteral {
                path,
                fields,
                spread,
                ..
            } => {
                // STRUCT-LITERAL FIELD (B-2026-08-24-1 case 4): the slot is
                // the field's declared type. Looked up by the literal's own
                // path, which is the last path segment -- `mod::Holder { .. }`
                // and `Holder { .. }` name the same struct.
                for f in fields {
                    if let Some(field_ty) = path
                        .last()
                        .and_then(|sname| self.struct_field_type(sname, &f.name))
                    {
                        let subject = format!("field `{}`", f.name);
                        self.check_binding_annotation_subtyping(&field_ty, &subject, &f.value);
                        self.fit_spelled(&field_ty, subject, &f.value, w);
                    }
                    self.check_subtyping_in_expr(&f.value, w);
                }
                if let Some(s) = spread {
                    self.check_subtyping_in_expr(s, w);
                }
            }
            ExprKind::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    self.check_subtyping_in_expr(k, w);
                    self.check_subtyping_in_expr(v, w);
                }
            }
            ExprKind::Cast { expr: inner, .. } => self.check_subtyping_in_expr(inner, w),
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.check_subtyping_in_expr(s, w);
                }
                if let Some(e) = end {
                    self.check_subtyping_in_expr(e, w);
                }
            }
            ExprKind::NilCoalesce { left, right } => {
                self.check_subtyping_in_expr(left, w);
                self.check_subtyping_in_expr(right, w);
            }
            ExprKind::OptionalChain { object, args, .. } => {
                self.check_subtyping_in_expr(object, w);
                if let Some(args) = args {
                    for a in args {
                        self.check_subtyping_in_expr(&a.value, w);
                    }
                }
            }
            ExprKind::Providers { bindings, body } => {
                for b in bindings {
                    self.check_subtyping_in_expr(&b.value, w);
                }
                self.check_subtyping_in_block(body, w);
            }
            ExprKind::InterpolatedStringLit(parts) => {
                for p in parts {
                    if let ParsedInterpolationPart::Expr(e, _) = p {
                        self.check_subtyping_in_expr(e, w);
                    }
                }
            }
            // Leaf expressions — nothing to recurse into
            ExprKind::Identifier(_)
            | ExprKind::Path { .. }
            | ExprKind::SelfValue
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
            | ExprKind::Break { value: None, .. }
            | ExprKind::PipePlaceholder
            | ExprKind::OffsetOf { .. }
            | ExprKind::Error => {}
        }
    }
}

/// A function-type slot's clause as source writes it: `()` for the empty
/// clause, else the effects side by side (`reads(Clock) blocks`). Review-
/// thread ruling 2026-11-16 (B-2026-11-16-227).
fn slot_clause(slot: &[String]) -> String {
    if slot.is_empty() {
        "()".to_string()
    } else {
        slot.join(" ")
    }
}

/// E0404's help: the two edits that resolve a slot violation. Which one is
/// right depends on what the slot is for, so neither is applied.
fn slot_help(effect: &str, slot: &[String]) -> String {
    let mut widened = slot.to_vec();
    widened.push(effect.to_string());
    format!(
        "add `{effect}` to the slot's clause (`with {}`), or pass a function that does not perform it",
        widened.join(" ")
    )
}
