//! Vec / VecDeque mutation-method typechecking.
//!
//! Second slice of the `infer_method_call` decomposition
//! ([`docs/spikes/state-decomposition-codegen-methodcall.md`]). Holds the
//! element-slot-checking mutators on the built-in sequence types: `push`,
//! `insert`, `extend` / `extend_from_slice`, `pop` / `pop_back` /
//! `pop_front`, `remove` / `swap_remove`, `get_unchecked`, and `push_back` /
//! `push_front`.
//!
//! These exist as a dedicated surface because `Vec` is a built-in prelude
//! type with no impl block: without them the call falls through to the
//! generic arm and the argument is never checked against the element type
//! (round 12.46 / Step 4 — see the `push` block's own comment).
//!
//! The block order inside `try_vec_mutation_method` is load-bearing —
//! `infer_method_call` is a first-match-wins chain, so these guards keep the
//! exact relative order they had inline, and the function is called from the
//! same position in that chain.
//!
//! Lives in a sibling `impl<'a> super::TypeChecker<'a>` block.

use crate::ast::*;

use super::inference::{resolve_type_var_top, resolve_type_vars, unify_types};
use super::types::{type_display, IntSize, Type};
use super::{FixIt, TypeErrorKind};
use crate::token::Span;
use std::collections::HashMap;

