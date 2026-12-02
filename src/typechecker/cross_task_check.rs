//! Cross-task-safe boundary-site enforcement (Phase 6 line 170 slice 3a).
//!
//! Wires the structural cross-task-safe walker from
//! [`crate::cross_task_safe`] into the typechecker so a closure passed
//! to `spawn(...)` or `TaskGroup.spawn(...)` is rejected when any of its
//! captures' types reach a not-cross-task-safe leaf (`Rc[T]`,
//! `shared struct`, `shared enum`, `OnceCell[T]`, raw pointer).
//!
//! Scope of this slice — only the two boundary sites introduced by the
//! `spawn` / `TaskGroup` work (line 218):
//!
//! - `spawn(closure)` — bare free-fn call site in `expr_call.rs::infer_call`.
//! - `tg.spawn(closure)` — method dispatch on `TaskGroup` in
//!   `expr_method_call.rs::infer_method_call`.
//!
//! Remaining boundary sites carry their own follow-on entries (the
//! `par {}` block, `Channel.send` across a par/spawn boundary, and
//! `with_provider[R](provider, closure)`); see the line-170 entry's
//! slice 3b / 3c notes in `docs/implementation_checklist/phase-6-runtime.md`.
//!
//! ## Walker contract at this layer
//!
//! Each call site:
//!
//! 1. Snapshots the *outer* local-scope binding-name → Type map BEFORE
//!    the closure's params get pushed onto the local scope (the closure
//!    body hasn't been typechecked yet at this point).
//! 2. Walks the closure body collecting identifier references whose name:
//!    is not a closure param, is not shadowed by a body-local `let` /
//!    `match` / `for` / `if let` binding, AND resolves to an entry in
//!    the outer-scope snapshot.
//! 3. For each captured binding, runs `is_cross_task_safe_with` against
//!    the in-progress `env.structs` / `env.enums` index.
//! 4. Emits one `CrossTaskUnsafeCapture` diagnostic per unsafe capture,
//!    anchored at the *capture's first reference* inside the closure
//!    body so the user sees where the unsafe value leaks across the
//!    task boundary.
//!
//! ## Why mid-typecheck, not post-typecheck
//!
//! The `provider_escape` precedent at `src/provider_escape.rs` runs as
//! a separate phase against the finalized `TypeCheckResult`. That works
//! when the check needs `expr_types` populated (instance-method-call
//! resolution etc.). The cross-task-safe boundary check only needs the
//! captured *binding's* declared type, which `flatten_local_scope_snapshot`
//! already exposes mid-typecheck, plus the struct/enum index in `env`.
//! Running inline at the call site keeps the diagnostic flow alongside
//! the call's regular typecheck without a second AST walk.

use crate::ast::*;
use crate::cross_task_safe::{is_cross_task_safe_with, CrossTaskUnsafeFixIt, CrossTaskUnsafePath};
use crate::resolver::SpanKey;
use crate::token::Span;
use std::collections::{HashMap, HashSet};

use super::types::{type_display, Type};
use super::TypeErrorKind;

impl<'a> super::TypeChecker<'a> {
    /// Boundary-site cross-task-safe check for `spawn(closure)` and
    /// `tg.spawn(closure)` call sites.
    ///
    /// `closure_expr` is the first argument expression of the call — when
    /// it isn't a closure literal, no check fires (the call still gets
    /// regular typechecking; an `OnceFn` / `Fn` passed by name would
    /// route through future slices once those shapes have a recoverable
    /// capture set at the type system layer).
    ///
    /// `call_span` is the span of the surrounding call, used as a fallback
    /// anchor when the captured-name reference's own span isn't available.
    ///
    /// `site_label` distinguishes "spawn" vs "TaskGroup.spawn" in the
    /// emitted diagnostic.
    pub(super) fn check_cross_task_safe_captures(
        &mut self,
        closure_expr: &Expr,
        call_span: &Span,
        site_label: &str,
    ) {
        let ExprKind::Closure { params, body, .. } = &closure_expr.kind else {
            return;
        };

        let outer_snapshot = self.flatten_local_scope_snapshot();

        let mut closure_param_names: HashSet<String> = HashSet::new();
        for p in params {
            for n in p.pattern.binding_names() {
                closure_param_names.insert(n);
            }
        }

        let mut captures: Vec<(String, Span)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut shadow_stack: Vec<HashSet<String>> = vec![closure_param_names];
        collect_captures_expr(
            body,
            &outer_snapshot,
            &mut shadow_stack,
            &mut captures,
            &mut seen,
        );

        for (name, anchor_span) in captures {
            let Some(ty) = outer_snapshot.get(&name) else {
                continue;
            };
            if let Err(path) = is_cross_task_safe_with(ty, &self.env.structs, &self.env.enums)
                .or_else(|p| self.fn_value_in_sight(&name, p))
            {
                // A `frozen` handle enters a `TaskGroup` task as it enters a
                // `par` branch: uncounted, and the task joins before the
                // group drops (design.md § Handles in closures,
                // B-2026-11-04-70).
                if path.fix_it == CrossTaskUnsafeFixIt::SharedToPar
                    && site_label.ends_with("Group.spawn")
                    && (self.current_fn_frozen_params.contains(&name)
                        || self.current_fn_frozen_lets.contains(&name))
                {
                    continue;
                }
                self.emit_cross_task_unsafe(
                    name.as_str(),
                    ty,
                    &path,
                    &anchor_span,
                    call_span,
                    site_label,
                );
            }
            let ty = ty.clone();
            let span = if anchor_span.line == 0 && anchor_span.column == 0 {
                *call_span
            } else {
                anchor_span
            };
            self.check_cross_task_params(
                &ty,
                &format!("capture of `{name}` by the task passed to `{site_label}`"),
                &span,
            );
        }
    }

    /// Boundary-site cross-task-safe check for a `par { ... }` block
    /// (Phase 6 line 170 slice 3b).
    ///
    /// Unlike `spawn(closure)` / `tg.spawn(closure)`, a `par {}` block has
    /// no closure wrapper — each top-level statement becomes a parallel
    /// branch that reads directly from the enclosing scope. So every
    /// outer-scope binding the block references is a cross-boundary
    /// capture. We snapshot the enclosing local scope *before*
    /// `infer_block` pushes the par block's own scope, then run the same
    /// capture walker (`collect_captures_block`) and `is_cross_task_safe_with`
    /// predicate the spawn sites use. Bindings introduced *inside* the par
    /// block (`let` in a branch) are shadow-tracked by the walker, so they
    /// are correctly excluded — only values flowing in from the outside
    /// cross the boundary.
    ///
    /// ## Division of labor with the ownership phase
    ///
    /// `shared struct` / `shared enum` captures get the **sole-ownership
    /// carve-out** (design.md § Rc vs Arc — Two-Phase Algorithm, the
    /// "Rule for `shared struct`"): a value moved into *exactly one*
    /// branch is safe; only when it is reachable from two-or-more branches
    /// is it an error. That branch-precise determination is the ownership
    /// phase's `E_CONCURRENT_SHARED_STRUCT` / `E_CONCURRENT_PLAIN_STRUCT`
    /// pass (`src/ownership/concurrent_shared.rs`), which counts per-branch
    /// uses. This type-only pass cannot see branch aliasing, so it would
    /// falsely reject the sole-ownership case — therefore it **defers** any
    /// unsafe path rooted at a shared struct/enum leaf (`SharedToPar`
    /// fix-it) to that pass.
    ///
    /// The remaining cross-task-unsafe leaves — `Rc[T]`, `OnceCell[T]`,
    /// raw pointers — have **no** sole-ownership carve-out at a par-block
    /// boundary (design.md line 1407 for `OnceCell`, line 8197 for the
    /// `Rc` / par-region-escape pass), so the categorical type-only
    /// rejection here is correct for them. This is the par-block half of
    /// the "check fires at five sites" commitment in design.md § Structured
    /// Concurrency Lifetime Guarantees.
    pub(super) fn check_cross_task_safe_par_block(&mut self, block: &Block, par_span: &Span) {
        self.check_cross_task_safe_branch(block, HashSet::new(), par_span);
    }