impl<'a> super::TypeChecker<'a> {
    /// Type a mutation method on a `Vec` / `VecDeque` receiver.
    ///
    /// Returns `Some(ty)` when this surface claims `method` (including
    /// `Some(Type::Error)` when it claims the name but the call is
    /// ill-formed and a diagnostic has been emitted), and `None` when the
    /// name belongs to some later link in the `infer_method_call` chain.
    pub(super) fn try_vec_mutation_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        obj_ty: &Type,
    ) -> Option<Type> {
        // `Vec[T].push(item: T)` slot check (round 12.46 / Step 4). Vec is a
        // built-in prelude type with no impl block, so without this dispatch
        // `push` falls through to the silent `Type::Error` arm below and the
        // argument never gets checked against the element type. Routing the
        // single argument through `check_assignable(element, arg_ty, span)`
        // means a once-callable closure value flowing into a `Vec[Fn(...)]`
        // element slot triggers `OnceFnIntoFnSlot` via the same path Step 3
        // wired for parameter slots. Other Vec methods continue through the
        // historical fall-through to preserve existing test behavior — Step 5
        // can promote them when needed.
        if method == "push" && args.len() == 1 {
            let element_ty = match obj_ty {
                Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                    Some(args[0].clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                        Some(args[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(elem) = element_ty {
                // B-2026-08-08-5 — a `weak T` ELEMENT. The downgrade coercion
                // lives in `check_expr`, keyed on the EXPECTED type, so a site
                // that infers-then-compares never reaches it: that is why
                // `Vec[weak N].push(strong)` reported `expected 'weak N', found
                // 'N'` while the field store `c.parent = p` accepted the same
                // value.
                //
                // NARROWER THAN THE FIELD RULE, ON PURPOSE. A `weak` FIELD also
                // accepts `Option[T]` and `None`; the container store lowers
                // only a BARE strong handle, and admitting the `Option` form
                // here compiled a program that SEGFAULTED at runtime — the
                // typechecker must not admit what codegen does not implement,
                // which is the whole reason this is a hand-written gate rather
                // than a call to `check_expr`. Widening it is a codegen change
                // first and a typechecker change second.
                if let Type::Weak(referent) = &elem {
                    // B-2026-08-08-14 — record the store for the interpreter,
                    // which has no static element type of its own to consult.
                    // Keyed by the ARGUMENT's span rather than the call's: a
                    // method call shares its receiver's span here, so the call
                    // span is not unique to this push.
                    self.weak_elem_store_sites
                        .insert(crate::resolver::SpanKey::from_span(&args[0].value.span));
                    let actual = self.infer_expr(&args[0].value);
                    let ok = matches!(actual, Type::Error | Type::Never)
                        || super::types::types_compatible(&actual, referent);
                    if !ok {
                        self.type_error(
                            format!(
                                "cannot push a value of type '{}' into a `Vec[weak {}]`; \
                                 a container element takes a BARE `{}` handle, which is \
                                 downgraded on the way in. The `Option[{}]` / `None` forms a \
                                 `weak` FIELD accepts are not lowered for a container element \
                                 yet — bind the handle first and push that",
                                type_display(&actual),
                                type_display(referent),
                                type_display(referent),
                                type_display(referent),
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        self.record_expr_type(&args[0].value.span, &Type::Error);
                        return Some(Type::Unit);
                    }
                    self.record_expr_type(&args[0].value.span, &elem);
                    return Some(Type::Unit);
                }
                // An empty `[]`, `None`, `Ok(x)` / `Err(e)` / `Some(x)`, or
                // a `collect()` leaves a type parameter with nothing to solve
                // it when inferred alone, so it is checked against the slot,
                // as a `let` with an annotation checks it.
                let arg = &args[0].value;
                let open_value = self.element_arg_is_open(arg, &elem);
                // B-2026-10-18-42 — an `if` or `match` whose every value is an
                // unsuffixed number takes the element's type, as a bare
                // literal does: each literal is checked against it.
                let number_branches =
                    matches!(&arg.kind, ExprKind::If { .. } | ExprKind::Match { .. })
                        && matches!(&elem, Type::Int(_) | Type::UInt(_) | Type::Float(_))
                        && only_number_literals(arg);
                // B-2026-10-14-10 — a tuple literal into a slot with a `ref`
                // element (`Vec[(ref Node, i64)]`) is checked against it, so
                // a place element is lent rather than copied.
                let lends_into_tuple = self.cli_lint_overrides.strict_core
                    && matches!(&arg.kind, ExprKind::Tuple(_))
                    && matches!(
                        resolve_type_var_top(&elem, &self.env.substitutions),
                        Type::Tuple(slots) if slots.iter().any(|t| matches!(t, Type::Ref(_)))
                    );
                let arg_ty = if lends_into_tuple {
                    let slot = resolve_type_var_top(&elem, &self.env.substitutions);
                    self.check_expr(&args[0].value, &slot)
                } else if open_value && super::exprs::expectation_is_concrete(&elem) {
                    let checked = self.check_expr(&args[0].value, &elem);
                    // A closure checked against the slot has had its slot
                    // check there (E0235 for a once-callable one); the
                    // assignability check below would report it twice.
                    if matches!(args[0].value.kind, ExprKind::Closure { .. }) {
                        elem.clone()
                    } else {
                        checked
                    }
                } else if number_branches {
                    self.check_expr(&args[0].value, &elem);
                    elem.clone()
                } else {
                    let ty = self.infer_element_arg(&args[0].value, &elem);
                    // A pushed value whose type leaves a parameter unbound
                    // (a spawned closure's `Ok(..)`, whose `E` only the later
                    // `join` fixes) opens it as a variable a later use
                    // solves, as a `let` does (B-2026-11-06-11), rather than
                    // storing the bare parameter in the element type
                    // (B-2026-11-06-38).
                    self.open_unsolved_let_params(ty, &args[0].value)
                };
                // B-2026-08-08-2 — a `frozen` parameter reads as `ref T`; the
                // ownership pass decides whether this store is legal.
                let arg_ty = self.deref_frozen_param_arg(&args[0].value, arg_ty, &elem);
                self.note_arg_slot(&args[0].value, &arg_ty, &elem);
                // B-2026-08-14-1 — reject an implicit NARROWING into the
                // element slot. This gate is a hand-written slot check rather
                // than a `check_expr` (see the `weak` comment above for why),
                // and the narrowing rule rode on `check_expr`, so `Vec[u8]`
                // accepted a `300i64` with no diagnostic — while `Vec`'s OWN
                // index-assign, `v[i] = nsrc`, rejected it. Placed after the
                // `frozen` deref so a `ref T` argument compares peeled, which
                // is what the gate's own peel expects.
                self.check_int_widening_coercion(&args[0].value, &elem, &arg_ty);
                // B-2026-08-14-12 — the float-narrowing sibling. `push`
                // INFERS its argument and never reaches `check_expr`, so
                // without this the one position that escaped leg 1's
                // re-record would escape the gate too.
                self.check_float_narrowing_coercion(&args[0].value, &elem, &arg_ty);
                // B-2026-08-14-6 — the int-to-float sibling of the gate above.
                // This site hand-rolls its slot check rather than routing
                // through `check_expr`, so the generic recording boundary never
                // sees it and the interpreter left an `Int` in a `Vec[f64]`.
                self.record_float_coercion(&args[0].value, &elem, &arg_ty);
                // B-2026-09-03-20 — and the own-`Drop` partial-move sibling,
                // which escapes for the same structural reason those three do:
                // this site hand-rolls its slot check instead of routing
                // through `check_expr`, so every rule that hangs off a value
                // position has to be re-hung here by hand. `v.push(w.r)`
                // measured two `R` bodies with the second diverging
                // run-vs-build.
                // ASKED OF `arg_ty`, NOT `elem`, and that is load-bearing.
                // The `unify_types` below is what pins an unsolved element
                // typevar to the first push's value type, so at THIS point the
                // slot type of the ordinary `let mut v = Vec.new();` idiom is
                // still unresolved -- and an unresolved type is not `Copy`, so
                // asking `elem` rejected `v.push(w.n)` over an `i64` field of
                // an own-`Drop` struct while ACCEPTING the identical push into
                // an annotated `Vec[i64]`. `arg_ty` is the type of the value
                // actually being consumed, which is what the rule means to ask
                // about, so this makes the two spellings agree rather than
                // loosening either. The rule still fires on `v.push(w.r)`.
                //
                // A false positive introduced with this site in 0ae5836 and
                // found by B-2026-09-03-29's corpus sweep; B-2026-09-03-37.
                self.warn_partial_move_of_drop_struct(&args[0].value, &arg_ty);
                // B-2026-09-06-31 — the borrowed-root twin; `v.push(w.r)` is the
                // row's own cell and copies.
                //
                // B-2026-10-14-10 — a slot DECLARED `ref T` stores the view
                // itself: `v.push(c)` into a `Vec[ref Node]` copies a
                // reference (v2 core §1.1) and duplicates no `Node`, so the
                // lint's claim is false there.
                if !matches!(
                    resolve_type_var_top(&elem, &self.env.substitutions),
                    Type::Ref(_)
                ) {
                    self.warn_borrow_projection_copy(&args[0].value, &arg_ty);
                }
                // B-2026-10-14-28 — and pushing it twice moves nothing either.
                // B-2026-10-14-13 — and an owned local is lent, not moved.
                self.note_view_lent_into_ref(&args[0].value, &elem, true);
                // Unify so an unsolved element typevar bound to the
                // receiver (e.g. `let mut v = Vec.new(); v.push(x);`)
                // gets pinned to the first push's value type. Otherwise
                // the binding's `pattern_binding_inner_types` entry
                // stays unresolved and codegen registers `i64` instead
                // of the right LLVM element type.
                unify_types(
                    &elem,
                    &arg_ty,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                );
                // Resolve BOTH sides through the substitutions the unify
                // just populated, so the assignability check doesn't
                // compare against a stale typevar. `resolve_type_var_top`
                // only reaches the TOP level — enough for the scalar case
                // (`let mut v = Vec.new(); v.push(5)` pins the receiver's
                // element var), but NOT for an empty container constructor
                // in argument position: `out.push(Vec.new())` with
                // `out: Vec[Vec[i64]]` unifies `Vec[i64]` with `Vec[?T0]`
                // (binding `?T0 = i64`), yet the arg's NESTED `?T0` stayed
                // unresolved and reported a spurious `Vec[i64]` vs
                // `Vec[?T0]` mismatch (B-2026-07-11-10). Deep-resolving the
                // arg makes the empty-constructor push infer without the
                // `let empty: Vec[i64] = Vec.new()` annotation.
                let no_names = HashMap::new();
                let no_const_names = HashMap::new();
                let resolved_elem = resolve_type_vars(
                    &elem,
                    &self.env.substitutions,
                    &no_names,
                    &self.env.const_substitutions,
                    &no_const_names,
                );
                let resolved_arg = resolve_type_vars(
                    &arg_ty,
                    &self.env.substitutions,
                    &no_names,
                    &self.env.const_substitutions,
                    &no_const_names,
                );
                self.check_assignable(&resolved_elem, &resolved_arg, args[0].value.span);
                // B-2026-08-02-12 — the arg was INFERRED, so an inference-
                // driven collection constructor (`v.push(Map.new())`) recorded
                // `Map[?K, ?V]` in `expr_types` BEFORE the unify above bound
                // the vars; lowering renders those vars as `Error` TypeExprs
                // and codegen's expression-position `Map.new()` handle
                // construction then built the handle with an i64 key default —
                // wrong key size/hash for a `Map[String, _]` (silent lookup
                // MISses + a key-buffer leak at map free). Re-record the
                // ctor arg's entry with the RESOLVED type so the span-keyed
                // table codegen consults carries the concrete K/V.
                self.rerecord_resolved_ctor_arg(&args[0].value, &resolved_arg);
                // B-2026-08-14-11 — the pushed ARGUMENT is inferred here, not
                // checked, so `check_expr`'s narrow-float literal re-record
                // never sees it: `Vec[f32].push(0.1)` left the literal typed
                // `f64` and the interpreter stored the full double. Same
                // re-record, applied where the element type is in hand.
                self.record_narrow_float_literal(&args[0].value, &resolved_elem);
                return Some(Type::Unit);
            }
        }
        // `Vec[T].insert(idx: i64, value: T) -> ()` — shift the tail up and
        // place `value` at `idx` (`idx == len` appends). Sibling of `push`
        // (same element-var unification so `let mut v = Vec.new(); v.insert(0,
        // x)` pins the element type) and `remove` (arg 0 is the i64 index).
        //
        // (See `rerecord_resolved_ctor_arg` in the push arm above for why the
        // ctor-shaped value arg's expr-type entry is re-recorded post-unify.)
        if method == "insert" && args.len() == 2 {
            let element_ty = match obj_ty {
                Type::Named { name, args }
                    if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                {
                    Some(args[0].clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args }
                        if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                    {
                        Some(args[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(elem) = element_ty {
                let idx_ty = self.infer_expr(&args[0].value);
                self.check_i64_arg(&args[0].value, &idx_ty);
                let val_ty = self.store_element_arg(&args[1].value, &elem);
                // An owned local inserted into a `ref` slot is lent, as
                // `push` lends it (v2 core §5.3; B-2026-11-02-27).
                self.note_view_lent_into_ref(&args[1].value, &elem, true);
                unify_types(
                    &elem,
                    &val_ty,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                );
                let no_names = HashMap::new();
                let no_const_names = HashMap::new();
                let resolved_elem = resolve_type_vars(
                    &elem,
                    &self.env.substitutions,
                    &no_names,
                    &self.env.const_substitutions,
                    &no_const_names,
                );
                let resolved_arg = resolve_type_vars(
                    &val_ty,
                    &self.env.substitutions,
                    &no_names,
                    &self.env.const_substitutions,
                    &no_const_names,
                );
                self.check_assignable(&resolved_elem, &resolved_arg, args[1].value.span);
                self.note_arg_slot(&args[1].value, &resolved_arg, &resolved_elem);
                // Ctor-shaped value arg: re-record resolved (B-2026-08-02-12,
                // see the push arm).
                self.rerecord_resolved_ctor_arg(&args[1].value, &resolved_arg);
                return Some(Type::Unit);
            }
        }

        // `Vec[T].extend_from_slice(other)` — `other` may be
        // `Slice[T]`, `Vec[T]`, or `Array[T, N]`. We unify the
        // receiver's element type with the source's element type so
        // that an unsolved typevar on the receiver (e.g. `let mut v =
        // Vec.new(); v.extend_from_slice(other);`) gets pinned to the
        // source's element type, mirroring `push`'s behavior.
        if matches!(method, "extend_from_slice" | "extend") && args.len() == 1 {
            // A `VecDeque` takes `extend` too, not `extend_from_slice`
            // (collections.md, B-2026-10-26-18).
            let seq = |name: &str| name == "Vec" || (name == "VecDeque" && method == "extend");
            let element_ty = match obj_ty {
                Type::Named { name, args } if seq(name) && args.len() == 1 => Some(args[0].clone()),
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args } if seq(name) && args.len() == 1 => {
                        Some(args[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(elem) = element_ty {
                let arg_ty = self.infer_expr(&args[0].value);
                // B-2026-10-19-33 — `extend` consumes its argument, so a
                // borrowed collection (a bare `Vec[T]` parameter, D5) cannot
                // be handed to it, as it cannot be to `push`.
                if method == "extend" && self.cli_lint_overrides.strict_core {
                    if let Type::Ref(inner) | Type::MutRef(inner) = &arg_ty {
                        if self.type_cannot_leave_a_borrowed_place(inner) {
                            self.reject_extend_from_a_borrow(&args[0].value, inner);
                            return Some(Type::Unit);
                        }
                    }
                }
                // Peel one layer of Ref/MutRef from the source — the
                // arg may arrive as `ref Slice[T]` / `ref Vec[T]` /
                // `mut Slice[T]` depending on the call site.
                let arg_inner = match &arg_ty {
                    Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
                    other => other.clone(),
                };
                let src_elem = match &arg_inner {
                    Type::Named { name, args }
                        if (name == "Slice" || name == "Vec") && args.len() == 1 =>
                    {
                        Some(args[0].clone())
                    }
                    // A structural `Type::Slice { element }` source — what
                    // `String.bytes()` / `Vec.as_slice()` / a `v.slice(a, b)`
                    // view produce (the byte-slice shape, distinct from the
                    // `Type::Named { name: "Slice" }` spelling). Both backends
                    // already accept a 2-field slice source
                    // (`vec_method.rs`); without this arm the call fell through
                    // to the silent prelude Error-typing (part of
                    // B-2026-07-17-12) — e.g. `buf.extend_from_slice(s.bytes())`
                    // typed as `Type::Error` instead of `()`.
                    Type::Slice { element, .. } => Some((**element).clone()),
                    Type::Array { element, .. } => Some((**element).clone()),
                    // `extend` takes any owned iterable (docs/library/
                    // collections.md: `fn extend[I: IntoIterator[Item = T]]`):
                    // an iterator chain, a range, or another collection,
                    // whose items are the elements (B-2026-10-13-19).
                    // `extend_from_slice` stays slice-shaped.
                    _ if method == "extend"
                        && !matches!(arg_ty, Type::Ref(_) | Type::MutRef(_)) =>
                    {
                        self.extend_item_type(&arg_inner)
                    }
                    _ => None,
                };
                if let Some(src) = src_elem {
                    // A collection of references takes the references a
                    // source lends, and none of the values an owned source
                    // would hand over (below).
                    let to_refs = matches!(
                        resolve_type_var_top(&elem, &self.env.substitutions),
                        Type::Ref(_)
                    );
                    if method == "extend" && !to_refs {
                        // Items a `.iter()` lends would move out of their
                        // collection, as for `collect`.
                        self.check_core_collect_lent(&args[0].value, "extend");
                    }
                    if to_refs
                        && self.cli_lint_overrides.strict_core
                        && self.reject_owned_items_into_refs(obj_ty, &arg_ty, &src, &args[0].value)
                    {
                        return Some(Type::Unit);
                    }
                    unify_types(
                        &elem,
                        &src,
                        &mut self.env.substitutions,
                        &mut self.env.const_substitutions,
                    );
                    let resolved_elem = resolve_type_var_top(&elem, &self.env.substitutions);
                    let resolved_src = resolve_type_var_top(&src, &self.env.substitutions);
                    // A literal of string literals takes `Str` from the
                    // receiver's element (B-2026-10-20-6).
                    let as_vec = |t: &Type| Type::Named {
                        name: "Vec".into(),
                        args: vec![t.clone()],
                    };
                    if resolved_elem != resolved_src
                        && self.retype_literal(
                            &as_vec(&resolved_elem),
                            &arg_inner,
                            args[0].value.span,
                        )
                    {
                        return Some(Type::Unit);
                    }
                    self.check_assignable(&resolved_elem, &resolved_src, args[0].value.span);
                    if method == "extend_from_slice" {
                        self.require_value_clone(
                            "extend_from_slice",
                            &resolved_elem,
                            &args[0].value.span,
                        );
                    }
                    return Some(Type::Unit);
                }
                if method == "extend" && !matches!(arg_inner, Type::Error) {
                    // Name the argument, not the method: `extend` exists, and
                    // what it refuses is this source.
                    self.type_error(
                        format!(
                            "`extend` takes an owned iterable of `{}` (a `Vec`, an iterator, \
                             a range or another collection); `{}` is not one",
                            type_display(&resolve_type_var_top(&elem, &self.env.substitutions)),
                            type_display(&arg_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Some(Type::Unit);
                }
            }
        }

        // `Vec[T].pop()` / `Vec[T].pop_back()` and `VecDeque[T]`'s
        // `pop_front` / `pop_back` all return `Option[T]` per design.md.
        // The codegen-side pop arm builds an `Option[T]` aggregate via
        // multi-word payload words (commit 76263d1); without the
        // typechecker recording the return type, an unannotated
        // `match q.pop_front() { Some(node) => ... }` infers scrutinee
        // type `Error` and pattern bindings lose their tuple types,
        // breaking the `Some(node) => let (a, b) = node` shape's
        // tuple-binding reconstitution in codegen.
        if matches!(method, "pop" | "pop_back" | "pop_front") && args.is_empty() {
            let element_ty = match obj_ty {
                Type::Named { name, args }
                    if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                {
                    Some(args[0].clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args }
                        if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                    {
                        Some(args[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(elem) = element_ty {
                // Resolve typevars so a `let mut q = VecDeque.new(); q.push(x);
                // let _ = q.pop_front();` round-trips the element type — without
                // this, `?T` solved by `push` stays unresolved in the
                // `Option[?T]` return, and downstream `Some(x)` bindings lose
                // the surface type they need for codegen routing.
                let resolved = resolve_type_var_top(&elem, &self.env.substitutions);
                return Some(Type::Named {
                    name: "Option".to_string(),
                    args: vec![resolved],
                });
            }
        }

        // `Vec[T].remove(idx: i64) -> T` — remove the element at `idx`,
        // shift the tail down by one, return the removed value. v1
        // matches Rust's contract: idx out-of-bounds is UB (no bounds
        // check, no graceful Option). Callers ensure idx < len (the
        // backend TODO API kata's DELETE handler at
        // `kara-katas/backend/todo-api/main.kara` finds the index via
        // `find_index_by_id` first, then removes — the index is
        // known-good at the call). Mirrors the pop_front shape but
        // at an arbitrary index instead of 0.
        if matches!(method, "remove" | "swap_remove") && args.len() == 1 {
            let element_ty = match obj_ty {
                Type::Named { name, args }
                    if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                {
                    Some(args[0].clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args }
                        if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                    {
                        Some(args[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(elem) = element_ty {
                let arg_ty = self.infer_expr(&args[0].value);
                self.check_i64_arg(&args[0].value, &arg_ty);
                return Some(resolve_type_var_top(&elem, &self.env.substitutions));
            }
        }

        // `Vec[T].drain(r: Range[i64]) -> VecIntoIter[T]` (B-2026-11-04-77):
        // the body is library source (`collections.kara`); this arm types
        // the call the same way where that source is not loaded. The Rust
        // spellings (`a..`, `..b`, `a..=b`) were answered with a fix-it in
        // `drain_range_spelling` before this arm is reached.
        if method == "drain" && args.len() == 1 {
            let elem = match obj_ty {
                Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                    Some(args[0].clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                        Some(args[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(elem) = elem {
                let want = Type::Named {
                    name: "Range".to_string(),
                    args: vec![Type::Int(IntSize::I64)],
                };
                let arg_ty = self.infer_expr(&args[0].value);
                self.check_assignable(&want, &arg_ty, args[0].value.span);
                return Some(Type::Named {
                    name: "VecIntoIter".to_string(),
                    args: vec![resolve_type_var_top(&elem, &self.env.substitutions)],
                });
            }
        }

        // `Vec[T].get_unchecked(i: i64) -> ref T` — unsafe direct-index read,
        // a view of the element as `Slice[T]`'s is (design.md § Bounds checks
        // and `get_unchecked`; by value until B-2026-11-14-37).
        // Skips the bounds check that `vec[i]` and `Vec.get(i)` emit; UB on
        // out-of-range index. Must be called inside `unsafe { ... }`; the
        // enforcement is hardcoded in `unsafe_lint::build_unsafe_fn_registry`
        // (the built-in equivalent of marking an impl-method `unsafe fn`).
        // Counterpart to the deferred `Slice.get_unchecked` plan at
        // `phase-7-codegen.md:481`; surfaced as the perf lever for the
        // bounds-check tax measured on kata #5 (see `wip-kata5-perf.md`).
        if method == "get_unchecked" && args.len() == 1 {
            // Bare `Slice[T]` receivers dispatch earlier via
            // `infer_slice_method`; this arm covers `Vec[T]` and
            // `ref`/`mut ref` of Vec/Slice.
            // Accepts `Vec[T]` and `Slice[T]` (and `ref`/`mut ref` of either),
            // returning `ref T`, a view of the element. The `Slice.get_unchecked` escape mirrors
            // the landed `Vec.get_unchecked` so a `Slice[T]` / `mut Slice[T]`
            // param can skip the bounds check the source-level dominator pass
            // can't reach (e.g. KMP's `needle[j]`, where `j` rewinds via the
            // LPS table — provably in-range, not compiler-provable). See
            // phase-7-codegen.md § BCE table-range tier.
            // `Slice[T]` reaches here as either `Type::Slice { element }` (slice
            // expressions / coercions) or `Type::Named { name: "Slice" }`
            // (declared params) — match both, plus `Vec[T]`, through one
            // optional layer of `ref`/`mut ref`.
            fn get_unchecked_elem(t: &Type) -> Option<Type> {
                match t {
                    Type::Named { name, args }
                        if (name == "Vec" || name == "Slice") && args.len() == 1 =>
                    {
                        Some(args[0].clone())
                    }
                    Type::Slice { element, .. } => Some((**element).clone()),
                    _ => None,
                }
            }
            let element_ty = match obj_ty {
                Type::Ref(inner) | Type::MutRef(inner) => get_unchecked_elem(inner.as_ref()),
                other => get_unchecked_elem(other),
            };
            if let Some(elem) = element_ty {
                let arg_ty = self.infer_expr(&args[0].value);
                self.check_i64_arg(&args[0].value, &arg_ty);
                return Some(Type::Ref(Box::new(resolve_type_var_top(
                    &elem,
                    &self.env.substitutions,
                ))));
            }
        }

        // `VecDeque[T].push_back(item)` / `push_front(item)` — slot
        // check sibling to `Vec.push`. Returns `Type::Unit`.
        if matches!(method, "push_back" | "push_front") && args.len() == 1 {
            let element_ty = match obj_ty {
                Type::Named { name, args }
                    if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                {
                    Some(args[0].clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args }
                        if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                    {
                        Some(args[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(elem) = element_ty {
                let arg_ty = self.store_element_arg(&args[0].value, &elem);
                // An owned local pushed into a `ref` slot is lent, as `push`
                // lends it (v2 core §5.3; B-2026-11-02-27).
                self.note_view_lent_into_ref(&args[0].value, &elem, true);
                // Mirror the unification in the `Vec.push` arm above so an
                // unsolved receiver-element typevar gets pinned to the first
                // pushed value type.
                unify_types(
                    &elem,
                    &arg_ty,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                );
                let resolved_elem = resolve_type_var_top(&elem, &self.env.substitutions);
                // Deep-resolve the ARG side too before the assignability
                // check — `dq.push_back(Map.new())` unifies the ctor's fresh
                // `?K/?V` against the element type, but the recorded
                // `arg_ty` snapshot still carries the vars and was rejected
                // as `expected 'Map<String, i64>', found 'Map<?T0, ?T1>'`
                // (the push arm's B-2026-07-11-10 fix, mirrored here as part
                // of B-2026-08-02-12).
                let no_names = HashMap::new();
                let no_const_names = HashMap::new();
                let deep_resolved_arg = resolve_type_vars(
                    &arg_ty,
                    &self.env.substitutions,
                    &no_names,
                    &self.env.const_substitutions,
                    &no_const_names,
                );
                self.check_assignable(&resolved_elem, &deep_resolved_arg, args[0].value.span);
                // Ctor-shaped arg: re-record resolved (B-2026-08-02-12, see
                // the push arm).
                self.rerecord_resolved_ctor_arg(&args[0].value, &deep_resolved_arg);
                return Some(Type::Unit);
            }
        }
        None
    }

    /// The value `insert`, `push_back` or `push_front` stores: an open one
    /// ([`Self::element_arg_is_open`]) is checked against the slot, as
    /// `push` checks it; anything else is inferred and the caller checks it
    /// (B-2026-11-26-9).
    fn store_element_arg(&mut self, arg: &Expr, elem: &Type) -> Type {
        if self.element_arg_is_open(arg, elem) && super::exprs::expectation_is_concrete(elem) {
            let checked = self.check_expr(arg, elem);
            // A closure checked against the slot has had its slot check
            // there, as in `push`.
            if matches!(arg.kind, ExprKind::Closure { .. }) {
                elem.clone()
            } else {
                checked
            }
        } else {
            self.infer_element_arg(arg, elem)
        }
    }

    /// Whether a value stored into a sequence slot of type `elem` leaves a
    /// type parameter (or a literal) that only the slot can fix, so it is
    /// checked against the slot, as a `let` with an annotation checks it.
    /// `push`, `insert`, `push_back` and `push_front` all ask it: the last
    /// three once inferred such a value alone, so `v.insert(0, it.collect())`
    /// reached lowering with its target unsolved (B-2026-11-26-9).
    fn element_arg_is_open(&self, arg: &Expr, elem: &Type) -> bool {
        let ctor = |name: &str| matches!(name, "Ok" | "Err" | "Some" | "None");
        match &arg.kind {
            ExprKind::ArrayLiteral(es) => {
                es.is_empty()
                    && (matches!(
                        elem,
                        Type::Named { name, .. } if name == "Vec" || name == "VecDeque"
                    ) || matches!(elem, Type::Array { .. }))
            }
            ExprKind::Identifier(n) => n == "None",
            // A closure into a function-typed element takes its
            // parameter types from the element, as a closure passed
            // for a function parameter does (`ops.push(|x, n| x + n)`
            // on a `Vec[Fn(i64, i64) -> i64]`, kata 2059). Only a
            // closure with an unannotated parameter needs it; the
            // rest keep the inferred path, whose slot check still
            // refuses a once-callable closure in a `Fn` slot (E0235).
            ExprKind::Closure { params, .. } => {
                params.iter().any(|p| p.ty.is_none())
                    && matches!(
                        resolve_type_var_top(elem, &self.env.substitutions),
                        Type::Function { .. }
                    )
            }
            // A literal into a `Str` slot is a `Str` (B-2026-10-14-68).
            ExprKind::StringLit(_) => {
                super::exprs::is_str_view(&resolve_type_var_top(elem, &self.env.substitutions))
            }
            // A constructor whose literal arguments the slot types,
            // `Vec.filled(n, 0)` into a `Vec[Vec[u64]]`
            // (B-2026-10-29-24).
            // B-2026-11-18-50 — and a user enum's variant, whose
            // payload's borrowed number the slot copies in.
            ExprKind::Call { callee, .. } if self.callee_is_variant_constructor(callee) => true,
            ExprKind::Call { callee, .. } => match &callee.kind {
                ExprKind::Identifier(n) => ctor(n),
                ExprKind::Path { segments, .. } => {
                    segments.last().is_some_and(|n| ctor(n))
                        || super::exprs::ctor_with_literal_args(arg)
                }
                _ => false,
            },
            // B-2026-11-18-50 — a generic struct (or struct-shaped
            // variant) literal takes its parameters from the slot, as
            // under an annotated `let`: `Reverse { value: x }` into a
            // `Vec[Reverse[i32]]` with `x: ref i32`.
            ExprKind::StructLiteral { .. } => true,
            // The library's `collect` (on the MIR pipeline) is
            // generic in its target; the legacy one makes a `Vec`.
            // And `[1, 2].to_vec()`, whose list literal the slot types as
            // an annotated `let` or a function's parameter does: into a
            // `Vec[Vec[i32]]` it builds a `Vec[i32]` (B-2026-11-26-6).
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                (self.library_methods_from_source && method == "collect" && args.is_empty())
                    || (method == "to_vec"
                        && args.is_empty()
                        && matches!(&object.kind, ExprKind::ArrayLiteral(es) if !es.is_empty()))
            }
            // B-2026-10-14-19 — and a tuple literal holding one.
            ExprKind::Tuple(es) => {
                (self.library_methods_from_source
                    && matches!(elem, Type::Tuple(_))
                    && es.iter().any(super::exprs::is_bare_collect))
                    // design.md § `dyn Trait`: an element coerces
                    // into its `dyn` slot (`(path, Hello {})` into a
                    // `Vec[(String, dyn Handler)]`).
                    || super::exprs::tuple_has_dyn_slot(&resolve_type_var_top(
                        elem,
                        &self.env.substitutions,
                    ))
                    // And one holding `Some(x)`, `Ok(x)` or `Err(x)`,
                    // checked against its slot as one pushed alone
                    // is, so a borrowed `x` is copied in:
                    // `below.push((r, Some(node)))` into a
                    // `Vec[(Node, Option[Node])]` (kata 1660).
                    || (matches!(
                        resolve_type_var_top(elem, &self.env.substitutions),
                        Type::Tuple(ref slots) if slots.len() == es.len()
                    ) && es.iter().any(|e| match &e.kind {
                        ExprKind::Call { callee, .. } => matches!(
                            &callee.kind,
                            ExprKind::Identifier(n) if matches!(n.as_str(), "Some" | "Ok" | "Err")
                        // Or a constructor whose literal arguments
                        // the slot types, as one pushed alone is:
                        // `(Vec.filled(n, 20000), 1, 2)` into a
                        // `Vec[(Vec[i32], i32, i32)]` (kata 1803,
                        // B-2026-11-26-86).
                        ) || super::exprs::ctor_with_literal_args(e),
                        _ => false,
                    }))
            }
            _ => false,
        }
    }

    /// A bare `collect()` on the MIR pipeline names no target of its own, so
    /// a set or map slot it fills decides it, as `Vec.push`'s slot does
    /// (`all.insert(d.iter().collect())` on a `Set[String]`, kata 1850):
    /// inferred alone it left `collect`'s `C` with no callee, and the MIR
    /// builder refused the call.
    fn bare_library_collect(&self, arg: &Expr) -> bool {
        self.library_methods_from_source && super::exprs::is_bare_collect(arg)
    }

    /// An argument for a container's element slot. A list literal follows
    /// the element type, as at a `let` annotation (B-2026-10-19-32): `[3]`
    /// into a `Vec[u64]` element builds a `Vec[u64]`, and `[0, 1]` into an
    /// `Array[i64, 2]` element builds the array. Anything else is inferred,
    /// and the caller checks it against the slot; a tuple literal's elements
    /// are range-checked against theirs first.
    /// A needle a table only reads (`s.contains(x)`, `m.get(k)`): `None` and
    /// its kin are checked against the element, as [`is_open_value`] says;
    /// anything else is inferred, so a borrowed needle stays borrowed.
    pub(super) fn infer_probe_arg(&mut self, arg: &Expr, elem: &Type) -> Type {
        let slot = resolve_type_var_top(elem, &self.env.substitutions);
        if (is_open_value(arg) || self.bare_library_collect(arg))
            && super::exprs::expectation_is_concrete(&slot)
        {
            return self.check_expr(arg, &slot);
        }
        let ty = self.infer_needle(arg, &slot);
        // A tuple literal's numbers are checked against the key's slots as
        // a pushed tuple's are: `s.contains((city, next))` with `city: i64`
        // on a `Set[(i32, i32)]` narrowed `city` unchecked, and the lookup
        // read it as an `i32` (kata 1466, B-2026-11-26-85).
        if matches!(arg.kind, ExprKind::Tuple(_)) {
            let slot = self.resolve_deep(&slot);
            if matches!(slot, Type::Tuple(_)) {
                self.check_tuple_literal_element(arg, &slot, &ty);
            }
        }
        ty
    }

    pub(super) fn infer_element_arg(&mut self, arg: &Expr, elem: &Type) -> Type {
        let literal = matches!(
            &arg.kind,
            ExprKind::ArrayLiteral(es) if !es.is_empty()
        ) || matches!(
            &arg.kind,
            ExprKind::PrefixCollectionLiteral { .. } | ExprKind::RepeatLiteral { .. }
        ) || matches!(
            // A tuple literal holding one (B-2026-10-23-7).
            &arg.kind,
            ExprKind::Tuple(es) if es.iter().any(super::exprs::is_collection_literal)
        ) || matches!(
            // `.into()` takes its target from the slot, as under an annotated
            // `let` (`v.push("mn".into())` on a `Vec[String]`; B-2026-11-19-4).
            &arg.kind,
            ExprKind::MethodCall { method, args, .. } if method == "into" && args.is_empty()
        ) || (
            // An `if` or `match` whose branches end in list literals takes
            // the slot into each branch, as under an annotated `let`:
            // `qs.push(match s { 0 => [a, b], _ => [b, a] })` on a
            // `Vec[Array[i64, 2]]` (kata 2536, B-2026-12-02-10).
            matches!(
                arg.kind,
                ExprKind::If { .. } | ExprKind::IfLet { .. } | ExprKind::Match { .. }
            ) && branch_ends_in_list_literal(arg)
        );
        let slot = resolve_type_var_top(elem, &self.env.substitutions);
        // A cast to the element type is a widening the slot makes itself,
        // `v.push(x as i64)` with `x: i32`, which `lossless_cast` says as it
        // does for an argument (kata 1136, B-2026-11-12-5).
        if matches!(arg.kind, ExprKind::Cast { .. }) && super::exprs::expectation_is_concrete(&slot)
        {
            self.pending_cast_expected
                .push((crate::resolver::SpanKey::from_span(&arg.span), slot.clone()));
        }
        if (literal || is_open_value(arg) || self.bare_library_collect(arg))
            && super::exprs::expectation_is_concrete(&slot)
        {
            return self.check_expr(arg, &slot);
        }
        // A bare parameter, or a binding out of one, pushed into an owned
        // element slot gives away a borrow: the same message and `own` fix
        // as returning it (D5, core-semantics §4.1; B-2026-10-24-19).
        if super::exprs::expectation_is_concrete(&slot) {
            if let Some(ty) = self.d5_give_away(arg, &slot) {
                return ty;
            }
            // The same inside a tuple literal: `v.push((t, value))` gives
            // `value` away into the tuple's slot (B-2026-10-24-30).
            if let (ExprKind::Tuple(es), Type::Tuple(slots)) = (&arg.kind, &slot) {
                if es.len() == slots.len() && es.iter().any(|e| self.names_a_d5_borrow(e)) {
                    let tys: Vec<Type> = es
                        .iter()
                        .zip(slots)
                        .map(|(e, s)| match self.d5_give_away(e, s) {
                            Some(t) => t,
                            None => self.infer_expr(e),
                        })
                        .collect();
                    let ty = Type::Tuple(tys);
                    self.record_expr_type(&arg.span, &ty);
                    self.record_node_type(arg.id, &ty);
                    self.check_tuple_literal_element(arg, &slot, &ty);
                    return ty;
                }
            }
        }
        // A pushed literal is open for the element type to fix
        // (B-2026-11-07-3), and so is each number in a tuple pushed into a
        // tuple slot, for the slot to fix below (B-2026-11-12-1).
        let tuple_into_tuple =
            matches!(arg.kind, ExprKind::Tuple(_)) && matches!(slot, Type::Tuple(_));
        let mut ty = if matches!(slot, Type::TypeVar(_)) || tuple_into_tuple {
            self.infer_element_open(arg)
        } else {
            self.infer_expr_open(arg)
        };
        // A tuple literal is an argument for each of its elements: an open
        // number among them takes its slot's type, as one pushed alone does
        // (`q.push((x, 1))` into a `Vec[(i32, i32)]` with `let x = 0`).
        if tuple_into_tuple {
            self.fix_tuple_literal_slots(&ty, &slot);
        }
        // One the element type cannot take (a `Vec[T]`'s `T`) keeps its
        // default, as it had before, and is judged against the slot as that.
        if self.unbound_literal_var(&ty).is_some()
            && !matches!(slot, Type::TypeVar(_))
            && !unify_types(
                &ty,
                &slot,
                &mut self.env.substitutions,
                &mut self.env.const_substitutions,
            )
        {
            ty = self.settle_literals(&ty);
            self.record_expr_type(&arg.span, &ty);
            self.record_node_type(arg.id, &ty);
        }
        // A tuple literal's elements meet their slots (B-2026-10-24-17).
        if matches!(arg.kind, ExprKind::Tuple(_)) {
            self.check_tuple_literal_element(arg, &slot, &ty);
        }
        // An unannotated collection's element takes a `Copy` reference's
        // value, before the slot is read as `ref T` (design.md §8,
        // B-2026-11-08-19).
        self.solve_collection_var_by_value(elem, &ty);
        ty
    }

    /// Unify each open literal variable inside a tuple value's type with
    /// the number type at the same place in its slot, through nested
    /// tuples. Only those positions: a concrete element is left for the
    /// slot check to judge, so a mismatch elsewhere binds nothing here. A
    /// `ref` to an open number (a `for` element's) is copied into its slot,
    /// so the number under it takes the slot's type.
    pub(super) fn fix_tuple_literal_slots(&mut self, ty: &Type, slot: &Type) {
        let ty = match resolve_type_var_top(ty, &self.env.substitutions) {
            Type::Ref(inner) | Type::MutRef(inner) => *inner,
            t => t,
        };
        let ty = resolve_type_var_top(&ty, &self.env.substitutions);
        let slot = resolve_type_var_top(slot, &self.env.substitutions);
        match (&ty, &slot) {
            (Type::Tuple(tys), Type::Tuple(slots)) if tys.len() == slots.len() => {
                for (t, s) in tys.iter().zip(slots) {
                    self.fix_tuple_literal_slots(t, s);
                }
            }
            (_, Type::Int(_) | Type::UInt(_) | Type::Float(_))
                if self.unbound_literal_var(&ty).is_some() =>
            {
                unify_types(
                    &ty,
                    &slot,
                    &mut self.env.substitutions,
                    &mut self.env.const_substitutions,
                );
            }
            _ => {}
        }
    }

    /// The item type of an owned `extend` source that is not slice-shaped:
    /// an iterator chain (`v.iter().cloned()`), a range, a library
    /// collection (`Set`, `VecDeque`, a map's `(K, V)` entries), or a type
    /// with its own `Iterator` impl. `None` when the source is none of those.
    /// `v.extend(rest)` with `rest` borrowed: refused, with `.clone()` as the
    /// fix where the collection can be copied (B-2026-10-19-33).
    /// `push_front` / `push_back` / `pop_front` / `pop_back` are
    /// `VecDeque[T]`'s, and collections.md gives `Vec[T]` none of them
    /// (B-2026-10-22-48). On v2 a `Vec` receiver is refused by name: the back
    /// pair is fixed to `push` / `pop`, and the front pair is pointed at
    /// `insert(0, x)` / `remove(0)` or a `VecDeque`. Legacy keeps accepting
    /// them, as its backends run them.
    pub(super) fn reject_deque_method_on_vec(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        obj_ty: &Type,
    ) -> Option<Type> {
        if !self.library_methods_from_source
            || !matches!(
                method,
                "push_front" | "push_back" | "pop_front" | "pop_back"
            )
        {
            return None;
        }
        let is_vec = |t: &Type| matches!(t, Type::Named { name, .. } if name == "Vec");
        let is_vec = match obj_ty {
            Type::Ref(inner) | Type::MutRef(inner) => is_vec(inner),
            t => is_vec(t),
        };
        if !is_vec {
            return None;
        }
        for arg in args {
            self.infer_expr(&arg.value);
        }
        let msg = format!("no method '{method}' on type 'Vec'");
        let object_end = object.span.offset + object.span.length;
        // The edit replaces `.push_back(` with `.push(` (or `.pop_back()`
        // with `.pop()`), so it is offered only when that text sits there
        // with nothing in between.
        let fix = match (method, args) {
            ("push_back", [arg]) => {
                let from = object_end;
                let to = arg.value.span.offset;
                (to == from + ".push_back(".len()).then(|| (from, to, ".push(".to_string()))
            }
            ("pop_back", []) => {
                let to = span.offset + span.length;
                let from = to.saturating_sub(".pop_back()".len());
                (from == object_end).then(|| (from, to, ".pop()".to_string()))
            }
            _ => None,
        };
        match (method, fix) {
            (_, Some((from, to, replacement))) => {
                let to_name = if method == "push_back" { "push" } else { "pop" };
                self.type_error_with_fix_it(
                    format!(
                        "{msg}: `{method}` is a `VecDeque` method; a `Vec` grows and \
                         shrinks at its back with `{to_name}`"
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                    FixIt {
                        span: Span {
                            line: object.span.line,
                            column: object.span.column,
                            offset: from,
                            length: to - from,
                        },
                        replacement,
                    },
                );
            }
            ("push_back" | "pop_back", None) => {
                let to_name = if method == "push_back" { "push" } else { "pop" };
                self.type_error(
                    format!(
                        "{msg}: `{method}` is a `VecDeque` method; a `Vec` grows and \
                         shrinks at its back with `{to_name}`"
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
            }
            _ => {
                let instead = if method == "push_front" {
                    "`insert(0, x)`"
                } else {
                    "`remove(0)` (which returns the element, not an `Option`)"
                };
                self.type_error(
                    format!(
                        "{msg}: `{method}` is a `VecDeque` method; on a `Vec` write \
                         {instead}, which moves every element, or use a `VecDeque`"
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
            }
        }
        Some(Type::Error)
    }

    /// `.slice(a, b)` on a `Vec`, an array or a slice, JavaScript's
    /// spelling of a run of elements. The library has no
    /// such method: a run is the range index `v[a..b]`, a `Slice[T]`
    /// (collections.md), copied out with `.to_vec()`. Refused by name with
    /// that pointer, and with the edit to `[a..b]`, each bound written back
    /// as it reads (B-2026-11-09-17; any bound but a range since kata 2060).
    pub(super) fn reject_slice_method_on_sequence(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        args_close_span: &Span,
        obj_ty: &Type,
    ) -> Option<Type> {
        if !self.library_methods_from_source || method != "slice" {
            return None;
        }
        let inner = match obj_ty {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        let element = match inner {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => args[0].clone(),
            Type::Array { element, .. } | Type::Slice { element, .. } => (**element).clone(),
            _ => return None,
        };
        let defined = ["Vec", "Slice", "Array"]
            .iter()
            .any(|ty| !self.env.find_methods_with_args(ty, &[], method).is_empty());
        if defined {
            return None;
        }
        for arg in args {
            self.infer_expr(&arg.value);
        }
        let msg = format!(
            "no method 'slice' on type '{}': a run of elements is the range index \
             `v[a..b]`, a `Slice[{}]`; `.to_vec()` copies it out \
             (docs/library/collections.md)",
            type_display(inner),
            type_display(&element)
        );
        // A bound that is itself an expression is written back by the
        // formatter (`.slice(k + 1, v.len())` -> `[k + 1..v.len()]`, kata
        // 2060); a range has the lowest precedence, so any bound but a
        // range reads the same inside one.
        let bound = |e: &Expr| match &e.kind {
            ExprKind::Integer(n, None) => Some(n.to_string()),
            ExprKind::Identifier(name) => Some(name.clone()),
            ExprKind::Range { .. } => None,
            _ => Some(crate::formatter::render_expr(e)),
        };
        // The edit rewrites `.slice(a, b)` whole, offered only when it sits
        // right after the receiver and both bounds can be written back.
        let object_end = object.span.offset + object.span.length;
        let fix = match args {
            [a, b]
                if a.label.is_none()
                    && b.label.is_none()
                    && !a.mut_marker
                    && !b.mut_marker
                    && a.value.span.offset == object_end + ".slice(".len()
                    && args_close_span.offset > b.value.span.offset =>
            {
                bound(&a.value)
                    .zip(bound(&b.value))
                    .map(|(a, b)| format!("[{a}..{b}]"))
            }
            _ => None,
        };
        match fix {
            Some(replacement) => self.type_error_with_fix_it(
                msg,
                *span,
                TypeErrorKind::NoMethodFound,
                FixIt {
                    span: Span {
                        line: object.span.line,
                        column: object.span.column + object.span.length,
                        offset: object_end,
                        length: args_close_span.offset + 1 - object_end,
                    },
                    replacement,
                },
            ),
            None => self.type_error(msg, *span, TypeErrorKind::NoMethodFound),
        }
        Some(Type::Error)
    }

    /// Rust's `split_mut`, `chunks_mut`, `chunks_exact_mut`, `rchunks_mut`
    /// and `chunk_by_mut` on a `Vec`, an array or a slice. collections.md
    /// has the read-only `split`, `chunks` and `chunk_by` and, for writing,
    /// only `split_at_mut`'s two halves, so the generic "did you mean
    /// 'split_at'?" pointed at a read-only index split. The refusal names the
    /// form that writes through each run, its index range (kata 1861,
    /// B-2026-12-02-4).
    pub(super) fn reject_rust_mut_runs(
        &mut self,
        method: &str,
        args: &[CallArg],
        span: &Span,
        obj_ty: &Type,
    ) -> Option<Type> {
        let base = match method {
            "split_mut" | "rsplit_mut" | "splitn_mut" | "rsplitn_mut" => "split",
            "chunks_mut" | "chunks_exact_mut" | "rchunks_mut" | "rchunks_exact_mut" => "chunks",
            "chunk_by_mut" => "chunk_by",
            _ => return None,
        };
        let inner = match obj_ty {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        let sequence = match inner {
            Type::Named { name, .. } => name == "Vec",
            Type::Array { .. } | Type::Slice { .. } => true,
            _ => false,
        };
        if !sequence {
            return None;
        }
        for arg in args {
            self.infer_expr(&arg.value);
        }
        self.type_error(
            format!(
                "no method '{method}' on type '{}': the library's `{base}` hands out \
                 read-only runs, and its one mutable split is `split_at_mut`'s two halves \
                 (docs/library/collections.md); write through each run by its index range, \
                 `v[start..end].sort()`, with the bounds a loop over the indices finds",
                type_display(inner)
            ),
            *span,
            TypeErrorKind::NoMethodFound,
        );
        Some(Type::Error)
    }

    /// Rust's `sort_unstable`, `sort_unstable_by` and `sort_unstable_by_key`
    /// on a `Vec`, an array or a slice. collections.md gives only the stable
    /// sorts, and a stable sort is also a valid unstable one, so on v2 the
    /// call is refused by name with the fix that drops `_unstable`, and is
    /// then checked as the stable sort it names (kata 1051). Rust's
    /// `sort_by_cached_key` is the same stable sort by a key, differing only
    /// in how often it calls the key, which collections.md leaves
    /// unspecified, so it is renamed to `sort_by_key` the same way (kata 2191).
    pub(super) fn rename_rust_unstable_sort(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        args_close_span: &Span,
        obj_ty: &Type,
    ) -> Option<&'static str> {
        if !self.library_methods_from_source {
            return None;
        }
        let to = match method {
            "sort_unstable" => "sort",
            "sort_unstable_by" => "sort_by",
            "sort_unstable_by_key" | "sort_by_cached_key" => "sort_by_key",
            _ => return None,
        };
        let inner = match obj_ty {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        let sortable = match inner {
            Type::Named { name, .. } => name == "Vec",
            Type::Array { .. } | Type::Slice { .. } => true,
            _ => false,
        };
        if !sortable {
            return None;
        }
        let msg = if method == "sort_by_cached_key" {
            format!(
                "no method '{method}' on type '{}': the library's `{to}` is the same \
                 stable sort, and how often it calls the key is unspecified \
                 (docs/library/collections.md)",
                type_display(inner)
            )
        } else {
            format!(
                "no method '{method}' on type '{}': a stable sort is also an unstable \
                 one, and the library has only the stable `{to}` (docs/library/collections.md)",
                type_display(inner)
            )
        };
        // The edit renames the method, offered only when `.{method}(` sits
        // right after the receiver with nothing in between.
        let object_end = object.span.offset + object.span.length;
        let opened = object_end + ".(".len() + method.len();
        let in_place = match args.first() {
            Some(arg) => arg.value.span.offset == opened,
            None => args_close_span.offset == opened,
        };
        // The name is on the receiver's last line, which is its first for
        // all but a receiver that spans lines; there the column is a guess.
        let at = Span {
            line: object.span.line,
            column: object.span.column + object.span.length + 1,
            offset: object_end + 1,
            length: method.len(),
        };
        if in_place {
            self.type_error_with_fix_it(
                msg,
                at,
                TypeErrorKind::NoMethodFound,
                FixIt {
                    span: at,
                    replacement: to.to_string(),
                },
            );
        } else {
            self.type_error(msg, at, TypeErrorKind::NoMethodFound);
        }
        Some(to)
    }

    /// The `Vec` / `Slice` methods collections.md does not give a
    /// `VecDeque[T]` (B-2026-10-26-18, the page's surface at 857e45825).
    /// Refused by name on v2: `push` / `pop` / `first` / `last` are fixed to
    /// the deque's own `push_back` / `pop_back` / `front` / `back`, and the
    /// methods that need one contiguous slice point at `Vec.from_iter(dq.into_iter())`.
    pub(super) fn reject_vec_method_on_deque(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        obj_ty: &Type,
    ) -> Option<Type> {
        if !self.library_methods_from_source {
            return None;
        }
        let is_deque = |t: &Type| matches!(t, Type::Named { name, .. } if name == "VecDeque");
        let is_deque = match obj_ty {
            Type::Ref(inner) | Type::MutRef(inner) => is_deque(inner),
            t => is_deque(t),
        };
        // `append` is absent from the documented Vec surface, but its
        // historical Vec fallback still answers the name. On VecDeque
        // that could check an unsupported `d.append(v)` cleanly, then
        // fail LLVM lowering (B-2026-12-25-3). Python's scalar append
        // and the iterable transfer need different spellings; do not
        // guess one based on the argument's syntax. A user-owned type
        // spelled VecDeque is not the prelude deque.
        if is_deque
            && method == "append"
            && self
                .env
                .user_type_decl_spans
                .get("VecDeque")
                .is_none_or(|decl| decl.offset >= self.program.library_start.unwrap_or(usize::MAX))
        {
            for arg in args {
                self.infer_expr(&arg.value);
            }
            self.type_error(
                "no method 'append' on type 'VecDeque': insert one element with \
                 `push_back(value)` or append an iterable with `extend(items)` \
                 (library/collections.md)"
                    .to_string(),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            return Some(Type::Error);
        }
        let vec_surface = super::expr_method_call::VEC_METHOD_NAMES.contains(&method)
            || super::expr_method_call::SLICE_BUILTIN_METHODS.contains(&method)
            || super::expr_method_call::SLICE_MUTATING_METHODS.contains(&method);
        if !is_deque || !vec_surface || DEQUE_METHODS.contains(&method) {
            return None;
        }
        for arg in args {
            self.infer_expr(&arg.value);
        }
        let msg = format!("no method '{method}' on type 'VecDeque'");
        let renamed = match method {
            "push" => Some("push_back"),
            "pop" => Some("pop_back"),
            "first" => Some("front"),
            "last" => Some("back"),
            _ => None,
        };
        if let Some(to_name) = renamed {
            // The edit replaces `.push(` with `.push_back(` (or `.pop()` with
            // `.pop_back()`), offered only when that text sits there.
            let object_end = object.span.offset + object.span.length;
            let fix = match args {
                [arg] => {
                    let to = arg.value.span.offset;
                    (to == object_end + method.len() + 2)
                        .then(|| (object_end, to, format!(".{to_name}(")))
                }
                [] => {
                    let to = span.offset + span.length;
                    let from = to.saturating_sub(method.len() + 3);
                    (from == object_end).then(|| (from, to, format!(".{to_name}()")))
                }
                _ => None,
            };
            let text = format!("{msg}: a `VecDeque` names it `{to_name}`");
            match fix {
                Some((from, to, replacement)) => self.type_error_with_fix_it(
                    text,
                    *span,
                    TypeErrorKind::NoMethodFound,
                    FixIt {
                        span: Span {
                            line: object.span.line,
                            column: object.span.column,
                            offset: from,
                            length: to - from,
                        },
                        replacement,
                    },
                ),
                None => self.type_error(text, *span, TypeErrorKind::NoMethodFound),
            }
            return Some(Type::Error);
        }
        let contiguous = matches!(
            method,
            "sort"
                | "sort_by"
                | "sort_by_key"
                | "sorted"
                | "sorted_by"
                | "is_sorted"
                | "dedup"
                | "binary_search"
                | "reverse"
                | "as_slice"
                | "as_slice_mut"
                | "split_at"
                | "split_at_mut"
                | "split_off"
                | "chunks"
                | "windows"
                | "fill"
                | "to_vec"
                | "clone_from_slice"
                | "get_unchecked"
        );
        let text = if contiguous {
            format!(
                "{msg}: a `VecDeque` is not one contiguous slice; collect it into a `Vec` \
                 first (`Vec.from_iter(dq.into_iter())`)"
            )
        } else if matches!(
            method,
            "max" | "min" | "sum" | "product" | "join" | "concat"
        ) {
            format!("{msg}: aggregate its iterator (`dq.iter().{method}()`)")
        } else if let Some(twin) =
            super::method_user_impl::rust_sequence_method_twin("VecDeque", method)
        {
            format!("{msg}: {twin}")
        } else {
            msg
        };
        self.type_error(text, *span, TypeErrorKind::NoMethodFound);
        Some(Type::Error)
    }

    fn reject_extend_from_a_borrow(&mut self, arg: &Expr, inner: &Type) {
        let shown = type_display(inner);
        let postfix = matches!(
            arg.kind,
            ExprKind::Identifier(_)
                | ExprKind::Path { .. }
                | ExprKind::FieldAccess { .. }
                | ExprKind::TupleIndex { .. }
                | ExprKind::Index { .. }
                | ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
        );
        let message = format!(
            "`extend` consumes its argument, and this is a borrowed '{shown}': a borrowed \
             value cannot be moved out of what it borrows. Take an owned copy with \
             `.clone()`, or take the parameter by value with `own`"
        );
        if postfix && self.type_supports_clone(inner) {
            self.type_error_with_fix_it(
                message,
                arg.span,
                TypeErrorKind::TypeMismatch,
                FixIt {
                    span: Span {
                        line: arg.span.line,
                        column: arg.span.column,
                        offset: arg.span.offset + arg.span.length,
                        length: 0,
                    },
                    replacement: ".clone()".to_string(),
                },
            );
        } else {
            self.type_error(message, arg.span, TypeErrorKind::TypeMismatch);
        }
    }

    /// Whether `src`, the argument of a `String`'s `extend`, is an iterator
    /// whose items are `ref char`. Typed once here and kept when it is;
    /// otherwise its diagnostics are dropped, for the impl dispatch that
    /// types it again (B-2026-11-10-20).
    pub(super) fn extends_by_lent_chars(&mut self, src: &Expr) -> bool {
        let mark = (self.errors.len(), self.warnings.len());
        let at = self.infer_expr(src);
        let at = resolve_type_var_top(&at, &self.env.substitutions);
        let lent = !matches!(at, Type::Ref(_) | Type::MutRef(_))
            && self.extend_item_type(&at).is_some_and(|item| {
                matches!(
                    resolve_type_var_top(&item, &self.env.substitutions),
                    Type::Ref(inner) if matches!(*inner, Type::Char)
                )
            });
        if !lent {
            self.errors.truncate(mark.0);
            self.warnings.truncate(mark.1);
        }
        lent
    }

    /// The type of `src`, the argument of a `String`'s `extend`, shown, when
    /// it is a slice or array of `char`, which `extend` cannot take bare.
    /// Its diagnostics are dropped otherwise, as `extends_by_lent_chars`
    /// drops them (B-2026-11-20-39).
    pub(super) fn extends_by_a_char_slice(&mut self, src: &Expr) -> Option<String> {
        let mark = (self.errors.len(), self.warnings.len());
        let at = self.infer_expr(src);
        let at = resolve_type_var_top(&at, &self.env.substitutions);
        let bare = match &at {
            Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
            other => other.clone(),
        };
        let element = match &bare {
            Type::Slice { element, .. } | Type::Array { element, .. } => Some((**element).clone()),
            Type::Named { name, args } if name == "Slice" && args.len() == 1 => {
                Some(args[0].clone())
            }
            _ => None,
        };
        let chars = element.is_some_and(|e| {
            matches!(
                resolve_type_var_top(&e, &self.env.substitutions),
                Type::Char
            )
        });
        self.errors.truncate(mark.0);
        self.warnings.truncate(mark.1);
        chars.then(|| type_display(&bare))
    }

    /// v2 core §5.5: `extend` / `extend_from_slice` on a `Vec[ref T]` or
    /// `VecDeque[ref T]` given a source that owns its items (a `Vec[T]`, an
    /// array, an iterator of `T`). The call consumes the source, so each
    /// item is dropped while the collection holds a reference to it:
    /// `refs.extend([w.clone()])` checked clean and read freed memory, and
    /// so did `refs.extend(["x", "y"])` (B-2026-11-22-2's `extend` form).
    /// A slice, a borrowed collection or an iterator of references lends
    /// its items and is accepted. Returns whether it reported.
    fn reject_owned_items_into_refs(
        &mut self,
        recv: &Type,
        source: &Type,
        item: &Type,
        arg: &Expr,
    ) -> bool {
        let item = resolve_type_var_top(item, &self.env.substitutions);
        let lends = match source {
            Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. } => true,
            Type::Named { name, .. } => name == "Slice",
            _ => false,
        } || matches!(
            item,
            Type::Ref(_) | Type::MutRef(_) | Type::Error | Type::TypeVar(_)
        );
        if lends {
            return false;
        }
        let recv = match recv {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        // A named collection can lend its items in place of handing them
        // over; any other source has no place to lend from until it is
        // bound.
        let first = if Self::is_place_expression(arg) {
            let text = crate::formatter::render_expr_one_line(arg);
            format!("extend by the references `{text}` lends (`{text}.iter()`), for a `{text}` that outlives the collection")
        } else {
            "bind the source to a variable that outlives the collection, and extend by the references it lends (`.iter()`)".to_string()
        };
        self.type_error(
            format!(
                "a reference to a value outlives the value (core-semantics.md §5.5): \
                 the `{recv}` keeps a reference to each item, but this source owns its \
                 `{item}` items and is consumed by the call, so they are dropped while \
                 the collection still refers to them\n\
                 help: {first}, or let the collection own its elements (a `{item}` \
                 element)",
                recv = type_display(recv),
                item = type_display(&item),
            ),
            arg.span,
            TypeErrorKind::TypeMismatch,
        );
        true
    }

    fn extend_item_type(&mut self, src: &Type) -> Option<Type> {
        // A type parameter bounded `I: IntoIterator[Item = T]` (or
        // `Iterator` / `Iterable`) yields its `T`, as collections.md's
        // `fn extend[I: IntoIterator[Item = T]]` takes (B-2026-11-26-71).
        if let Some(param) = self.type_param_name(src).cloned() {
            for tr in ["IntoIterator", "Iterator", "Iterable"] {
                let key = (param.clone(), "Item".to_string(), Some(tr.to_string()));
                if let Some(te) = self.enclosing_assoc_eqs.get(&key).cloned() {
                    let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
                    return Some(self.lower_type_expr(&te, &scope));
                }
            }
        }
        match src {
            Type::Named { name, args } if name == "Iterator" && args.len() == 1 => {
                Some(args[0].clone())
            }
            Type::Named { .. } => {
                if let Some(t) = super::types::iterator_item_type_for(src) {
                    return Some(t);
                }
                let Type::Named { name, .. } = src else {
                    return None;
                };
                if !self
                    .env
                    .impl_assoc_types
                    .contains_key(&(name.clone(), "Item".to_string()))
                {
                    return None;
                }
                Some(self.element_type_of(src))
            }
            _ => None,
        }
    }
}

/// Whether every value `e` can end with is an unsuffixed number literal: the
/// literal itself, or an `if`/`else` chain, `match` or block made of them.
fn only_number_literals(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Integer(_, None) | ExprKind::Float(_, None) => true,
        ExprKind::Block(b) => b.final_expr.as_deref().is_some_and(only_number_literals),
        ExprKind::If {
            then_block,
            else_branch: Some(else_expr),
            ..
        } => {
            then_block
                .final_expr
                .as_deref()
                .is_some_and(only_number_literals)
                && only_number_literals(else_expr)
        }
        ExprKind::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| only_number_literals(&a.body))
        }
        _ => false,
    }
}

/// collections.md's `VecDeque[T]` table (857e45825) plus iteration, the
/// traits and the fallible twins the page cites for it.
pub(super) const DEQUE_METHODS: &[&str] = &[
    "back",
    "clear",
    "clone",
    "contains",
    "extend",
    "front",
    "get",
    "insert",
    "into_iter",
    "is_empty",
    "iter",
    "iter_mut",
    "len",
    "pop_back",
    "pop_front",
    "push_back",
    "push_front",
    "remove",
    "retain",
    "swap",
    "to_string",
    "truncate",
    "try_insert",
    "try_reserve",
];

/// Whether `e` is `None`, or `Some(x)` / `Ok(x)` / `Err(e)`: a value whose
/// type parameter nothing solves when it is inferred alone, so a slot it
/// goes into checks it, as `push` does. Inferred, `insert(None)` into a
/// `Set[Option[String]]` stored a one-byte `Option[()]` (B-2026-10-27-35).
pub(super) fn is_open_value(e: &Expr) -> bool {
    let ctor = |name: &str| matches!(name, "Ok" | "Err" | "Some" | "None");
    match &e.kind {
        ExprKind::Identifier(n) => n == "None",
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Identifier(n) => ctor(n),
            ExprKind::Path { segments, .. } => segments.last().is_some_and(|n| ctor(n)),
            _ => false,
        },
        _ => false,
    }
}

/// Whether a branch of `e`, through `if`, `match` and block tails, ends in
/// a non-empty list literal or a repeat form (B-2026-12-02-10).
fn branch_ends_in_list_literal(e: &Expr) -> bool {
    let tail = |b: &crate::ast::Block| {
        b.final_expr
            .as_deref()
            .is_some_and(branch_ends_in_list_literal)
    };
    match &e.kind {
        ExprKind::ArrayLiteral(es) => !es.is_empty(),
        ExprKind::PrefixCollectionLiteral { .. } | ExprKind::RepeatLiteral { .. } => true,
        ExprKind::Block(b) => tail(b),
        ExprKind::If {
            then_block,
            else_branch,
            ..
        }
        | ExprKind::IfLet {
            then_block,
            else_branch,
            ..
        } => {
            tail(then_block)
                || else_branch
                    .as_deref()
                    .is_some_and(branch_ends_in_list_literal)
        }
        ExprKind::Match { arms, .. } => arms.iter().any(|a| branch_ends_in_list_literal(&a.body)),
        _ => false,
    }
}