    /// [`Self::check_cross_task_safe_par_block`] for a branch body whose own
    /// bindings `bound` (a `par for`'s item pattern) are not captures.
    pub(super) fn check_cross_task_safe_branch(
        &mut self,
        block: &Block,
        bound: HashSet<String>,
        par_span: &Span,
    ) {
        let outer_snapshot = self.flatten_local_scope_snapshot();

        let mut captures: Vec<(String, Span)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut shadow_stack: Vec<HashSet<String>> = vec![bound];
        collect_captures_block(
            block,
            &outer_snapshot,
            &mut shadow_stack,
            &mut captures,
            &mut seen,
        );

        for (name, anchor_span) in captures {
            let Some(ty) = outer_snapshot.get(&name) else {
                continue;
            };
            // A value of a type parameter enters a branch only where the
            // parameter is bounded `CrossTask`, as at a spawn: a caller may
            // give it a `shared` handle (B-2026-11-19-86).
            let ty_owned = ty.clone();
            self.check_cross_task_params(
                &ty_owned,
                &format!("capture of `{name}` by a `par` branch"),
                &anchor_span,
            );
            if let Err(path) = is_cross_task_safe_with(ty, &self.env.structs, &self.env.enums)
                .or_else(|p| self.fn_value_in_sight(&name, p))
            {
                // Sole-ownership carve-out: shared struct/enum leaves are
                // the branch-precise ownership phase's territory (see the
                // doc comment above). Deferring here avoids both double-
                // reporting and a false rejection of the sole-branch case.
                //
                // Core semantics §11.3 has no such carve-out: a shared
                // handle may not enter a `par` branch at all, moved or not,
                // and a `frozen` one may (B-2026-10-19-46).
                if path.fix_it == CrossTaskUnsafeFixIt::SharedToPar {
                    if !self.cli_lint_overrides.strict_core
                        || self.current_fn_frozen_params.contains(&name)
                        || self.current_fn_frozen_lets.contains(&name)
                    {
                        continue;
                    }
                    // A value that only CONTAINS a shared handle is not one
                    // itself: say what it is and where the handle sits, as
                    // design.md § What may cross a task boundary shows
                    // (B-2026-11-05-6).
                    let ty_text = type_display(ty);
                    let (what, note) = if ty_text == path.unsafe_leaf {
                        (
                            format!("a `shared` handle of type `{ty_text}`"),
                            String::new(),
                        )
                    } else if path.path.is_empty() {
                        (
                            format!(
                                "of type `{ty_text}`, which holds the `shared` type `{}`",
                                path.unsafe_leaf
                            ),
                            format!("\nnote: `{ty_text}` holds `{}` handles", path.unsafe_leaf),
                        )
                    } else {
                        // `field 'inner'` / `field 'cache'` read as the
                        // field path `inner.cache`; any other step (a `Vec`
                        // argument, a tuple element) is named as it is.
                        let fields: Option<Vec<&str>> = path
                            .path
                            .iter()
                            .map(|seg| {
                                seg.strip_prefix("field '")
                                    .and_then(|r| r.strip_suffix('\''))
                            })
                            .collect();
                        let at = match fields {
                            Some(f) => format!("at field path {}", f.join(".")),
                            None => format!("at {}", path.path.join(" -> ")),
                        };
                        (
                            format!(
                                "of type `{ty_text}`, which contains the `shared` type `{}`",
                                path.unsafe_leaf
                            ),
                            format!(
                                "\nnote: `{ty_text}` contains the shared type `{}` {at}",
                                path.unsafe_leaf,
                            ),
                        )
                    };
                    self.type_error(
                        format!(
                            "error[E_NOT_CROSS_TASK]: `{name}` ({what}) cannot enter a `par` \
                             branch (core semantics §11.3: a branch takes owned values, `frozen` \
                             and `sync` handles, and views, and a `shared` handle is none of \
                             them){note}\n\
                             help: declare `{leaf}` as a `sync` type, or read what the \
                             branches need out of `{name}` before the `par`{promote}",
                            leaf = path.unsafe_leaf,
                            promote = self.sync_promotion_note(&path.unsafe_leaf),
                        ),
                        anchor_span,
                        TypeErrorKind::CrossTaskUnsafeCapture,
                    );
                    continue;
                }
                self.emit_cross_task_unsafe(
                    name.as_str(),
                    ty,
                    &path,
                    &anchor_span,
                    par_span,
                    "par {}",
                );
            }
        }
    }

    /// The item of a `par for` enters each iteration's task as a capture
    /// does (core semantics §11.3), so its TYPE must be cross-task safe: a
    /// `shared` handle, or a view of one, handed to every iteration counts
    /// its references from many workers at once (B-2026-11-21-15). The
    /// item pattern's bindings are not captures, so the capture walk never
    /// saw them.
    pub(super) fn check_par_for_item(
        &mut self,
        pattern: &Pattern,
        item_ty: &Type,
        par_span: &Span,
    ) {
        if !self.cli_lint_overrides.strict_core || matches!(item_ty, Type::Error) {
            return;
        }
        let name = match &pattern.kind {
            PatternKind::Binding(n) => n.clone(),
            _ => "the item".to_string(),
        };
        let shown = if name == "the item" {
            name.clone()
        } else {
            format!("`{name}`")
        };
        self.check_cross_task_params(
            item_ty,
            &format!("the item {shown} of a `par for`"),
            &pattern.span,
        );
        let Err(path) = is_cross_task_safe_with(item_ty, &self.env.structs, &self.env.enums) else {
            return;
        };
        if path.fix_it != CrossTaskUnsafeFixIt::SharedToPar {
            self.emit_cross_task_unsafe(&name, item_ty, &path, &pattern.span, par_span, "par for");
            return;
        }
        let ty_text = type_display(item_ty);
        let what = if ty_text == path.unsafe_leaf {
            format!("a `shared` handle of type `{ty_text}`")
        } else {
            format!(
                "of type `{ty_text}`, which holds the `shared` type `{}`",
                path.unsafe_leaf
            )
        };
        self.type_error(
            format!(
                "error[E_NOT_CROSS_TASK]: the item {shown} of this `par for` ({what}) cannot \
                 enter its iterations (core \
                 semantics §11.3: each iteration is a task, and a task takes owned values, \
                 `frozen` and `sync` handles, and views of them, and a `shared` handle is none \
                 of them)\n\
                 help: declare `{leaf}` as a `sync` type, or read what the iterations need out \
                 of the elements before the `par for`{promote}",
                leaf = path.unsafe_leaf,
                promote = self.sync_promotion_note(&path.unsafe_leaf),
            ),
            pattern.span,
            TypeErrorKind::CrossTaskUnsafeCapture,
        );
    }

    /// The `sync` form of the program's `shared struct leaf`, as a note for
    /// the programmer to review (design.md § From `shared` to `sync`): each
    /// `mut` field loses `mut` and goes in an `Atomic[T]` (for `bool`,
    /// `i32`, `i64`, `u32`, `u64`) or a `Mutex[T]`. Never a machine fix: the
    /// choice between the two, and whether the type should be frozen
    /// instead, depends on how the tasks use it (B-2026-11-19-17). Empty for
    /// a generic or library type, or one with no `mut` field.
    pub(super) fn sync_promotion_note(&self, leaf: &str) -> String {
        let Some(info) = self.env.structs.get(leaf) else {
            return String::new();
        };
        if !info.is_shared || !info.generic_params.is_empty() || info.mut_fields.is_empty() {
            return String::new();
        }
        let atomic = |t: &Type| {
            use super::types::{IntSize, UIntSize};
            matches!(
                t,
                Type::Bool
                    | Type::Int(IntSize::I32 | IntSize::I64)
                    | Type::UInt(UIntSize::U32 | UIntSize::U64)
            )
        };
        let mut before = Vec::new();
        let mut after = Vec::new();
        for (name, ty, _) in &info.fields {
            let shown = type_display(ty);
            if info.mut_fields.contains(name) {
                before.push(format!("mut {name}: {shown}"));
                let cell = if atomic(ty) { "Atomic" } else { "Mutex" };
                after.push(format!("{name}: {cell}[{shown}]"));
            } else {
                before.push(format!("{name}: {shown}"));
                after.push(format!("{name}: {shown}"));
            }
        }
        format!(
            "\nnote: the `sync` form of `{leaf}`, to review before applying it (each `mut` field \
             in an `Atomic[T]` or a `Mutex[T]`; if the branches only read `{leaf}`, `freeze` \
             keeps it `shared`):\n  - shared struct {leaf} {{ {} }}\n  + sync struct {leaf} {{ {} }}",
            before.join(", "),
            after.join(", ")
        )
    }

    /// A function value bound from a closure literal, a named function or a
    /// method path in this body is not erased: its environment is in sight
    /// (empty for the last two, B-2026-11-25-43), and `fn_env_cross_task.rs`
    /// checks what it reaches (core semantics §6.3, B-2026-11-01-26). So the
    /// erased-function refusal does not apply to the binding itself.
    fn fn_value_in_sight(
        &self,
        name: &str,
        path: CrossTaskUnsafePath,
    ) -> Result<(), CrossTaskUnsafePath> {
        if path.fix_it == CrossTaskUnsafeFixIt::FnCrossTask
            && path.path.is_empty()
            && self.current_fn_closure_lets.contains(name)
        {
            Ok(())
        } else {
            Err(path)
        }
    }

    /// `tg.spawn(f)` with a function value rather than a closure literal:
    /// the value itself crosses, so its type must be `CrossTask`, which an
    /// erased function type is only when marked (core semantics §6.3). A
    /// function item, and a closure bound in this body, are in sight.
    pub(super) fn check_spawned_fn_value(
        &mut self,
        arg: &Expr,
        call_span: &Span,
        site_label: &str,
    ) {
        let name = match &arg.kind {
            ExprKind::Identifier(n) => {
                if !self.flatten_local_scope_snapshot().contains_key(n) {
                    return;
                }
                Some(n.clone())
            }
            _ => None,
        };
        let ty = self.infer_expr(arg);
        // A function item or constructor named by a path (`Job.start`) has no
        // environment; `infer_expr` recorded it as one.
        if self
            .fn_item_spans
            .contains(&crate::resolver::SpanKey::from_span(&arg.span))
        {
            return;
        }
        let checked = is_cross_task_safe_with(&ty, &self.env.structs, &self.env.enums);
        let checked = match &name {
            Some(n) => checked.or_else(|p| self.fn_value_in_sight(n, p)),
            None => checked,
        };
        let Err(path) = checked else {
            return;
        };
        if path.fix_it != CrossTaskUnsafeFixIt::FnCrossTask {
            return;
        }
        let what = match &name {
            Some(n) => format!("`{n}`"),
            None => "the function value".to_string(),
        };
        let lead = format!(
            "{what} (type `{ty}`) cannot cross a {site_label} task boundary",
            ty = type_display(&ty),
        );
        let msg = format_cross_task_diagnostic(&lead, &ty, &path);
        let fix = name.as_deref().and_then(|n| self.fn_marker_fix(n));
        let span = if arg.span.line == 0 {
            *call_span
        } else {
            arg.span
        };
        match fix {
            Some(f) => {
                self.type_error_with_fix_it(msg, span, TypeErrorKind::CrossTaskUnsafeCapture, f)
            }
            None => self.type_error(msg, span, TypeErrorKind::CrossTaskUnsafeCapture),
        }
    }

    /// The `+ CrossTask` insertion for the function type `name` was declared
    /// with in this body: a parameter's type, a `let`'s annotation, or the
    /// return type of the function a `let` was bound from.
    pub(super) fn fn_marker_fix(&self, name: &str) -> Option<super::FixIt> {
        self.current_fn_fn_markers
            .get(name)
            .map(|span| super::FixIt {
                span: *span,
                replacement: " + CrossTask".to_string(),
            })
    }

    /// Where `+ CrossTask` goes in the first unmarked function type or
    /// `dyn` type inside `t`, if there is one (B-2026-11-02-12 for `dyn`).
    pub(super) fn fn_marker_point(&self, t: &TypeExpr) -> Option<Span> {
        let mut found: Option<Span> = None;
        crate::span_visitor::for_each_type_expr(t, &mut |x| {
            if found.is_some() {
                return;
            }
            let key = SpanKey::from_span(&x.span);
            let unmarked = match &x.kind {
                TypeKind::FnType { .. } => !crate::prelude::marks_cross_task_fn(self.program, &key),
                TypeKind::Dyn { cross_task, .. } => !cross_task,
                _ => false,
            };
            if unmarked {
                found = self.program.fn_type_marker_points.get(&key).copied();
            }
        });
        found
    }

    fn emit_cross_task_unsafe(
        &mut self,
        capture_name: &str,
        capture_ty: &Type,
        path: &CrossTaskUnsafePath,
        anchor_span: &Span,
        call_span: &Span,
        site_label: &str,
    ) {
        let lead = format!(
            "capture of `{name}` (type `{ty}`) cannot cross a {site} task boundary",
            name = capture_name,
            ty = type_display(capture_ty),
            site = site_label,
        );
        let msg = format_cross_task_diagnostic(&lead, capture_ty, path);
        let span = if anchor_span.line == 0 && anchor_span.column == 0 {
            *call_span
        } else {
            *anchor_span
        };
        let fix = (matches!(
            path.fix_it,
            CrossTaskUnsafeFixIt::FnCrossTask | CrossTaskUnsafeFixIt::DynCrossTask
        ) && path.path.is_empty())
        .then(|| self.fn_marker_fix(capture_name))
        .flatten();
        match fix {
            Some(f) => {
                self.type_error_with_fix_it(msg, span, TypeErrorKind::CrossTaskUnsafeCapture, f)
            }
            None => self.type_error(msg, span, TypeErrorKind::CrossTaskUnsafeCapture),
        }
    }

    /// The result of a task crosses back to the joining task, so
    /// `spawn[T: CrossTask]` (concurrency.md § TaskGroup) refuses a `T`
    /// that is not cross-task safe, as the capture direction does
    /// (B-2026-10-21-71). `ret` is the call's `TaskHandle[T]`. Free
    /// `spawn` is removed from the core language (§11.1), so only
    /// `TaskGroup.spawn` reaches this.
    pub(super) fn check_spawn_result_cross_task(
        &mut self,
        ret: &Type,
        span: &Span,
        site_label: &str,
    ) {
        let Type::Named { name, args } = ret else {
            return;
        };
        if name != "TaskHandle" || args.len() != 1 {
            return;
        }
        let result_ty = super::inference::resolve_type_vars(
            &args[0],
            &self.env.substitutions,
            &HashMap::new(),
            &self.env.const_substitutions,
            &HashMap::new(),
        );
        self.check_cross_task_params(
            &result_ty,
            &format!("the result of the task passed to `{site_label}`"),
            span,
        );
        if matches!(
            result_ty,
            Type::TypeVar(_) | Type::Error | Type::TypeParam(_)
        ) {
            return;
        }
        if let Err(path) = is_cross_task_safe_with(&result_ty, &self.env.structs, &self.env.enums) {
            self.emit_cross_task_unsafe_value(
                &format!("the result of the task passed to `{site_label}`"),
                &result_ty,
                &path,
                span,
            );
        }
    }

    /// The value of a `par {}` branch (the tail `par { e1, e2 }` makes a
    /// tuple of) or of a `par for` iteration is returned from a task, so
    /// its type must be `CrossTask`, as a `TaskGroup` task's result is
    /// (design.md § What may cross a task boundary: "a value may move into a
    /// task, be returned from one, ..."; B-2026-12-02-15).
    pub(super) fn check_par_branch_values(&mut self, tail: &Expr, ty: &Type, for_each: bool) {
        if !self.cli_lint_overrides.strict_core {
            return;
        }
        let ty = super::inference::resolve_type_vars(
            ty,
            &self.env.substitutions,
            &HashMap::new(),
            &self.env.const_substitutions,
            &HashMap::new(),
        );
        let branches: Vec<(&Expr, Type)> = match (&tail.kind, &ty) {
            (ExprKind::Tuple(items), Type::Tuple(slots))
                if !for_each && items.len() == slots.len() =>
            {
                items.iter().zip(slots.iter().cloned()).collect()
            }
            _ => vec![(tail, ty.clone())],
        };
        let what = if for_each {
            "the value of a `par for` iteration"
        } else {
            "the value of a `par` branch"
        };
        for (at, t) in branches {
            self.check_cross_task_params(&t, what, &at.span);
            if matches!(t, Type::TypeVar(_) | Type::Error | Type::TypeParam(_)) {
                continue;
            }
            if let Err(path) = is_cross_task_safe_with(&t, &self.env.structs, &self.env.enums) {
                self.emit_cross_task_unsafe_value(what, &t, &path, &at.span);
            }
        }
    }

    /// Emit `E_NOT_CROSS_TASK` for a cross-task boundary site that
    /// transfers a *value* rather than capturing a named binding —
    /// `Channel.send(value)` and `with_provider[R](provider, …)` (Phase 6
    /// line 170 slice 3c). Unlike the spawn/par capture sites there is no
    /// captured binding name to anchor on, so `descr` carries the leading
    /// clause naming the site (e.g. `"value sent across a channel"` or
    /// `"provider for resource \`Clock\`"`). Shares the type-path /
    /// fix-it rendering with [`Self::emit_cross_task_unsafe`].
    ///
    /// Neither site has a sole-ownership carve-out: a channel transfers
    /// its value to an unknown receiving task (possibly many sends), and a
    /// provider is shared with a closure body that may run across spawned
    /// tasks. So this rejects the *full* cross-task-unsafe set including
    /// `shared struct` / `shared enum` — it does NOT apply the
    /// `SharedToPar` deferral that the par-block check uses (design.md
    /// line 1407 for `Channel`, line 7213 for `with_provider`).
    pub(super) fn emit_cross_task_unsafe_value(
        &mut self,
        descr: &str,
        value_ty: &Type,
        path: &CrossTaskUnsafePath,
        span: &Span,
    ) {
        let lead = format!(
            "{descr} (type `{ty}`) cannot cross a task boundary",
            descr = descr,
            ty = type_display(value_ty),
        );
        let msg = format_cross_task_diagnostic(&lead, value_ty, path);
        self.type_error(msg, *span, TypeErrorKind::CrossTaskUnsafeCapture);
    }
}

/// Slice 4 — render the `E_NOT_CROSS_TASK` diagnostic in the design.md
/// three-line shape: an `error` line carrying the site-specific lead
/// clause, a `note` line carrying the type-path location (which subfield
/// of the captured/transferred type reaches the unsafe leaf), and a
/// `help` line carrying the type-swap fix-it. `lead` is the error-line
/// body after the `error[E_NOT_CROSS_TASK]: ` code prefix (the spawn/par
/// capture sites and the channel/provider value sites build different
/// lead clauses; everything from the type path down is shared).
///
/// The lines are newline-joined into the single `TypeError.message`
/// string — the cli text renderer prints embedded newlines as-is, and
/// the JSON renderer escapes them, so no diagnostic-carrier refactor is
/// needed (the slice-3a single-line shape carried the same tokens; this
/// only reflows them onto labelled lines). Downstream consumers still
/// pivot on the `E0254` code and the fix-it text.
pub(super) fn format_cross_task_diagnostic(
    lead: &str,
    value_ty: &Type,
    path: &CrossTaskUnsafePath,
) -> String {
    let path_suffix = if path.path.is_empty() {
        String::new()
    } else {
        format!(" at {}", path.path.join(" -> "))
    };
    let help = path.fix_it.help_text(&path.unsafe_leaf);
    format!(
        "error[E_NOT_CROSS_TASK]: {lead}\n\
         note: type `{ty}` reaches `{unsafe_leaf}`{path_suffix}\n\
         help: {help}",
        lead = lead,
        ty = type_display(value_ty),
        unsafe_leaf = path.unsafe_leaf,
        path_suffix = path_suffix,
        help = help,
    )
}

// ── Capture walker ──────────────────────────────────────────────
//
// Free-standing helpers (do NOT take `&TypeChecker`) so the walker
// stays a pure AST function. Same role as
// `src/codegen/closures.rs::refs_in_expr` but at the typecheck layer
// and returning a (name, first-reference-span) pair so the diagnostic
// anchors at the actual leak site inside the body.

pub(super) fn collect_captures_expr(
    expr: &Expr,
    outer: &HashMap<String, Type>,
    shadows: &mut Vec<HashSet<String>>,
    out: &mut Vec<(String, Span)>,
    seen: &mut HashSet<String>,
) {
    match &expr.kind {
        ExprKind::Identifier(name)
            if !name_is_shadowed(name, shadows)
                && outer.contains_key(name)
                && !seen.contains(name) =>
        {
            seen.insert(name.clone());
            out.push((name.clone(), expr.span));
        }
        ExprKind::Identifier(_) => {}
        ExprKind::SelfValue
            if !name_is_shadowed("self", shadows)
                && outer.contains_key("self")
                && !seen.contains("self") =>
        {
            seen.insert("self".to_string());
            out.push(("self".to_string(), expr.span));
        }
        ExprKind::SelfValue => {}
        ExprKind::Binary { left, right, .. } => {
            collect_captures_expr(left, outer, shadows, out, seen);
            collect_captures_expr(right, outer, shadows, out, seen);
        }
        ExprKind::Unary { operand, .. } => {
            collect_captures_expr(operand, outer, shadows, out, seen);
        }
        ExprKind::Question(inner) => {
            collect_captures_expr(inner, outer, shadows, out, seen);
        }
        ExprKind::OptionalChain { object, args, .. } => {
            collect_captures_expr(object, outer, shadows, out, seen);
            if let Some(args) = args {
                for a in args {
                    collect_captures_expr(&a.value, outer, shadows, out, seen);
                }
            }
        }
        ExprKind::NilCoalesce { left, right } => {
            collect_captures_expr(left, outer, shadows, out, seen);
            collect_captures_expr(right, outer, shadows, out, seen);
        }
        ExprKind::Call { callee, args } => {
            collect_captures_expr(callee, outer, shadows, out, seen);
            for a in args {
                collect_captures_expr(&a.value, outer, shadows, out, seen);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            collect_captures_expr(object, outer, shadows, out, seen);
            for a in args {
                collect_captures_expr(&a.value, outer, shadows, out, seen);
            }
        }
        ExprKind::FieldAccess { object, .. } => {
            collect_captures_expr(object, outer, shadows, out, seen);
        }
        ExprKind::Index { object, index } => {
            collect_captures_expr(object, outer, shadows, out, seen);
            collect_captures_expr(index, outer, shadows, out, seen);
        }
        ExprKind::TupleIndex { object, .. } => {
            collect_captures_expr(object, outer, shadows, out, seen);
        }
        ExprKind::Cast { expr: inner, .. } => {
            collect_captures_expr(inner, outer, shadows, out, seen);
        }
        ExprKind::Tuple(elems) | ExprKind::ArrayLiteral(elems) => {
            for e in elems {
                collect_captures_expr(e, outer, shadows, out, seen);
            }
        }
        ExprKind::PrefixCollectionLiteral { items, .. } => {
            for e in items {
                collect_captures_expr(e, outer, shadows, out, seen);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            collect_captures_expr(value, outer, shadows, out, seen);
            collect_captures_expr(count, outer, shadows, out, seen);
        }
        ExprKind::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_captures_expr(k, outer, shadows, out, seen);
                collect_captures_expr(v, outer, shadows, out, seen);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                collect_captures_expr(&f.value, outer, shadows, out, seen);
            }
            if let Some(s) = spread {
                collect_captures_expr(s, outer, shadows, out, seen);
            }
        }
        ExprKind::Pipe { left, right } => {
            collect_captures_expr(left, outer, shadows, out, seen);
            collect_captures_expr(right, outer, shadows, out, seen);
        }
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            collect_captures_expr(condition, outer, shadows, out, seen);
            collect_captures_block(then_block, outer, shadows, out, seen);
            if let Some(eb) = else_branch {
                collect_captures_expr(eb, outer, shadows, out, seen);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_branch,
        } => {
            collect_captures_expr(value, outer, shadows, out, seen);
            shadows.push(pattern.binding_names().into_iter().collect());
            collect_captures_block(then_block, outer, shadows, out, seen);
            shadows.pop();
            if let Some(eb) = else_branch {
                collect_captures_expr(eb, outer, shadows, out, seen);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            collect_captures_expr(condition, outer, shadows, out, seen);
            collect_captures_block(body, outer, shadows, out, seen);
        }
        ExprKind::WhileLet {
            pattern,
            value,
            body,
            ..
        } => {
            collect_captures_expr(value, outer, shadows, out, seen);
            shadows.push(pattern.binding_names().into_iter().collect());
            collect_captures_block(body, outer, shadows, out, seen);
            shadows.pop();
        }
        ExprKind::Loop { body, .. } => {
            collect_captures_block(body, outer, shadows, out, seen);
        }
        ExprKind::For {
            pattern,
            iterable,
            body,
            ..
        } => {
            collect_captures_expr(iterable, outer, shadows, out, seen);
            shadows.push(pattern.binding_names().into_iter().collect());
            collect_captures_block(body, outer, shadows, out, seen);
            shadows.pop();
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_captures_expr(scrutinee, outer, shadows, out, seen);
            for arm in arms {
                shadows.push(arm.pattern.binding_names().into_iter().collect());
                if let Some(guard) = &arm.guard {
                    collect_captures_expr(guard, outer, shadows, out, seen);
                }
                collect_captures_expr(&arm.body, outer, shadows, out, seen);
                shadows.pop();
            }
        }
        ExprKind::Block(block)
        | ExprKind::Par(block)
        | ExprKind::Seq(block)
        | ExprKind::Try(block)
        | ExprKind::Unsafe(block) => {
            collect_captures_block(block, outer, shadows, out, seen);
        }
        ExprKind::LabeledBlock { body, .. } => {
            collect_captures_block(body, outer, shadows, out, seen);
        }
        ExprKind::Lock { body, .. } => {
            collect_captures_block(body, outer, shadows, out, seen);
        }
        ExprKind::Providers { bindings, body } => {
            for b in bindings {
                collect_captures_expr(&b.value, outer, shadows, out, seen);
            }
            collect_captures_block(body, outer, shadows, out, seen);
        }
        ExprKind::Closure { params, body, .. } => {
            // Nested closure — its own params shadow inside its body.
            // Capture set still flows out to the enclosing closure's
            // boundary check (the enclosing closure transitively
            // captures whatever the inner closure pulls from the
            // outer scope).
            let mut inner_params: HashSet<String> = HashSet::new();
            for p in params {
                for n in p.pattern.binding_names() {
                    inner_params.insert(n);
                }
            }
            shadows.push(inner_params);
            collect_captures_expr(body, outer, shadows, out, seen);
            shadows.pop();
        }
        ExprKind::Return(Some(e)) => {
            collect_captures_expr(e, outer, shadows, out, seen);
        }
        ExprKind::Return(None) => {}
        ExprKind::Break { value: Some(e), .. } => {
            collect_captures_expr(e, outer, shadows, out, seen);
        }
        ExprKind::Break { value: None, .. } => {}
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                collect_captures_expr(s, outer, shadows, out, seen);
            }
            if let Some(e) = end {
                collect_captures_expr(e, outer, shadows, out, seen);
            }
        }
        ExprKind::InterpolatedStringLit(parts) => {
            for p in parts {
                if let ParsedInterpolationPart::Expr(e, _) = p {
                    collect_captures_expr(e, outer, shadows, out, seen);
                }
            }
        }
        // Path callees / type-path expressions are not capture references
        // — `Foo.bar()` resolves through the type environment, not the
        // local scope.
        //
        // Leaf shapes (literals, `Continue`, `PipePlaceholder`,
        // `SelfType`, `Error`, `OffsetOf`) have no nested captures.
        _ => {}
    }
}

fn collect_captures_block(
    block: &Block,
    outer: &HashMap<String, Type>,
    shadows: &mut Vec<HashSet<String>>,
    out: &mut Vec<(String, Span)>,
    seen: &mut HashSet<String>,
) {
    shadows.push(HashSet::new());
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let { pattern, value, .. } => {
                collect_captures_expr(value, outer, shadows, out, seen);
                if let Some(top) = shadows.last_mut() {
                    for n in pattern.binding_names() {
                        top.insert(n);
                    }
                }
            }
            StmtKind::LetUninit { name, .. } => {
                if let Some(top) = shadows.last_mut() {
                    top.insert(name.clone());
                }
            }
            StmtKind::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                collect_captures_expr(value, outer, shadows, out, seen);
                collect_captures_block(else_block, outer, shadows, out, seen);
                if let Some(top) = shadows.last_mut() {
                    for n in pattern.binding_names() {
                        top.insert(n);
                    }
                }
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                collect_captures_block(body, outer, shadows, out, seen);
            }
            StmtKind::Assign { target, value } => {
                collect_captures_expr(target, outer, shadows, out, seen);
                collect_captures_expr(value, outer, shadows, out, seen);
            }
            StmtKind::CompoundAssign { target, value, .. } => {
                collect_captures_expr(target, outer, shadows, out, seen);
                collect_captures_expr(value, outer, shadows, out, seen);
            }
            StmtKind::Expr(e) => {
                collect_captures_expr(e, outer, shadows, out, seen);
            }
        }
    }
    if let Some(final_expr) = &block.final_expr {
        collect_captures_expr(final_expr, outer, shadows, out, seen);
    }
    shadows.pop();
}

fn name_is_shadowed(name: &str, shadows: &[HashSet<String>]) -> bool {
    shadows.iter().any(|s| s.contains(name))
}

impl super::TypeChecker<'_> {
    /// design.md § Module-Level Bindings — the closure passed to
    /// `LazyLock.new` "may only capture other module-level compile-time
    /// bindings; captures of runtime state are a compile error".
    /// B-2026-08-26-15.
    ///
    /// The restriction was specified and shipped unenforced: a closure
    /// capturing a function local was accepted silently. Nothing miscompiled
    /// — all three backends agree on the capturing form and produce the same
    /// correct value — so what was missing is precisely the compile error the
    /// spec promises, which is why the row is `low` and why this change adds a
    /// rejection rather than repairing behaviour.
    ///
    /// SCOPE: only the LOCAL `let c: LazyLock[T] = LazyLock.new(|| …)` form can
    /// trip this. At module scope there are no locals in the snapshot, so the
    /// walk finds nothing and the rule is inert — module-level initializers are
    /// already policed by `check_module_binding_init`, which is a different and
    /// stricter question (is the initializer a compile-time constant at all).
    ///
    /// Reuses `collect_captures_expr` — the same shadow-aware walker the
    /// `spawn` / `par` cross-task checks use. That walker, rather than
    /// `gpu_safe.rs`'s, because it is not specialized to a type predicate and
    /// it returns each capture's FIRST-REFERENCE span, so the diagnostic
    /// anchors inside the closure body at the offending name instead of at the
    /// closure as a whole.
    pub(super) fn check_lazylock_init_captures(&mut self, closure_expr: &Expr, call_span: &Span) {
        let ExprKind::Closure { params, body, .. } = &closure_expr.kind else {
            return;
        };
        let outer_snapshot = self.flatten_local_scope_snapshot();
        if outer_snapshot.is_empty() {
            return;
        }
        let mut closure_param_names: HashSet<String> = HashSet::new();
        for p in params {
            for n in p.pattern.binding_names() {
                closure_param_names.insert(n);
            }
        }
        let mut captures: Vec<(String, Span)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut shadow_stack: Vec<HashSet<String>> = vec![closure_param_names];
        collect_captures_expr(
            body,
            &outer_snapshot,
            &mut shadow_stack,
            &mut captures,
            &mut seen,
        );
        for (name, anchor_span) in captures {
            // Fall back to the call span when the capture's own reference
            // carries no width — same fallback the cross-task sites use.
            let anchor = if anchor_span.length == 0 {
                *call_span
            } else {
                anchor_span
            };
            self.type_error(
                format!(
                    "error[E_LAZYLOCK_RUNTIME_CAPTURE]: the closure passed to \
                     `LazyLock.new` may only capture module-level compile-time \
                     bindings, but it captures the local `{name}`. The cell is \
                     initialized once, on first access, so a captured local \
                     would fix the value of a binding whose lifetime is shorter \
                     than the cell's. hint: make `{name}` a module-level binding, \
                     or compute the value inside the closure"
                ),
                anchor,
                TypeErrorKind::LazyLockRuntimeCapture,
            );
        }
    }
}
