//! AST-rewriting pre-resolve passes that eliminate sugar so downstream
//! phases only see the canonical form.
//!
//! Today this houses one pass: slice 2 of the `impl Trait` epic —
//! argument-position `impl Trait` desugars to a fresh anonymous generic
//! parameter on the enclosing function. See `docs/design.md § `impl
//! Trait` (Existential Types)` and `phase-5-diagnostics.md` line 395.
//!
//! Pipeline placement: between [`crate::parse`] and [`crate::resolve`].
//! The compilation drivers in `lib.rs` and `cli.rs` invoke
//! [`desugar_program`] on the mutable `Program` before resolution; the
//! formatter path deliberately skips this pass so `impl Trait` round-trips
//! verbatim.

use crate::ast::*;
use crate::token::Span;

/// Run every AST-rewriting pre-resolve pass over `program` in place.
/// Today: argument-position `impl Trait` desugar (slice 2) and
/// parallel/destructuring-assignment desugar.
pub fn desugar_program(program: &mut Program) {
    // A block's `const` (B-2026-11-08-60) becomes a module-scope constant
    // FIRST, so the constant-pattern rewrite below and every later pass see
    // only module constants.
    crate::block_consts::hoist_block_consts(program);
    // `select { .. }` (core-semantics §11.11) FIRST, so every pass after it
    // sees only the loop and `match` it stands for.
    crate::select_desugar::desugar_selects(program);
    // A named constant in a pattern is its value, never a binding
    // (B-2026-11-06-16); before anything reads a pattern's bindings.
    crate::const_patterns::rewrite_const_patterns(program);
    hoist_assoc_bindings_in_program(program);
    synthesize_default_impls(program);
    synthesize_trait_default_methods(program);
    // `Self.f(..)`, `Self.B(x)` and the pattern `Self.A` in an `impl`, the
    // copied default bodies included, become paths through the type's name
    // (B-2026-11-18-40).
    crate::self_paths::desugar_self_paths(program);
    // A struct literal or struct pattern through a type alias names the
    // struct (B-2026-11-19-8).
    crate::alias_paths::desugar_alias_paths(program);
    synthesize_user_hash_byte_wrappers(program);
    propagate_codegen_hints(program);
    desugar_impl_trait_args_in_program(program);
    desugar_stmt_rewrites_in_program(program);
    desugar_multiversion_in_program(program);
    // Call-site default-parameter fill (B-2026-08-17-19). Runs LAST so calls
    // inside synthesized bodies (trait default methods, multiversion thunks)
    // are filled too.
    crate::default_args::fill_default_args_in_program(program);
    // Struct functional update (B-2026-08-21-18): `P { x: 1, ..base }` becomes
    // the explicit field copies it stands for. Runs LAST so a spread inside a
    // synthesized body (trait default method, multiversion thunk) is expanded
    // too, on the same rule as the default-arg fill above.
    crate::struct_spread::expand_struct_spreads(program);
}

/// Hoist every inline associated-type binding written inside a trait bound
/// (`[I: Iterator[Item = T]]`, `where I: Iterator[Item = T]`) into the
/// equivalent `WhereConstraint::AssocTypeEq` on the enclosing item
/// (B-2026-08-21-9).
///
/// design.md writes the inline form on 43 lines — the Vec/Map/SortedMap
/// stdlib method tables among them — and syntax.md's own prose uses it, but
/// syntax.md's `TRAIT_BOUND` grammar never defined it and the parser
/// implemented the grammar. The WHERE-CLAUSE spelling (`where I.Item = T`)
/// was already accepted and fully wired, so the surface syntax is lowered
/// onto it rather than given semantics of its own: after this pass no
/// `TraitBound::assoc_bindings` is ever non-empty, and every downstream
/// consumer — declaration-site validation, call-site discharge, the
/// resolver, the formatter, the catalog — sees only the constraint form it
/// already handles.
///
/// Runs FIRST in `desugar_program` so the later passes (which synthesize
/// items and rewrite `impl Trait` arguments) operate on already-hoisted
/// input.
fn hoist_assoc_bindings_in_program(program: &mut Program) {
    for item in &mut program.items {
        match item {
            Item::Function(f) => hoist_fn_assoc_bindings(f),
            Item::StructDef(s) => {
                hoist_bounds_into_where(&mut s.generic_params, &mut s.where_clause)
            }
            Item::EnumDef(e) => hoist_bounds_into_where(&mut e.generic_params, &mut e.where_clause),
            Item::TraitDef(t) => {
                hoist_bounds_into_where(&mut t.generic_params, &mut t.where_clause);
                for ti in &mut t.items {
                    if let TraitItem::Method(m) = ti {
                        hoist_bounds_into_where(&mut m.generic_params, &mut m.where_clause);
                    }
                }
            }
            Item::ImplBlock(b) => {
                hoist_bounds_into_where(&mut b.generic_params, &mut b.where_clause);
                for ii in &mut b.items {
                    if let ImplItem::Method(m) = ii {
                        hoist_fn_assoc_bindings(m);
                    }
                }
            }
            _ => {}
        }
    }
}

fn hoist_fn_assoc_bindings(f: &mut Function) {
    hoist_bounds_into_where(&mut f.generic_params, &mut f.where_clause);
}

/// Drain the bindings off every bound in `generic_params` and in the where
/// clause's own `TypeBound`s, appending one `AssocTypeEq` per binding.
///
/// The constraint's `type_name` is the parameter the bound applies to — `I`
/// for `I: Iterator[Item = T]` — which is why this runs here rather than in
/// `parse_trait_bound`: a bound does not know what it bounds.
fn hoist_bounds_into_where(
    generic_params: &mut Option<GenericParams>,
    where_clause: &mut Option<WhereClause>,
) {
    let mut hoisted: Vec<WhereConstraint> = Vec::new();

    if let Some(gp) = generic_params.as_mut() {
        for p in &mut gp.params {
            let owner = p.name.clone();
            for b in &mut p.bounds {
                drain_bound(&owner, b, &mut hoisted);
            }
        }
    }
    if let Some(wc) = where_clause.as_mut() {
        for c in &mut wc.constraints {
            if let WhereConstraint::TypeBound {
                type_name, bounds, ..
            } = c
            {
                let owner = type_name.clone();
                for b in bounds {
                    drain_bound(&owner, b, &mut hoisted);
                }
            }
        }
    }

    if hoisted.is_empty() {
        return;
    }
    match where_clause {
        Some(wc) => wc.constraints.extend(hoisted),
        // No `where` was written: synthesize one spanning the first
        // constraint, so diagnostics still point at real source.
        none => {
            let span = match &hoisted[0] {
                WhereConstraint::AssocTypeEq { span, .. } => *span,
                _ => Span::default(),
            };
            *none = Some(WhereClause {
                constraints: hoisted,
                span,
            });
        }
    }
}

fn drain_bound(owner: &str, bound: &mut TraitBound, out: &mut Vec<WhereConstraint>) {
    for binding in std::mem::take(&mut bound.assoc_bindings) {
        out.push(WhereConstraint::AssocTypeEq {
            type_name: owner.to_string(),
            assoc_name: binding.name,
            ty: binding.ty,
            span: binding.span,
            trait_name: bound.path.last().cloned(),
        });
    }
}

/// Where a `#[multiversion]` function lives — decides how the dispatch thunk
/// names its variants at the call site.
#[derive(Clone, Copy)]
enum MvHost {
    /// A module-level free function; variants are called `name$feat(args)`.
    Free,
    /// An impl method with a `self` receiver; variants are called
    /// `self.name$feat(args)` (a method call re-forwarding the receiver).
    SelfMethod,
}

/// Desugar `#[multiversion(baseline, "avx2", "avx512f")]` functions into
/// runtime-dispatched multiversioned variants (design.md § Multiversioning >
/// `cpu-baseline` and `#[multiversion]`). For `fn f(a, b) -> R { body }`:
///
///   * each listed feature becomes an `unsafe` clone tagged
///     `#[target_feature(enable = "<feat>")]`, named `f$<feat>`;
///   * a plain (safe) `f$baseline` clone carries the un-widened body;
///   * `f` itself is rewritten into a SAFE thunk that probes
///     `cpu.supports("<feat>")` — last-listed (widest) first — and calls the
///     matching variant in an `unsafe` block, falling back to `f$baseline`.
///
/// Reuses the shipped `#[target_feature]` codegen (per-function `target-features`
/// attribute) and the `cpu.supports` intrinsic — no core-pipeline change; the
/// synthesized variants and thunk are ordinary functions every later phase sees.
/// Scope (v1.1): **free functions AND `self`-receiver impl methods**, each
/// generic or not (a generic variant carries its `#[target_feature]` through
/// monomorphization — `declare_mono_function` re-emits the attribute). Params
/// must be simple bindings so the thunk can forward them by name. Associated
/// impl functions (no `self`) are rejected in the parser (`E_MULTIVERSION_ON_ASSOC`)
/// and so never reach this pass carrying the attribute.
fn desugar_multiversion_in_program(program: &mut Program) {
    let mut synthesized_free: Vec<Item> = Vec::new();
    for item in program.items.iter_mut() {
        match item {
            Item::Function(f) => {
                for v in desugar_multiversion_fn(f, MvHost::Free) {
                    synthesized_free.push(Item::Function(v));
                }
            }
            Item::ImplBlock(imp) => {
                let mut synthesized_methods: Vec<ImplItem> = Vec::new();
                for it in imp.items.iter_mut() {
                    if let ImplItem::Method(m) = it {
                        // Only `self`-receiver methods are in scope; a no-`self`
                        // associated fn carrying `#[multiversion]` was rejected
                        // at parse, so there is nothing to act on for it here.
                        if m.self_param.is_some() {
                            for v in desugar_multiversion_fn(m, MvHost::SelfMethod) {
                                synthesized_methods.push(ImplItem::Method(Box::new(v)));
                            }
                        }
                    }
                }
                imp.items.extend(synthesized_methods);
            }
            _ => {}
        }
    }
    program.items.extend(synthesized_free);
}

/// Rewrite one `#[multiversion]` function `f` in place into its dispatch thunk
/// and return the freshly synthesized `$baseline` + per-feature variant clones
/// for the caller to splice next to it (as free items or impl methods per
/// `host`). Returns an empty vec — leaving `f` untouched — for a fn that does
/// not carry the attribute or is a malformed/out-of-scope shape the parser
/// already reported (empty feature list, non-binding params).
fn desugar_multiversion_fn(f: &mut Function, host: MvHost) -> Vec<Function> {
    let Some(features) = multiversion_feature_list(&f.attributes) else {
        return Vec::new();
    };
    if features.is_empty()
        || !f
            .params
            .iter()
            .all(|p| matches!(p.pattern.kind, PatternKind::Binding(_)))
    {
        return Vec::new();
    }
    let base = f.name.clone();
    let sp = f.span;
    // Forward each (non-self) param to the variant by name. `self` is carried
    // implicitly by the `self.name$feat(...)` receiver on the method path.
    let fwd: Vec<CallArg> = f
        .params
        .iter()
        .map(|p| {
            let PatternKind::Binding(n) = &p.pattern.kind else {
                unreachable!("guarded above")
            };
            CallArg {
                label: None,
                mut_marker: false,
                mut_marker_span: None,
                value: mv_ident(n, sp),
                span: sp,
            }
        })
        .collect();

    let mut synthesized: Vec<Function> = Vec::new();

    // Baseline clone: plain (safe), no multiversion attr.
    let mut baseline_fn = f.clone();
    baseline_fn.name = format!("{base}$baseline");
    baseline_fn
        .attributes
        .retain(|a| !a.is_bare("multiversion"));
    mv_allow_undocumented_unsafe(&mut baseline_fn, sp);
    synthesized.push(baseline_fn);

    // Per-feature clone: unsafe + `#[target_feature(enable = "<feat>")]`.
    for feat in &features {
        let mut vf = f.clone();
        vf.name = format!("{base}${feat}");
        vf.is_unsafe = true;
        vf.attributes.retain(|a| !a.is_bare("multiversion"));
        vf.attributes.push(mv_target_feature_attr(feat, sp));
        mv_allow_undocumented_unsafe(&mut vf, sp);
        synthesized.push(vf);
    }

    // Rewrite `f` into the dispatch thunk. Build the nested if-else from the
    // inside out: innermost `else` = the baseline call; each feature (in
    // listed order) wraps the accumulator, so the LAST-listed feature ends
    // up outermost = checked first (list narrowest→widest per the design).
    f.attributes.retain(|a| !a.is_bare("multiversion"));
    mv_allow_undocumented_unsafe(f, sp);
    let variant_call = |name: &str| -> Expr {
        match host {
            MvHost::Free => mv_call(name, &fwd, sp),
            MvHost::SelfMethod => mv_self_method_call(name, &fwd, sp),
        }
    };
    let mut acc = variant_call(&format!("{base}$baseline"));
    for (i, feat) in features.iter().enumerate() {
        let feat_call = variant_call(&format!("{base}${feat}"));
        let unsafe_call = Expr {
            id: crate::ids::NodeId::DUMMY,
            kind: ExprKind::Unsafe(mv_block(feat_call, sp)),
            span: sp,
        };
        // Each `cpu.supports(...)` probe gets a DISTINCT span. In a generic body
        // the ownership checker tracks the namespace receiver `cpu` as an ordinary
        // binding, so two probes sharing one span collapse to "value `cpu` moved
        // here, used again here" (a same-place-reused false positive). Perturbing
        // the offset per feature keeps each `cpu` use a distinct program point —
        // exactly what hand-written `cpu.supports` calls on separate source lines
        // already are. No-op for the non-generic case (there `cpu` resolves to the
        // namespace and is never tracked).
        acc = Expr {
            id: crate::ids::NodeId::DUMMY,
            kind: ExprKind::If {
                condition: Box::new(mv_cpu_supports(feat, mv_distinct_span(&sp, i))),
                then_block: mv_block(unsafe_call, sp),
                else_branch: Some(Box::new(acc)),
            },
            span: sp,
        };
    }
    f.body = mv_block(acc, sp);
    synthesized
}

/// A copy of `base` with its `offset`/`column` bumped by `i` so successive
/// synthesized nodes occupy distinct program points (see the ownership-checker
/// note at the `#[multiversion]` dispatch-thunk construction). The perturbation
/// stays within the original function's source range and never surfaces in a
/// diagnostic for correct code.
fn mv_distinct_span(base: &Span, i: usize) -> Span {
    Span {
        line: base.line,
        column: base.column + i,
        offset: base.offset + i,
        length: base.length,
    }
}

fn mv_ident(name: &str, span: Span) -> Expr {
    Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Identifier(name.to_string()),
        span,
    }
}

fn mv_call(name: &str, args: &[CallArg], span: Span) -> Expr {
    Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Call {
            callee: Box::new(mv_ident(name, span)),
            args: args.to_vec(),
        },
        span,
    }
}

/// `self.<method>(args)` — the receiver-forwarding call the method-path dispatch
/// thunk uses to reach a sibling `$baseline` / `$<feat>` variant method. `self`
/// (the thunk's own receiver, in whatever mode the method declared) is passed
/// implicitly as the call's object; only the non-self params are forwarded.
fn mv_self_method_call(method: &str, args: &[CallArg], span: Span) -> Expr {
    Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::MethodCall {
            object: Box::new(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::SelfValue,
                span,
            }),
            method: method.to_string(),
            turbofish: None,
            args: args.to_vec(),
            args_close_span: span,
        },
        span,
    }
}

fn mv_block(tail: Expr, span: Span) -> Block {
    Block {
        stmts: Vec::new(),
        final_expr: Some(Box::new(tail)),
        span,
    }
}

fn mv_cpu_supports(feat: &str, span: Span) -> Expr {
    Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::MethodCall {
            object: Box::new(mv_ident("cpu", span)),
            method: "supports".to_string(),
            turbofish: None,
            args: vec![CallArg {
                label: None,
                mut_marker: false,
                mut_marker_span: None,
                value: Expr {
                    id: crate::ids::NodeId::DUMMY,
                    kind: ExprKind::StringLit(feat.to_string()),
                    span,
                },
                span,
            }],
            args_close_span: span,
        },
        span,
    }
}

/// `#[allow(undocumented_unsafe)]` — suppresses the `undocumented_unsafe` lint
/// on the compiler-synthesized multiversion family. The per-feature variants are
/// `unsafe fn`s (form-3 doc lint) and the dispatch thunk wraps each variant call
/// in a synthesized `unsafe { }` block (form-1 block lint); neither is
/// user-authored, so a "missing `# Safety`" warning on them is un-actionable
/// noise. Placed on every clone + the thunk. (A user's own `unsafe { }` inside a
/// `#[multiversion]` body is thereby also un-linted — an accepted trade for a hot
/// kernel whose whole point is the unsafe SIMD path.)
///
/// The lint reads a function's level from its `lint_overrides`, which the
/// parser fills from the attributes it parsed, so the override goes there
/// too: the attribute alone left both warnings in place (B-2026-11-25-69).
fn mv_allow_undocumented_unsafe(f: &mut Function, span: Span) {
    f.attributes.push(mv_allow_undocumented_unsafe_attr(span));
    f.lint_overrides.push(crate::lints::LintLevelOverride {
        span,
        level: crate::lints::LintLevel::Allow,
        lint: "undocumented_unsafe".to_string(),
    });
}

fn mv_allow_undocumented_unsafe_attr(span: Span) -> Attribute {
    Attribute {
        span,
        path: vec!["allow".to_string()],
        path_spans: vec![span],
        args: vec![AttrArg {
            name: None,
            value: Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Identifier("undocumented_unsafe".to_string()),
                span,
            }),
            span,
        }],
        string_value: None,
        effect_args: Vec::new(),
    }
}

fn mv_target_feature_attr(feat: &str, span: Span) -> Attribute {
    Attribute {
        span,
        path: vec!["target_feature".to_string()],
        path_spans: vec![span],
        args: vec![AttrArg {
            name: Some("enable".to_string()),
            value: Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::StringLit(feat.to_string()),
                span,
            }),
            span,
        }],
        string_value: None,
        effect_args: Vec::new(),
    }
}

/// Materialize trait **default method bodies** into every impl that does not
/// override them, so a default method is callable on an implementor without
/// the impl re-implementing it (B-2026-07-03-8). For `impl Tr for T` where
/// trait `Tr` declares `fn m(self) -> R { <default body> }` and the impl body
/// provides no `m`, this copies `m` (converted from its `TraitMethod` node to
/// the `Function` node an impl method carries) into the impl's items. All
/// downstream phases then see the default exactly as if the user had written
/// it in the impl — which is the one form that already worked end-to-end
/// (typecheck method resolution, `eval_method_call` dispatch, and codegen's
/// `make_impl_method_function` synthesis all key off the impl's item list).
/// `Self` in the copied body/signature resolves to the impl target through the
/// existing impl-method `Self` handling (`current_self_type` in the
/// typechecker, `rewrite_self_in_type_expr` in codegen).
///
/// Scope: only traits declared in the user program are consulted (baked
/// stdlib traits are spliced separately and carry their own default
/// machinery), and only methods with a body are candidates. Overriding impls
/// keep their own method (the `provided` guard). Runs pre-resolve so the
/// synthesized methods are visible to name resolution and every later phase.
///
/// **Generic traits** (`trait Box[T] { fn twice(self) -> T { .. } }`): the
/// copied default's `T` is out of scope in a concrete `impl Box[i64] for W`,
/// so the impl's trait-args are substituted through the copy first
/// (`substitute_trait_params_in_function`) — the trait's declared params zip
/// positionally against `impl Tr[Args]`'s type-args, and every mention of a
/// trait param in the copied method's param/return types, `where` clause, own
/// generic-param bounds, and body type-expressions (`T`-typed locals, casts,
/// `T::assoc()` paths) is rewritten to the concrete arg. A method's own
/// generic params (`fold[A]`) shadow any same-named trait param and are left
/// untouched. Non-generic traits pass through with an empty substitution —
/// byte-identical to the pre-generic behavior (B-2026-07-03-8 / -10).
/// Collect every trait's default-bodied methods (converted to the `Function`
/// shape an impl method carries) from `items`, keyed by trait name, into `out`.
/// Uses `entry().or_insert` so an earlier-collected trait of the same name wins
/// — user-declared traits are passed before the baked stdlib ones so a user
/// trait shadows a same-named stdlib trait.
fn collect_trait_defaults_from_items(
    items: &[Item],
    out: &mut std::collections::HashMap<String, (Vec<String>, Vec<Function>)>,
) {
    for item in items {
        let Item::TraitDef(t) = item else { continue };
        let mut defaults = Vec::new();
        for ti in &t.items {
            if let TraitItem::Method(m) = ti {
                if m.body.is_some() {
                    defaults.push(trait_method_to_function(m, t.stdlib_origin));
                }
            }
        }
        if defaults.is_empty() {
            continue;
        }
        let param_names = t
            .generic_params
            .as_ref()
            .map(|g| g.params.iter().map(|p| p.name.clone()).collect())
            .unwrap_or_default();
        out.entry(t.name.clone()).or_insert((param_names, defaults));
    }
}

fn synthesize_trait_default_methods(program: &mut Program) {
    use std::collections::{HashMap, HashSet};

    // trait name -> (declared generic-param names, default-bodied methods
    // already converted to the `Function` shape an `ImplItem::Method` carries).
    // User-declared traits are collected FIRST so a user trait shadows a
    // same-named baked stdlib trait (`.entry().or_insert`).
    let mut trait_defaults: HashMap<String, (Vec<String>, Vec<Function>)> = HashMap::new();
    collect_trait_defaults_from_items(&program.items, &mut trait_defaults);
    // Baked stdlib traits (`Reduce[T]` etc.) live in `STDLIB_PROGRAMS`, not the
    // user program, so a user `impl Reduce[T] for MyType` can only inherit their
    // default methods if we pull them in here explicitly (S6b-4). The spliced
    // copy is compiled as ordinary user code in the user program (its
    // `stdlib_origin` is cleared below), unlike the never-checked stdlib impl
    // bodies.
    for (_, sp) in crate::prelude::STDLIB_PROGRAMS.iter() {
        collect_trait_defaults_from_items(&sp.items, &mut trait_defaults);
    }
    if trait_defaults.is_empty() {
        return;
    }

    // How many impls each default body is copied into, by trait and method.
    let mut copies: HashMap<(String, String), usize> = HashMap::new();
    for item in &mut program.items {
        let Item::ImplBlock(imp) = item else { continue };
        // Snapshot the trait's name + type-args, releasing the borrow on
        // `imp.trait_name` before the mutable `imp.items` push below.
        let (trait_name, trait_args) = match &imp.trait_name {
            Some(p) => match p.segments.last() {
                Some(n) => (n.clone(), p.generic_args.clone()),
                None => continue,
            },
            None => continue,
        };
        let Some((param_names, defaults)) = trait_defaults.get(&trait_name) else {
            continue;
        };
        // Positional trait-arg substitution: `impl Tr[i64] for W` binds the
        // trait's declared param -> `i64`. Only `Type` args participate
        // (const/shape trait params carry no type-expr to substitute).
        let mut subst: HashMap<String, TypeExpr> = HashMap::new();
        if let Some(args) = &trait_args {
            for (name, arg) in param_names.iter().zip(args.iter()) {
                if let GenericArg::Type(te) = arg {
                    subst.insert(name.clone(), te.clone());
                }
            }
        }
        let provided: HashSet<String> = imp
            .items
            .iter()
            .filter_map(|it| match it {
                ImplItem::Method(m) => Some(m.name.clone()),
                _ => None,
            })
            .collect();
        for def_fn in defaults {
            if provided.contains(&def_fn.name) {
                continue;
            }
            let mut copy = def_fn.clone();
            // The spliced method is real code in the user program — resolve,
            // typecheck, ownership-check, and codegen must all process it (a
            // stdlib-origin default body would otherwise be skipped like the
            // never-checked baked impl bodies). Clear the flag; it is already
            // false for user-declared traits, so this is a no-op there.
            copy.stdlib_origin = false;
            if !subst.is_empty() {
                substitute_trait_params_in_function(&mut copy, &subst);
            }
            rename_generics_shadowing_the_impls(&mut copy, imp.generic_params.as_ref());
            imp.items.push(ImplItem::Method(Box::new(copy)));
            *copies
                .entry((trait_name.clone(), def_fn.name.clone()))
                .or_default() += 1;
        }
    }
    // The copies keep the default body's spans, so where two impls take one
    // a span-keyed table can hold only one copy's entry (B-2026-10-28-9).
    struct Spans<'s>(&'s mut rustc_hash::FxHashSet<crate::resolver::SpanKey>);
    impl crate::span_visitor::MutVisitor for Spans<'_> {
        fn span(&mut self, span: &mut crate::token::Span) {
            self.0.insert(crate::resolver::SpanKey::from_span(span));
        }
    }
    for ((trait_name, method), n) in copies {
        if n < 2 {
            continue;
        }
        let Some((_, defaults)) = trait_defaults.get(&trait_name) else {
            continue;
        };
        if let Some(def_fn) = defaults.iter().find(|f| f.name == method) {
            let mut body = def_fn.clone();
            crate::span_visitor::walk_function_mut_with(
                &mut body,
                &mut Spans(&mut program.default_copy_spans),
            );
        }
    }
}

/// A copied default method's own generic that shares a name with the impl's
/// (`fn pair[K]` in the trait, `impl[K: Clone] Tr for W[K]`) is renamed in
/// the copy, signature and body: downstream, type parameters are matched by
/// name, so the method's `K` and the impl's would merge (B-2026-10-21-34).
fn rename_generics_shadowing_the_impls(f: &mut Function, outer: Option<&GenericParams>) {
    let Some(outer) = outer else { return };
    let taken: std::collections::HashSet<String> = outer
        .params
        .iter()
        .map(|p| p.name.clone())
        .chain(
            f.generic_params
                .iter()
                .flat_map(|g| g.params.iter().map(|p| p.name.clone())),
        )
        .collect();
    let mut subst = std::collections::HashMap::new();
    for p in f
        .generic_params
        .iter_mut()
        .flat_map(|g| g.params.iter_mut())
    {
        if p.is_const || !outer.params.iter().any(|o| o.name == p.name) {
            continue;
        }
        let fresh = (1..)
            .map(|i| format!("{}{i}", p.name))
            .find(|n| !taken.contains(n))
            .expect("an unused name");
        let span = f.span;
        subst.insert(
            std::mem::replace(&mut p.name, fresh.clone()),
            TypeExpr {
                kind: TypeKind::Path(PathExpr {
                    segments: vec![fresh],
                    generic_args: None,
                    effect_args: None,
                    span,
                }),
                span,
            },
        );
    }
    if !subst.is_empty() {
        substitute_trait_params_in_function(f, &subst);
    }
}

/// Substitute trait type-params (`subst`: trait-param-name -> concrete
/// `TypeExpr`) throughout a copied default method — its param types, return
/// type, `where` clause, own generic-param bounds, and body — so a generic
/// trait's default body is a well-formed *concrete* impl method once spliced
/// into `impl Tr[ConcreteArgs] for T`. A method's OWN generic params (e.g.
/// `fold[A]`) shadow any same-named trait param and are excluded while walking
/// that method (B-2026-07-03-10).
fn substitute_trait_params_in_function(
    f: &mut Function,
    subst: &std::collections::HashMap<String, TypeExpr>,
) {
    use std::collections::HashMap;

    // Drop entries shadowed by the method's own generic params.
    let effective: HashMap<String, TypeExpr> = match &f.generic_params {
        Some(g) => {
            let owned: std::collections::HashSet<&str> =
                g.params.iter().map(|p| p.name.as_str()).collect();
            subst
                .iter()
                .filter(|(k, _)| !owned.contains(k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        }
        None => subst.clone(),
    };
    if effective.is_empty() {
        return;
    }

    for p in &mut f.params {
        p.ty = subst_type_expr(&p.ty, &effective);
    }
    if let Some(rt) = f.return_type.take() {
        f.return_type = Some(subst_type_expr(&rt, &effective));
    }
    // A method's own generic-param bounds may reference a trait param in their
    // generic-args (`fold[A: From[T]]`); substitute those, leaving the param
    // names themselves alone.
    if let Some(g) = f.generic_params.as_mut() {
        for gp in &mut g.params {
            for b in &mut gp.bounds {
                subst_trait_bound(b, &effective);
            }
        }
    }
    // `where` constraints subjected on a substituted trait param become
    // concrete after substitution and are redundant on a concrete method —
    // drop them; substitute inside the ones kept (keyed on the method's own
    // params).
    if let Some(w) = f.where_clause.as_mut() {
        w.constraints
            .retain(|c| !where_constraint_subject_is_substituted(c, &effective));
        for c in &mut w.constraints {
            subst_where_constraint(c, &effective);
        }
    }
    subst_block(&mut f.body, &effective);
}

/// Map-keyed twin of `codegen::helpers::rewrite_self_in_type_expr`: replace a
/// bare single-segment type-param reference with its concrete `TypeExpr`,
/// recursing through every compound type form and generic-argument position.
pub(crate) fn subst_type_expr(
    te: &TypeExpr,
    subst: &std::collections::HashMap<String, TypeExpr>,
) -> TypeExpr {
    let kind = match &te.kind {
        TypeKind::Path(p) => {
            if p.segments.len() == 1 && p.generic_args.is_none() {
                if let Some(replacement) = subst.get(&p.segments[0]) {
                    // Substitute the whole node, keeping the reference's span.
                    return TypeExpr {
                        kind: replacement.kind.clone(),
                        span: te.span,
                    };
                }
            }
            // An applied name (`Tx[i64]`) whose replacement is a bare name
            // (an import alias's `Sender`, B-2026-11-23-14) is that name
            // applied to the same arguments. A type parameter takes no
            // arguments, so the trait substitution never meets this.
            let mut segments = p.segments.clone();
            if segments.len() == 1 {
                if let Some(TypeKind::Path(r)) = subst.get(&segments[0]).map(|r| &r.kind) {
                    if r.segments.len() == 1 && r.generic_args.is_none() {
                        segments[0] = r.segments[0].clone();
                    }
                }
            }
            TypeKind::Path(PathExpr {
                segments,
                generic_args: p.generic_args.as_ref().map(|args| {
                    args.iter()
                        .map(|a| match a {
                            GenericArg::Type(t) => GenericArg::Type(subst_type_expr(t, subst)),
                            other => other.clone(),
                        })
                        .collect()
                }),
                effect_args: p.effect_args.clone(),
                span: p.span,
            })
        }
        TypeKind::Tuple(elems) => {
            TypeKind::Tuple(elems.iter().map(|e| subst_type_expr(e, subst)).collect())
        }
        TypeKind::Array { element, size } => TypeKind::Array {
            element: Box::new(subst_type_expr(element, subst)),
            size: size.clone(),
        },
        TypeKind::Pointer { is_mut, inner } => TypeKind::Pointer {
            is_mut: *is_mut,
            inner: Box::new(subst_type_expr(inner, subst)),
        },
        TypeKind::Ref(inner) => TypeKind::Ref(Box::new(subst_type_expr(inner, subst))),
        TypeKind::MutRef(inner) => TypeKind::MutRef(Box::new(subst_type_expr(inner, subst))),
        TypeKind::MutSlice(inner) => TypeKind::MutSlice(Box::new(subst_type_expr(inner, subst))),
        TypeKind::Weak(inner) => TypeKind::Weak(Box::new(subst_type_expr(inner, subst))),
        TypeKind::FnType {
            params,
            return_type,
            effect_spec,
            is_once,
            own_params,
        } => TypeKind::FnType {
            params: params.iter().map(|p| subst_type_expr(p, subst)).collect(),
            return_type: return_type
                .as_ref()
                .map(|r| Box::new(subst_type_expr(r, subst))),
            effect_spec: effect_spec.clone(),
            is_once: *is_once,
            own_params: own_params.clone(),
        },
        _ => te.kind.clone(),
    };
    TypeExpr {
        kind,
        span: te.span,
    }
}

/// Substitute trait params inside a `TraitBound`'s generic-args (the bound's
/// path/name is a trait name, never a type param, so it is left alone).
pub(crate) fn subst_trait_bound(
    b: &mut TraitBound,
    subst: &std::collections::HashMap<String, TypeExpr>,
) {
    if let Some(args) = b.generic_args.as_mut() {
        for a in args.iter_mut() {
            if let GenericArg::Type(t) = a {
                *t = subst_type_expr(t, subst);
            }
        }
    }
}

/// Does a `where` constraint's subject name a substituted trait param? Such a
/// constraint (`where T: Add` with `T -> i64`) is redundant on the concrete
/// synthesized method and is dropped rather than rewritten to `i64: Add`.
fn where_constraint_subject_is_substituted(
    c: &WhereConstraint,
    subst: &std::collections::HashMap<String, TypeExpr>,
) -> bool {
    match c {
        WhereConstraint::TypeBound { type_name, .. }
        | WhereConstraint::AssocTypeEq { type_name, .. } => subst.contains_key(type_name),
        _ => false,
    }
}

/// Substitute trait params inside the `where` constraints kept after the
/// subject-dropped filter (those keyed on the method's own generic params).
pub(crate) fn subst_where_constraint(
    c: &mut WhereConstraint,
    subst: &std::collections::HashMap<String, TypeExpr>,
) {
    match c {
        WhereConstraint::TypeBound { bounds, .. } => {
            for b in bounds.iter_mut() {
                subst_trait_bound(b, subst);
            }
        }
        WhereConstraint::AssocTypeEq { ty, .. } => {
            *ty = subst_type_expr(ty, subst);
        }
        WhereConstraint::ProjectionBound {
            projection, bounds, ..
        } => {
            *projection = subst_type_expr(projection, subst);
            for b in bounds.iter_mut() {
                subst_trait_bound(b, subst);
            }
        }
        WhereConstraint::ConstPredicate { .. } => {}
    }
}

/// Rewrite a leading path segment that names a substituted trait param to the
/// concrete type's leaf name — `T::zero` -> `Cnt::zero`, `T { .. }` -> `Cnt
/// { .. }`. Only fires when the concrete arg is itself a bare single-segment
/// type name (a primitive or plain nominal); a container arg like `Vec[i64]`
/// has no single leaf to graft into a `::`-path, so the segment is left as-is
/// (its generic-args are still substituted by the caller). `qualified_only`
/// skips bare single-segment value paths (an ordinary identifier is never a
/// type param) — set false for type-constructor positions (struct literals).
pub(crate) fn subst_leading_type_name(
    segments: &mut [String],
    subst: &std::collections::HashMap<String, TypeExpr>,
    qualified_only: bool,
) {
    if qualified_only && segments.len() < 2 {
        return;
    }
    let Some(first) = segments.first() else {
        return;
    };
    let Some(replacement) = subst.get(first) else {
        return;
    };
    let TypeKind::Path(p) = &replacement.kind else {
        return;
    };
    if p.segments.len() == 1 && p.generic_args.is_none() {
        segments[0] = p.segments[0].clone();
    }
}

pub(crate) fn subst_block(block: &mut Block, subst: &std::collections::HashMap<String, TypeExpr>) {
    for stmt in &mut block.stmts {
        subst_stmt(stmt, subst);
    }
    if let Some(e) = &mut block.final_expr {
        subst_expr(e, subst);
    }
}

fn subst_stmt(stmt: &mut Stmt, subst: &std::collections::HashMap<String, TypeExpr>) {
    match &mut stmt.kind {
        StmtKind::Let { ty, value, .. } => {
            if let Some(t) = ty.as_mut() {
                *t = subst_type_expr(t, subst);
            }
            subst_expr(value, subst);
        }
        StmtKind::LetUninit { ty, .. } => {
            *ty = subst_type_expr(ty, subst);
        }
        StmtKind::LetElse {
            ty,
            value,
            else_block,
            ..
        } => {
            if let Some(t) = ty.as_mut() {
                *t = subst_type_expr(t, subst);
            }
            subst_expr(value, subst);
            subst_block(else_block, subst);
        }
        StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => subst_block(body, subst),
        StmtKind::Assign { target, value } => {
            subst_expr(target, subst);
            subst_expr(value, subst);
        }
        StmtKind::CompoundAssign { target, value, .. } => {
            subst_expr(target, subst);
            subst_expr(value, subst);
        }
        StmtKind::MultiAssign { targets, values } => {
            // Not yet desugared at this pass (multi-assign runs later); walk
            // both sides so any `T`-typed cast/annotation inside is rewritten.
            for t in targets.iter_mut() {
                subst_expr(t, subst);
            }
            for v in values.iter_mut() {
                subst_expr(v, subst);
            }
        }
        StmtKind::Expr(e) => subst_expr(e, subst),
    }
}

/// Substitute trait params through every type-expression and type-naming path
/// segment reachable from `expr`, recursing into all sub-expressions. Mirrors
/// `walk_expr`'s variant coverage; the type-bearing arms (`Path`, `Cast`,
/// `OffsetOf`, `MethodCall` turbofish, `Closure` param annotations,
/// `StructLiteral` path) additionally rewrite their type positions.
pub(crate) fn subst_expr(expr: &mut Expr, subst: &std::collections::HashMap<String, TypeExpr>) {
    match &mut expr.kind {
        ExprKind::Integer(..)
        | ExprKind::Float(..)
        | ExprKind::CharLit(..)
        | ExprKind::ByteLit(..)
        | ExprKind::ByteStringLit(..)
        | ExprKind::StringLit(..)
        | ExprKind::CStringLit { .. }
        | ExprKind::Bool(..)
        | ExprKind::Identifier(..)
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::PipePlaceholder
        | ExprKind::Continue { .. }
        | ExprKind::Error => {}

        ExprKind::Path {
            segments,
            generic_args,
        } => {
            subst_leading_type_name(segments, subst, /* qualified_only */ true);
            if let Some(args) = generic_args.as_mut() {
                for a in args.iter_mut() {
                    if let GenericArg::Type(t) = a {
                        *t = subst_type_expr(t, subst);
                    }
                }
            }
        }
        ExprKind::OffsetOf { ty, .. } => {
            *ty = subst_type_expr(ty, subst);
        }
        ExprKind::Cast { expr: e, ty } => {
            subst_expr(e, subst);
            *ty = subst_type_expr(ty, subst);
        }
        ExprKind::InterpolatedStringLit(parts) => {
            for part in parts.iter_mut() {
                if let ParsedInterpolationPart::Expr(e, _) = part {
                    subst_expr(e, subst);
                }
            }
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::NilCoalesce { left, right }
        | ExprKind::Pipe { left, right } => {
            subst_expr(left, subst);
            subst_expr(right, subst);
        }
        ExprKind::Unary { operand, .. } => subst_expr(operand, subst),
        ExprKind::Question(e) => subst_expr(e, subst),
        ExprKind::OptionalChain { object, args, .. } => {
            subst_expr(object, subst);
            if let Some(args) = args {
                for a in args.iter_mut() {
                    subst_expr(&mut a.value, subst);
                }
            }
        }
        ExprKind::Call { callee, args } => {
            subst_expr(callee, subst);
            for a in args.iter_mut() {
                subst_expr(&mut a.value, subst);
            }
        }
        ExprKind::MethodCall {
            object,
            turbofish,
            args,
            ..
        } => {
            subst_expr(object, subst);
            if let Some(tf) = turbofish.as_mut() {
                for t in tf.iter_mut() {
                    *t = subst_type_expr(t, subst);
                }
            }
            for a in args.iter_mut() {
                subst_expr(&mut a.value, subst);
            }
        }
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            subst_expr(object, subst)
        }
        ExprKind::Index { object, index } => {
            subst_expr(object, subst);
            subst_expr(index, subst);
        }
        ExprKind::Block(b) | ExprKind::Comptime(b) => subst_block(b, subst),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            subst_expr(condition, subst);
            subst_block(then_block, subst);
            if let Some(e) = else_branch {
                subst_expr(e, subst);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            subst_expr(value, subst);
            subst_block(then_block, subst);
            if let Some(e) = else_branch {
                subst_expr(e, subst);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            subst_expr(scrutinee, subst);
            for arm in arms.iter_mut() {
                if let Some(g) = &mut arm.guard {
                    subst_expr(g, subst);
                }
                subst_expr(&mut arm.body, subst);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            subst_expr(condition, subst);
            subst_block(body, subst);
        }
        ExprKind::WhileLet { value, body, .. } => {
            subst_expr(value, subst);
            subst_block(body, subst);
        }
        ExprKind::For { iterable, body, .. } => {
            subst_expr(iterable, subst);
            subst_block(body, subst);
        }
        ExprKind::Loop { body, .. } => subst_block(body, subst),
        ExprKind::LabeledBlock { body, .. } => subst_block(body, subst),
        ExprKind::Closure { params, body, .. } => {
            for p in params.iter_mut() {
                if let Some(t) = p.ty.as_mut() {
                    *t = subst_type_expr(t, subst);
                }
            }
            subst_expr(body, subst);
        }
        ExprKind::Return(opt) => {
            if let Some(e) = opt {
                subst_expr(e, subst);
            }
        }
        ExprKind::Break { value, .. } => {
            if let Some(e) = value {
                subst_expr(e, subst);
            }
        }
        ExprKind::Tuple(items)
        | ExprKind::ArrayLiteral(items)
        | ExprKind::PrefixCollectionLiteral { items, .. } => {
            for e in items.iter_mut() {
                subst_expr(e, subst);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            subst_expr(value, subst);
            subst_expr(count, subst);
        }
        ExprKind::MapLiteral { entries: pairs, .. } => {
            for (k, v) in pairs.iter_mut() {
                subst_expr(k, subst);
                subst_expr(v, subst);
            }
        }
        ExprKind::StructLiteral {
            path,
            fields,
            spread,
            ..
        } => {
            // A struct-literal path is a type-constructor position, so a bare
            // single-segment `T { .. }` is a type param too (qualified_only =
            // false).
            subst_leading_type_name(path, subst, /* qualified_only */ false);
            for f in fields.iter_mut() {
                subst_expr(&mut f.value, subst);
            }
            if let Some(s) = spread {
                subst_expr(s, subst);
            }
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                subst_expr(s, subst);
            }
            if let Some(e) = end {
                subst_expr(e, subst);
            }
        }
        ExprKind::Unsafe(b) | ExprKind::Try(b) | ExprKind::Seq(b) | ExprKind::Par(b) => {
            subst_block(b, subst)
        }
        ExprKind::Lock { mutex, body, .. } => {
            subst_expr(mutex, subst);
            subst_block(body, subst);
        }
        ExprKind::Providers { bindings, body } => {
            for bnd in bindings.iter_mut() {
                subst_expr(&mut bnd.value, subst);
            }
            subst_block(body, subst);
        }
    }
}

/// Convert a default-bodied `TraitMethod` into the `Function` node an impl
/// method carries. Mirrors the synthesis in `TypeChecker::check_trait_def`
/// but preserves the codegen-relevant markers (`unsafe`, `#[track_caller]`,
/// inline/cold/gpu hints, deprecation/unstable, attributes) so a synthesized
/// default behaves like a hand-written impl method. Only called for methods
/// whose `body` is `Some`.
pub(crate) fn trait_method_to_function(m: &TraitMethod, stdlib_origin: bool) -> Function {
    Function {
        span: m.span,
        attributes: m.attributes.clone(),
        doc_comment: m.doc_comment.clone(),
        is_pub: false,
        is_private: false,
        is_unsafe: m.is_unsafe,
        is_comptime: false,
        name: m.name.clone(),
        generic_params: m.generic_params.clone(),
        params: m.params.clone(),
        self_param: m.self_param.clone(),
        // Trait methods carry no `frozen` receiver (stage 2.7 is impl-only).
        self_is_frozen: false,
        self_is_own: m.self_is_own,
        self_span: None,
        return_type: m.return_type.clone(),
        effects: m.effects.clone(),
        requires: m.requires.clone(),
        ensures: m.ensures.clone(),
        where_clause: m.where_clause.clone(),
        body: m.body.clone().expect("caller guards on body.is_some()"),
        stdlib_origin,
        deprecation: m.deprecation.clone(),
        unstable: m.unstable.clone(),
        is_track_caller: m.is_track_caller,
        inline_hint: m.inline_hint,
        is_cold: m.is_cold,
        is_gpu: m.is_gpu,
        lint_overrides: Vec::new(),
        profile_compat: Vec::new(),
        no_effect: Vec::new(),
        abi: None,
    }
}

// ── Codegen-hint trait → impl propagation ────────────────────────
//
// A codegen-hint attribute (`#[inline]` / `#[inline(always)]` /
// `#[inline(never)]` / `#[cold]`) on a trait *method declaration*
// applies to every impl of that method unless the impl carries its own
// override — last-writer-wins, paralleling `#[track_caller]` (design.md
// § Codegen Hint Attributes > "Where they may appear"). The two axes
// (inline / cold) propagate independently: an impl that sets only its
// own `#[inline(never)]` still inherits the trait's `#[cold]`.
//
// Trait resolution at this pre-resolve stage is by name only — the last
// segment of the impl's `trait_name` path matched against `TraitDef`s in
// the same program. That covers same-program trait + impl (the common
// case and the v1 floor); cross-package trait hints are not propagated
// here (additive-later, alongside cross-package IR inlining).
fn propagate_codegen_hints(program: &mut Program) {
    use std::collections::HashMap;

    // trait name → (method name → (inline_hint, is_cold)), only for
    // trait methods that actually carry a hint.
    let mut trait_hints: HashMap<String, HashMap<String, (Option<InlineHint>, bool)>> =
        HashMap::new();
    for item in &program.items {
        if let Item::TraitDef(t) = item {
            for ti in &t.items {
                if let TraitItem::Method(m) = ti {
                    if m.inline_hint.is_some() || m.is_cold {
                        trait_hints
                            .entry(t.name.clone())
                            .or_default()
                            .insert(m.name.clone(), (m.inline_hint, m.is_cold));
                    }
                }
            }
        }
    }
    if trait_hints.is_empty() {
        return;
    }

    for item in &mut program.items {
        let Item::ImplBlock(imp) = item else { continue };
        let Some(trait_path) = &imp.trait_name else {
            continue;
        };
        let Some(trait_name) = trait_path.segments.last() else {
            continue;
        };
        let Some(methods) = trait_hints.get(trait_name) else {
            continue;
        };
        for ii in &mut imp.items {
            if let ImplItem::Method(m) = ii {
                if let Some(&(hint, cold)) = methods.get(&m.name) {
                    if m.inline_hint.is_none() {
                        m.inline_hint = hint;
                    }
                    if !m.is_cold {
                        m.is_cold = cold;
                    }
                }
            }
        }
    }
}

// ── `#[derive(Default)]` → synthetic `default()` assoc fn ────────
//
// `#[derive(Default)] struct Config { ... }` does not, on its own, give
// the type a `Config.default()` associated function — the dispatch
// machinery for `Type.default()` only fires against a real `default`
// method in an impl block. This pass closes that gap by synthesizing an
// inherent impl:
//
//     impl Config { fn default() -> Config { Config { f1: <d1>, ... } } }
//
// where each field initializer `<di>` is the field type's "zero-like"
// value — `0` / `0.0` / `false` / `""` / `'\0'` for primitives, and a
// recursive `FieldType.default()` call for a nested user type that also
// carries a `default` (derive-synthesized or hand-written). Because the
// synthesized body is built entirely from ordinary struct/enum-literal
// and literal AST, every downstream phase (typecheck, interpreter,
// codegen) handles it through already-tested paths — no per-backend
// special-casing of `default`. Spec: book appendix C (`Default`):
// "calls `.default()` on each field in declaration order and constructs
// the struct. For enums, the `#[default]`-marked variant is used" — a
// `#[derive(Default)]` enum must mark exactly one field-less variant
// with `#[default]` (enforced by the typechecker's
// `validate_derive_default`); the synthesized body is `Enum.Variant`.
//
// Scope (v1 floor): primitives + nested user types. Generic types and
// container/generic-argument field types (`Vec[T]`, `Option[T]`, tuples,
// refs, arrays, …) are out of scope here — the pass declines to
// synthesize for them, and the typechecker's `validate_derive_default`
// emits the clean "field ... is not Default" diagnostic instead.
fn synthesize_default_impls(program: &mut Program) {
    use std::collections::HashSet;

    // Names that will have a callable `default` — a non-generic
    // struct/enum carrying `#[derive(Default)]`, or any type with a
    // hand-written `default` method in an impl block. A nested field of
    // such a type lowers to `FieldType.default()`; anything else is not
    // (yet) defaultable and blocks synthesis for the enclosing type.
    let mut defaultable: HashSet<String> = HashSet::new();
    for item in &program.items {
        match item {
            Item::StructDef(s)
                if derivable_params(&s.generic_params) && derives_default(&s.attributes) =>
            {
                defaultable.insert(s.name.clone());
            }
            Item::EnumDef(e)
                if derivable_params(&e.generic_params) && derives_default(&e.attributes) =>
            {
                defaultable.insert(e.name.clone());
            }
            Item::DistinctType(d)
                if d.refinement.is_none()
                    && derivable_params(&d.generic_params)
                    && derives_default(&d.attributes) =>
            {
                defaultable.insert(d.name.clone());
            }
            Item::ImplBlock(imp) => {
                let provides_default = imp
                    .items
                    .iter()
                    .any(|it| matches!(it, ImplItem::Method(m) if m.name == "default"));
                if provides_default {
                    if let Some(name) = type_head_name(&imp.target_type) {
                        defaultable.insert(name);
                    }
                }
            }
            _ => {}
        }
    }

    // Types that already have a hand-written `default` — never
    // double-define (the user's impl wins; deriving on top is their
    // call to make, and a redundant synthesized fn would collide).
    let mut has_user_default: HashSet<String> = HashSet::new();
    for item in &program.items {
        if let Item::ImplBlock(imp) = item {
            let provides_default = imp
                .items
                .iter()
                .any(|it| matches!(it, ImplItem::Method(m) if m.name == "default"));
            if provides_default {
                if let Some(name) = type_head_name(&imp.target_type) {
                    has_user_default.insert(name);
                }
            }
        }
    }

    let mut synthesized: Vec<Item> = Vec::new();
    for item in &program.items {
        match item {
            Item::StructDef(s)
                if derivable_params(&s.generic_params)
                    && derives_default(&s.attributes)
                    && !has_user_default.contains(&s.name) =>
            {
                // A type parameter is `Default` under the bound the impl
                // gives it (`impl[T: Default] Pair[T]`, design.md §9).
                let mut in_scope = defaultable.clone();
                in_scope.extend(
                    s.generic_params
                        .iter()
                        .flat_map(|g| &g.params)
                        .map(|p| p.name.clone()),
                );
                if let Some(body) = struct_default_body(s, &in_scope) {
                    synthesized.push(make_default_impl(
                        &s.name,
                        s.generic_params.as_ref(),
                        body,
                        s.span,
                    ));
                }
            }
            Item::EnumDef(e)
                if derivable_params(&e.generic_params)
                    && derives_default(&e.attributes)
                    && !has_user_default.contains(&e.name) =>
            {
                if let Some(body) = enum_default_body(e) {
                    synthesized.push(make_default_impl(
                        &e.name,
                        e.generic_params.as_ref(),
                        body,
                        e.span,
                    ));
                }
            }
            // `Count.default()` of `#[derive(Default)] distinct type Count =
            // i64` is `Count(i64.default())` (B-2026-11-18-23). A refined
            // distinct type is refused by the typechecker instead: its base's
            // default need not satisfy the `where` predicate.
            // A generic one is `impl[T: Default] Ids[T]`, as a struct's is.
            Item::DistinctType(d)
                if d.refinement.is_none()
                    && derivable_params(&d.generic_params)
                    && derives_default(&d.attributes)
                    && !has_user_default.contains(&d.name) =>
            {
                let mut in_scope = defaultable.clone();
                in_scope.extend(
                    d.generic_params
                        .iter()
                        .flat_map(|g| &g.params)
                        .map(|p| p.name.clone()),
                );
                if let Some(base) = default_field_expr(&d.base_type, &in_scope) {
                    let span = d.span;
                    let body = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        kind: ExprKind::Call {
                            callee: Box::new(Expr {
                                id: crate::ids::NodeId::DUMMY,
                                kind: ExprKind::Identifier(d.name.clone()),
                                span,
                            }),
                            args: vec![CallArg {
                                label: None,
                                mut_marker: false,
                                mut_marker_span: None,
                                value: base,
                                span,
                            }],
                        },
                        span,
                    };
                    synthesized.push(make_default_impl(
                        &d.name,
                        d.generic_params.as_ref(),
                        body,
                        span,
                    ));
                }
            }
            _ => {}
        }
    }
    program.items.extend(synthesized);
}

/// Generic parameters a derived `default` can carry: none, or plain type
/// parameters (a const or shape parameter has no `default()` to bound).
fn derivable_params(gp: &Option<GenericParams>) -> bool {
    gp.as_ref().is_none_or(|g| {
        g.effect_params.is_empty() && g.params.iter().all(|p| !p.is_const && !p.is_variadic_shape)
    })
}

/// Head name of a single-segment path type, with or without arguments:
/// `Pair` of `Pair[T]`.
fn type_head_name(ty: &TypeExpr) -> Option<String> {
    match &ty.kind {
        TypeKind::Path(p) if p.segments.len() == 1 => Some(p.segments[0].clone()),
        _ => None,
    }
}

fn derives_default(attributes: &[Attribute]) -> bool {
    crate::typechecker::extract_derived_traits(attributes).contains("Default")
}

/// Leaf type name of a single-segment, non-generic path type — the only
/// shape `default()` synthesis recognizes. `None` for tuples, refs,
/// arrays, generic-argument types, and multi-segment paths.
fn type_leaf_name(ty: &TypeExpr) -> Option<String> {
    if let TypeKind::Path(p) = &ty.kind {
        if p.segments.len() == 1 && p.generic_args.is_none() {
            return Some(p.segments[0].clone());
        }
    }
    None
}

/// The default initializer expression for a field of type `ty`, or
/// `None` when the type is outside this pass's v1 scope (containers,
/// generics, tuples, refs, or a named type with no reachable `default`).
fn default_field_expr(
    ty: &TypeExpr,
    defaultable: &std::collections::HashSet<String>,
) -> Option<Expr> {
    let span = ty.span;
    let dummy = |kind| Expr {
        id: crate::ids::NodeId::DUMMY,
        kind,
        span,
    };
    // A standard collection is `Default` as its empty value and `Option` as
    // `None`, whatever their arguments; a tuple of `Default` parts is the
    // tuple of their defaults (B-2026-10-13-27).
    if let TypeKind::Tuple(parts) = &ty.kind {
        let parts = parts
            .iter()
            .map(|p| default_field_expr(p, defaultable))
            .collect::<Option<Vec<_>>>()?;
        return Some(dummy(ExprKind::Tuple(parts)));
    }
    // An `Array[T, N]` of a `Default` element is `N` defaults, as Rust's
    // `[T; N]` is: the repeat literal `Array[d; N]` (kata 2416's trie,
    // `children: Array[Option[Trie], 26]`).
    let array_parts = match &ty.kind {
        TypeKind::Array { element, size } => Some(((**element).clone(), (**size).clone())),
        TypeKind::Path(p) if p.segments.len() == 1 && p.segments[0] == "Array" => {
            match p.generic_args.as_deref() {
                Some([GenericArg::Type(element), GenericArg::Const(size)]) => {
                    Some((element.clone(), size.clone()))
                }
                _ => None,
            }
        }
        _ => None,
    };
    if let Some((element, size)) = array_parts {
        // The value takes the literal's span: the typechecker tells this
        // fill from a written `[v; n]`, whose value must be `Clone`, by it.
        let mut value = default_field_expr(&element, defaultable)?;
        value.span = span;
        return Some(dummy(ExprKind::RepeatLiteral {
            type_name: Some("Array".to_string()),
            value: Box::new(value),
            count: Box::new(size),
        }));
    }
    if let TypeKind::Path(p) = &ty.kind {
        if let [head] = p.segments.as_slice() {
            match head.as_str() {
                "Vec" | "VecDeque" | "Set" | "SortedSet" | "Map" | "SortedMap" => {
                    let callee = dummy(ExprKind::Path {
                        segments: vec![head.clone(), "new".to_string()],
                        generic_args: None,
                    });
                    return Some(dummy(ExprKind::Call {
                        callee: Box::new(callee),
                        args: Vec::new(),
                    }));
                }
                "Option" => return Some(dummy(ExprKind::Identifier("None".to_string()))),
                // `Wrap[T]` of a derive-Default `Wrap` is `Wrap.default()`.
                other if p.generic_args.is_some() && defaultable.contains(other) => {
                    let callee = dummy(ExprKind::Path {
                        segments: vec![other.to_string(), "default".to_string()],
                        generic_args: None,
                    });
                    return Some(dummy(ExprKind::Call {
                        callee: Box::new(callee),
                        args: Vec::new(),
                    }));
                }
                _ => {}
            }
        }
    }
    let name = type_leaf_name(ty)?;
    let kind = match name.as_str() {
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128"
        | "usize" => ExprKind::Integer(0, None),
        "f32" | "f64" => ExprKind::Float(0.0, None),
        "bool" => ExprKind::Bool(false),
        "char" => ExprKind::CharLit('\0'),
        "String" => ExprKind::StringLit(String::new()),
        other if defaultable.contains(other) => ExprKind::Call {
            callee: Box::new(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Path {
                    segments: vec![other.to_string(), "default".to_string()],
                    generic_args: None,
                },
                span,
            }),
            args: Vec::new(),
        },
        _ => return None,
    };
    Some(Expr {
        id: crate::ids::NodeId::DUMMY,
        kind,
        span,
    })
}

/// `Name { f1: <d1>, ... }` literal for a derive-Default struct, or
/// `None` when any field is out of scope.
fn struct_default_body(
    s: &StructDef,
    defaultable: &std::collections::HashSet<String>,
) -> Option<Expr> {
    let mut fields = Vec::with_capacity(s.fields.len());
    for f in &s.fields {
        let value = default_field_expr(&f.ty, defaultable)?;
        fields.push(FieldInit {
            name: f.name.clone(),
            value,
            shorthand: false,
            span: f.span,
        });
    }
    Some(Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::StructLiteral {
            path: vec![s.name.clone()],
            fields,
            spread: None,
            generic_args: None,
        },
        span: s.span,
    })
}

/// Default literal for a derive-Default enum: the unique `#[default]`-
/// marked, field-less variant, lowered to `Enum.Variant`. `None` when
/// the marker rule is not satisfied (zero or multiple markers, or the
/// marked variant carries a payload) — the typechecker's
/// `validate_derive_default` emits the focused diagnostic for each of
/// those cases, so declining here just suppresses a redundant
/// synthesized impl, never a silent acceptance.
fn enum_default_body(e: &EnumDef) -> Option<Expr> {
    let mut marked = e
        .variants
        .iter()
        .filter(|v| v.attributes.iter().any(|a| a.is_bare("default")));
    let variant = marked.next()?;
    // More than one marker — ambiguous, decline (typechecker reports).
    if marked.next().is_some() {
        return None;
    }
    // The marked variant must be field-less; a payload default is a
    // typechecker error, not a synthesizable body.
    if !matches!(variant.kind, VariantKind::Unit) {
        return None;
    }
    Some(Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Path {
            segments: vec![e.name.clone(), variant.name.clone()],
            generic_args: None,
        },
        span: e.span,
    })
}

/// Wrap a `default()` body expression in an inherent
/// `impl Name { fn default() -> Name { <body> } }`. Non-`pub` so its
/// effects are *inferred* (a `pub` fn would have to declare them, and a
/// `String`-field default touches the allocator); this matches the
/// single-program v1 scope where `Name.default()` is called in-crate.
fn make_default_impl(
    type_name: &str,
    generics: Option<&GenericParams>,
    body: Expr,
    span: Span,
) -> Item {
    let path_ty = |name: &str, generic_args| TypeExpr {
        kind: TypeKind::Path(PathExpr {
            segments: vec![name.to_string()],
            generic_args,
            effect_args: None,
            span,
        }),
        span,
    };
    // `impl[T: Default] Pair[T]`: each type parameter gains `Default`
    // (design.md §9 Derive), and drops a declared default argument and
    // variance marker, which an impl's parameters do not carry.
    let impl_generics = generics.map(|g| {
        let mut g = g.clone();
        for p in &mut g.params {
            p.default = None;
            p.variance = Variance::Invariant;
            p.variance_span = None;
            p.bounds.push(TraitBound {
                path: vec!["Default".to_string()],
                generic_args: None,
                assoc_bindings: Vec::new(),
                fn_sig: None,
                span,
            });
        }
        g
    });
    let ret_ty = path_ty(
        type_name,
        generics.map(|g| {
            g.params
                .iter()
                .map(|p| GenericArg::Type(path_ty(&p.name, None)))
                .collect()
        }),
    );
    let func = Function {
        span,
        attributes: Vec::new(),
        doc_comment: None,
        is_pub: false,
        is_private: false,
        is_unsafe: false,
        is_comptime: false,
        name: "default".to_string(),
        generic_params: None,
        params: Vec::new(),
        self_param: None,
        self_is_frozen: false,
        self_is_own: false,
        self_span: None,
        return_type: Some(ret_ty.clone()),
        effects: None,
        requires: Vec::new(),
        ensures: Vec::new(),
        where_clause: None,
        body: Block {
            stmts: Vec::new(),
            final_expr: Some(Box::new(body)),
            span,
        },
        stdlib_origin: false,
        deprecation: None,
        unstable: None,
        is_track_caller: false,
        is_gpu: false,
        inline_hint: None,
        is_cold: false,
        lint_overrides: Vec::new(),
        profile_compat: Vec::new(),
        no_effect: Vec::new(),
        abi: None,
    };
    Item::ImplBlock(ImplBlock {
        span,
        attributes: Vec::new(),
        generic_params: impl_generics,
        trait_name: None,
        target_type: ret_ty,
        where_clause: None,
        items: vec![ImplItem::Method(Box::new(func))],
        lint_overrides: Vec::new(),
        do_not_recommend: false,
    })
}

// ── parallel / destructuring assignment desugar ─────────────────
//
// `t1, ..., tn = v1, ..., vn;` (parsed as `StmtKind::MultiAssign`) is rewritten
// into a block-expr statement that binds every right-hand value to a fresh
// temporary (left to right) and then writes each target from its temporary:
//
//     { let _t0 = v0; ...; let _tn = vn; target0 = _t0; ...; targetn = _tn; }
//
// Evaluating all values before writing any target is what gives `a, b = b, a`
// its swap semantics. After this pass no `StmtKind::MultiAssign` remains, so
// every phase from the resolver onward treats it as ordinary `let`/`Assign`
// nodes. The formatter skips this pass, so it still sees — and round-trips —
// the surface node.

/// The statement-level AST rewrites, sharing one walk of every block in the
/// program (they are independent, and two walkers would have to be kept in
/// sync with `ExprKind` forever):
///
///   * parallel / destructuring assignment (`a, b = b, a`), and
///   * `collect()` into a non-`Vec` `FromIterator` target (B-2026-08-17-36).
fn desugar_stmt_rewrites_in_program(program: &mut Program) {
    let mem = mem_fns_in_reach(program);
    let mem = &mem;
    let sigs = collect_arg_sigs(program);
    let payloads = unwrap_payload_types(program);
    // A trait method's body is left alone (no payload types): its parameters
    // can name the trait's own type parameters and associated types.
    let no_payloads = std::collections::HashSet::new();
    let none = UnwrapPayloadTypes {
        payloads: &no_payloads,
        generics: std::collections::HashSet::new(),
    };
    for item in &mut program.items {
        match item {
            Item::Function(f) => {
                let ret = f.return_type.clone();
                let params = std::mem::take(&mut f.params);
                let uw = UnwrapPayloadTypes {
                    payloads: &payloads,
                    generics: generic_param_names(&[f.generic_params.as_ref()]),
                };
                walk_fn_body(&mut f.body, ret.as_ref(), &params, &sigs, &uw, mem);
                f.params = params;
            }
            Item::ImplBlock(imp) => {
                let impl_generics = imp.generic_params.clone();
                for it in &mut imp.items {
                    if let ImplItem::Method(m) = it {
                        let ret = m.return_type.clone();
                        let params = std::mem::take(&mut m.params);
                        let uw = UnwrapPayloadTypes {
                            payloads: &payloads,
                            generics: generic_param_names(&[
                                impl_generics.as_ref(),
                                m.generic_params.as_ref(),
                            ]),
                        };
                        walk_fn_body(&mut m.body, ret.as_ref(), &params, &sigs, &uw, mem);
                        m.params = params;
                    }
                }
            }
            Item::TraitDef(t) => {
                for it in &mut t.items {
                    if let TraitItem::Method(m) = it {
                        let ret = m.return_type.clone();
                        let params = std::mem::take(&mut m.params);
                        if let Some(body) = &mut m.body {
                            walk_fn_body(body, ret.as_ref(), &params, &sigs, &none, mem);
                        }
                        m.params = params;
                    }
                }
            }
            Item::TestCase(tc) => walk_fn_body(&mut tc.body, None, &[], &sigs, &none, mem),
            Item::ConstDecl(c) => {
                // Not a function body: no parameters, and no local bindings to
                // stand down for. A fresh context with no collected names is
                // exactly right, and the arg-position pass is skipped because
                // `walk_fn_body`'s two-pass driver is what enables it.
                let mut cx = WalkCx::collecting();
                walk_expr(&mut c.value, None, &mut cx);
            }
            _ => {}
        }
    }
}

// ── Argument-position `collect()` target (B-2026-08-18-27) ──────

/// Top-level fn name → one entry per parameter: `Some(ty)` when that
/// parameter's declared type is a `collect()` target this pass can build,
/// `None` otherwise. Only functions with at least one `Some` are present, so a
/// lookup miss is the overwhelmingly common case and costs one hash.
type ArgSigs = std::collections::HashMap<String, Vec<Option<TypeExpr>>>;

/// Build [`ArgSigs`] from the program's top-level functions.
///
/// GENERIC FUNCTIONS ARE EXCLUDED WHOLESALE. The rewrite pastes the parameter's
/// written type into the caller as a `let` annotation, so a parameter spelled
/// `Set[T]` would land `let mut __dst: Set[T]` in a scope where `T` is not
/// bound — turning a working call into a resolve error. Discriminating "`Set[T]`
/// mentions a type parameter" from "`Set[i64]` happens to sit in a generic fn"
/// is a type walk this pass does not need: excluding every generic fn costs
/// only a missed rewrite, which is the pre-existing behaviour.
///
/// A DUPLICATED NAME POISONS THE ENTRY. Two same-named top-level fns are a
/// resolve error, but this pass runs before resolve and must not pick one.
fn collect_arg_sigs(program: &Program) -> ArgSigs {
    let mut sigs: ArgSigs = std::collections::HashMap::new();
    let mut poisoned: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &program.items {
        let Item::Function(f) = item else {
            continue;
        };
        if f.generic_params.is_some() || f.self_param.is_some() || f.is_comptime {
            poisoned.insert(f.name.clone());
            continue;
        }
        let params: Vec<Option<TypeExpr>> = f
            .params
            .iter()
            .map(|p| collect_target_of(&p.ty).map(|_| p.ty.clone()))
            .collect();
        if sigs.insert(f.name.clone(), params).is_some() {
            poisoned.insert(f.name.clone());
        }
    }
    for name in poisoned {
        sigs.remove(&name);
    }
    sigs.retain(|_, params| params.iter().any(Option::is_some));
    sigs
}

/// State threaded through one function body's walk.
///
/// The walk runs TWICE over each body. Pass 1 (`args: None`) performs the
/// existing `let`/`return` rewrites and records every name the body binds. Pass
/// 2 (`args: Some(..)`) performs the argument-position rewrite, consulting the
/// names pass 1 collected.
///
/// TWO PASSES OF THE SAME TRAVERSAL, rather than a separate binding-collector,
/// is the load-bearing choice. A shadowing local can appear anywhere in the
/// body — including textually AFTER the call — so the decision needs the whole
/// body's binding set before any rewrite fires. A second traversal written by
/// hand would be a second place to forget an AST form; reusing this one means
/// any expression the rewrite can reach is an expression the collector already
/// reached. Both `walk_expr` matches are exhaustive over `ExprKind`, so a new
/// variant breaks the build rather than silently escaping either pass.
///
/// The `let`/`return` rewrites re-run on pass 2 and are idempotent: once a
/// value has become the accumulate-into-`T` `Block`, `desugar_collect_target`
/// no longer matches it.
struct WalkCx<'a> {
    /// Every name bound by a pattern anywhere in this body, plus its
    /// parameters. Complete before pass 2 begins.
    bound: std::collections::HashSet<String>,
    /// `None` on pass 1 (collect only), `Some` on pass 2 (rewrite).
    args: Option<&'a ArgSigs>,
    /// Did pass 1 see a `collect()` call anywhere in this body? Pass 2 has
    /// nothing to do otherwise, and most bodies contain no `collect()` at all —
    /// so without this the second traversal would be pure overhead on nearly
    /// every function, given that a plain `String` parameter is enough to put a
    /// function in `ArgSigs`.
    saw_collect: bool,
    /// B-2026-09-29-12 — every plain name the body ASSIGNS (`t = ..`,
    /// `t += ..`). With `bound`, what stands [`lower_param_unwrap`] down for a
    /// parameter: a reassigned `t` may no longer hold the caller's value.
    assigned: std::collections::HashSet<String>,
    /// Did pass 1 see an `unwrap`-family call? Pass 3 is skipped otherwise.
    saw_unwrap: bool,
    /// `Some` on pass 3 only: the parameters [`lower_param_unwrap`] rewrites.
    unwraps: Option<&'a ParamUnwraps>,
    /// How many closure bodies the walk is inside. A closure's `t.unwrap()`
    /// consumes a CAPTURE, which is a different ownership question, so pass 3
    /// leaves it alone.
    closure_depth: usize,
    /// B-2026-09-29-40 — how many times the body binds each name, counting
    /// every binder `bound` records. With `shadow_unwrap_lets`, what admits a
    /// parameter whose only rebinds are `let t = t.unwrap()`.
    bind_counts: std::collections::HashMap<String, usize>,
    /// B-2026-09-29-40 — how many `let t = t.unwrap()`-family statements the
    /// body holds per name: a plain-binding `let` whose value unwraps an
    /// identifier of the same name.
    shadow_unwrap_lets: std::collections::HashMap<String, usize>,
    /// B-2026-09-29-40 — pass 3 only: the names a `let` has shadowed in the
    /// blocks enclosing the current position. A parameter named here is not
    /// the parameter any more, so its `unwrap` is left alone.
    shadowed: std::collections::HashSet<String>,
    /// Did pass 1 see a `mem.<f>(..)` call? Pass 4 is skipped otherwise.
    saw_mem: bool,
    /// `Some` on pass 4 only: the `mem` functions it rewrites.
    mem: Option<&'a MemFns>,
}

impl WalkCx<'_> {
    fn collecting() -> Self {
        WalkCx {
            bound: std::collections::HashSet::new(),
            args: None,
            saw_collect: false,
            assigned: std::collections::HashSet::new(),
            saw_unwrap: false,
            unwraps: None,
            closure_depth: 0,
            bind_counts: std::collections::HashMap::new(),
            shadow_unwrap_lets: std::collections::HashMap::new(),
            shadowed: std::collections::HashSet::new(),
            saw_mem: false,
            mem: None,
        }
    }

    fn bind_pattern(&mut self, p: &Pattern) {
        let mut names = std::collections::HashSet::new();
        collect_binding_names(p, &mut names);
        for n in names {
            self.bind_name(n);
        }
    }

    fn bind_name(&mut self, name: String) {
        *self.bind_counts.entry(name.clone()).or_default() += 1;
        self.bound.insert(name);
    }

    /// B-2026-09-29-40 — is `rebound` parameter `name` rebound ONLY by
    /// `let name = name.unwrap()`-family statements, and never assigned?
    /// Pass 3 may then rewrite its unwraps wherever no such `let` is in
    /// scope ([`WalkCx::shadowed`]): every other binder of `name` would have
    /// to be counted by `bind_counts` and is absent.
    fn only_shadowed_by_its_unwrap(&self, name: &str) -> bool {
        !self.assigned.contains(name)
            && self
                .shadow_unwrap_lets
                .get(name)
                .is_some_and(|n| Some(n) == self.bind_counts.get(name))
    }
}

/// Every name a pattern binds. Exhaustive by construction — no catch-all arm,
/// so a new `PatternKind` breaks the build. `Slice` matters here and is the
/// reason [`crate::cfg::pattern_bindings`] is not reused: that helper's `_`
/// arm silently drops `[first, .., last]` and `[head, ..rest]` bindings, and a
/// dropped binding here would be a WRONG REWRITE rather than a missed one.
fn collect_binding_names(p: &Pattern, out: &mut std::collections::HashSet<String>) {
    match &p.kind {
        PatternKind::Binding(name) => {
            out.insert(name.clone());
        }
        PatternKind::AtBinding { name, pattern, .. } => {
            out.insert(name.clone());
            collect_binding_names(pattern, out);
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(sub) => collect_binding_names(sub, out),
                    // Shorthand `Foo { x }` binds the field name itself.
                    None => {
                        out.insert(f.name.clone());
                    }
                }
            }
        }
        PatternKind::Tuple(ps) | PatternKind::TupleVariant { patterns: ps, .. } => {
            for sub in ps {
                collect_binding_names(sub, out);
            }
        }
        PatternKind::Or(alts) => {
            for sub in alts {
                collect_binding_names(sub, out);
            }
        }
        PatternKind::Slice {
            prefix,
            rest,
            suffix,
        } => {
            for sub in prefix.iter().chain(suffix.iter()) {
                collect_binding_names(sub, out);
            }
            if let Some(RestPattern::Bound(name, _)) = rest {
                out.insert(name.clone());
            }
        }
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::RangePattern { .. } => {}
    }
}

/// The argument-position half of the rewrite, applied at a `Call` on pass 2.
///
/// WHY THE CALLEE MUST NOT BE A LOCALLY BOUND NAME: a `let f = |v| ...` closure
/// shadows a top-level `fn f` and is callable exactly the same way (verified —
/// the language allows it). Rewriting the argument against the top-level
/// signature would then aim at the wrong type and turn a program that compiles
/// today into a typecheck error. `cx.bound` is the whole body's binding set, so
/// any such shadow — before or after the call — stands the rewrite down.
///
/// The remaining conservative gates: only a bare `Identifier` callee (a path
/// call may cross modules, whose signatures this pass cannot see), only
/// all-positional arguments at exact arity (labels and defaults change which
/// parameter an argument lands on), and only the parameters `collect_arg_sigs`
/// already screened.
fn rewrite_call_arg_collects(
    callee: &Expr,
    args: &mut [CallArg],
    sigs: &ArgSigs,
    bound: &std::collections::HashSet<String>,
) {
    let ExprKind::Identifier(name) = &callee.kind else {
        return;
    };
    if bound.contains(name) {
        return;
    }
    let Some(param_tys) = sigs.get(name) else {
        return;
    };
    if param_tys.len() != args.len() || args.iter().any(|a| a.label.is_some()) {
        return;
    }
    for (arg, param_ty) in args.iter_mut().zip(param_tys) {
        if let Some(ty) = param_ty {
            let synth_base = arg.value.span;
            desugar_collect_target_at(ty, &mut arg.value, synth_base);
        }
    }
}

/// A FUNCTION BODY, whose trailing expression is the implicit return value.
///
/// B-2026-08-18-18 — split from `walk_block` because only this block's tail is
/// a return position. A nested block's tail is that block's value, and while
/// some of those are transitively returned too (an `if` in tail position), the
/// analysis to tell which is real tail-position reasoning. Restricting the
/// rewrite to an explicit `return` and the function body's own tail keeps the
/// pass syntactic and is what the two spellings in the row's repro use; the
/// rest still fails loudly at typecheck rather than silently building a `Vec`.
fn walk_fn_body(
    block: &mut Block,
    ret: Option<&TypeExpr>,
    params: &[Param],
    sigs: &ArgSigs,
    uw_types: &UnwrapPayloadTypes<'_>,
    mem: &MemFns,
) {
    let mut cx = WalkCx::collecting();
    walk_block(block, ret, &mut cx);
    if let (Some(tail), Some(ty)) = (block.final_expr.as_mut(), ret) {
        // The return type aims a closure's inner `collect()` as an
        // annotated `let` does (B-2026-10-21-50).
        desugar_mapped_collect_target(ty, tail);
        desugar_collect_target(ty, tail);
    }

    // Pass 3 — a by-value `Option` / `Result` parameter's `unwrap`
    // (B-2026-09-29-12). Asked BEFORE the parameters join `bound`, since the
    // question is whether the BODY rebinds one of them.
    if cx.saw_unwrap {
        // B-2026-09-29-40 — a parameter rebound only by `let t = t.unwrap()`
        // is not `rebound`: pass 3 tracks where such a `let` is in scope.
        let rebound: std::collections::HashSet<String> = cx
            .bound
            .union(&cx.assigned)
            .filter(|n| !cx.only_shadowed_by_its_unwrap(n))
            .cloned()
            .collect();
        let uw = param_unwraps(params, uw_types.payloads, &uw_types.generics, &rebound);
        if !uw.is_empty() {
            let mut cx3 = WalkCx::collecting();
            cx3.unwraps = Some(&uw);
            walk_block(block, ret, &mut cx3);
            if let Some(tail) = block.final_expr.as_mut() {
                lower_param_unwrap_at(tail, &cx3);
            }
        }
    }
    for p in params {
        cx.bind_pattern(&p.pattern);
    }

    // Pass 4 — `mem.swap(a, b)` and its siblings, unless the body binds a
    // `mem` of its own (B-2026-10-13-25).
    if cx.saw_mem && !cx.bound.contains("mem") && !mem.is_empty() {
        let mut cx4 = WalkCx::collecting();
        cx4.mem = Some(mem);
        walk_block(block, ret, &mut cx4);
    }

    // Pass 2 — argument position (B-2026-08-18-27). Skipped entirely when no
    // top-level fn in the program takes a `collect()`-able parameter, which is
    // the usual case.
    if sigs.is_empty() || !cx.saw_collect {
        return;
    }
    cx.args = Some(sigs);
    walk_block(block, ret, &mut cx);
}

fn walk_block(block: &mut Block, ret: Option<&TypeExpr>, cx: &mut WalkCx) {
    // B-2026-09-29-40 — a `let` shadows only to the end of its block.
    let outer_shadowed = cx.unwraps.map(|_| cx.shadowed.clone());
    for stmt in &mut block.stmts {
        walk_stmt(stmt, ret, cx);
    }
    if let Some(e) = &mut block.final_expr {
        walk_expr(e, ret, cx);
    }
    if let Some(s) = outer_shadowed {
        cx.shadowed = s;
    }
}

/// B-2026-09-29-40 — `name` when this `let` is `let name = name.unwrap()`
/// (or `expect` / `unwrap_err` / `expect_err`): a plain binding whose value
/// unwraps an identifier spelled the same.
fn self_unwrap_let_name(pattern: &Pattern, value: &Expr) -> Option<String> {
    let PatternKind::Binding(name) = &pattern.kind else {
        return None;
    };
    let ExprKind::MethodCall { object, method, .. } = &value.kind else {
        return None;
    };
    let is_unwrap = matches!(
        method.as_str(),
        "unwrap" | "expect" | "unwrap_err" | "expect_err"
    );
    matches!(&object.kind, ExprKind::Identifier(o) if o == name && is_unwrap).then(|| name.clone())
}

fn walk_stmt(stmt: &mut Stmt, ret: Option<&TypeExpr>, cx: &mut WalkCx) {
    match &mut stmt.kind {
        StmtKind::Let {
            pattern, ty, value, ..
        } => {
            cx.bind_pattern(pattern);
            if let Some(n) = self_unwrap_let_name(pattern, value) {
                *cx.shadow_unwrap_lets.entry(n).or_default() += 1;
            }
            // Recurse FIRST so a nested `let` inside the value (a closure body,
            // a block expr) is rewritten before this one wraps the value.
            walk_expr(value, ret, cx);
            if matches!(pattern.kind, PatternKind::Binding(_)) {
                lower_param_unwrap_at(value, cx);
            }
            // B-2026-09-29-40 — the value above still read the parameter; from
            // here to the end of the block the name is this binding.
            if cx.unwraps.is_some() {
                collect_binding_names(pattern, &mut cx.shadowed);
            }
            if let Some(ty) = ty {
                desugar_mapped_collect_target(ty, value);
                desugar_collect_target(ty, value);
            }
        }
        StmtKind::LetUninit { name, .. } => {
            cx.bind_name(name.clone());
        }
        StmtKind::LetElse {
            pattern,
            value,
            else_block,
            ..
        } => {
            cx.bind_pattern(pattern);
            walk_expr(value, ret, cx);
            walk_block(else_block, ret, cx);
        }
        StmtKind::Defer { body } => walk_block(body, ret, cx),
        StmtKind::ErrDefer { binding, body } => {
            if let Some(name) = binding {
                cx.bind_name(name.clone());
            }
            walk_block(body, ret, cx);
        }
        StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
            if let ExprKind::Identifier(n) = &target.kind {
                cx.assigned.insert(n.clone());
            }
            walk_expr(target, ret, cx);
            walk_expr(value, ret, cx);
        }
        StmtKind::Expr(e) => walk_expr(e, ret, cx),
        StmtKind::MultiAssign { targets, .. } => {
            for t in targets.iter() {
                if let ExprKind::Identifier(n) = &t.kind {
                    cx.assigned.insert(n.clone());
                }
            }
            let span = stmt.span;
            let placeholder = StmtKind::Expr(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Error,
                span,
            });
            let StmtKind::MultiAssign {
                mut targets,
                mut values,
            } = std::mem::replace(&mut stmt.kind, placeholder)
            else {
                unreachable!("matched MultiAssign above")
            };
            // Operands may themselves contain nested blocks (e.g. a block-expr
            // value) that hold further multi-assigns — recurse before expanding.
            for t in targets.iter_mut() {
                walk_expr(t, ret, cx);
            }
            for v in values.iter_mut() {
                walk_expr(v, ret, cx);
            }
            stmt.kind = expand_multi_assign(targets, values, span);
        }
    }
}

/// Rewrite only the parallel assignments in `items`, as
/// [`desugar_program`] does. A package's per-module resolve and type checks
/// run on a module's own items, before the flattened program is desugared,
/// and every pass from the resolver on takes a `StmtKind::MultiAssign` to be
/// gone (B-2026-11-05-19). The rest of [`desugar_program`] needs the whole
/// program, so only this purely local rewrite runs there.
///
/// The statement itself is rewritten by [`expand_multi_assign`], the same
/// function the whole-program walk calls, so the two cannot disagree on what
/// a parallel assignment means. Only the walk differs: the whole-program one
/// (`walk_stmt`) also performs the `collect()` and parameter-`unwrap`
/// rewrites, which read signatures across the program, so this one walks
/// with the generic [`crate::span_visitor::MutVisitor`] instead.
/// `tests/package_pipeline_parity.rs` guards that a package and a lone file
/// still run every desugared form alike.
pub fn desugar_multi_assigns(items: &mut [Item]) {
    struct MultiAssigns;
    impl crate::span_visitor::MutVisitor for MultiAssigns {
        fn span(&mut self, _span: &mut Span) {}
        fn stmt(&mut self, s: &mut Stmt) {
            if !matches!(s.kind, StmtKind::MultiAssign { .. }) {
                return;
            }
            let placeholder = StmtKind::Expr(Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Error,
                span: s.span,
            });
            if let StmtKind::MultiAssign { targets, values } =
                std::mem::replace(&mut s.kind, placeholder)
            {
                // The walk continues into the expansion, so a parallel
                // assignment nested in a value is rewritten too.
                s.kind = expand_multi_assign(targets, values, s.span);
            }
        }
    }
    for item in items {
        crate::span_visitor::walk_item_mut_with(item, &mut MultiAssigns);
    }
}

/// Build the block-expr `StmtKind` a parallel assignment lowers to. The
/// temporaries carry a `__karac_pa_<offset>_<i>` name that user code cannot
/// collide with and live only inside the synthesized block's scope.
fn expand_multi_assign(targets: Vec<Expr>, mut values: Vec<Expr>, span: Span) -> StmtKind {
    let n = targets.len();
    let mut stmts: Vec<Stmt> = Vec::with_capacity(n * 2);
    let mut temp_names: Vec<String> = Vec::with_capacity(n);
    // One value for several targets is a tuple, taken apart by a tuple
    // pattern after the whole of it is evaluated: `lo, hi = if c { (lo, mid) }
    // else { (mid + 1, hi) };` (design.md § Parallel assignment,
    // B-2026-11-09-38). The pattern's arity against the tuple's is the type
    // checker's to judge.
    if n > 1 && values.len() == 1 {
        let value = values.pop().expect("one value");
        let vspan = value.span;
        let parts: Vec<Pattern> = (0..n)
            .map(|i| {
                let name = format!("__karac_pa_{}_{}", span.offset, i);
                temp_names.push(name.clone());
                Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Binding(name),
                    span: vspan,
                }
            })
            .collect();
        stmts.push(Stmt {
            id: crate::ids::NodeId::DUMMY,
            span: vspan,
            kind: StmtKind::Let {
                is_mut: false,
                pattern: Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Tuple(parts),
                    span: vspan,
                },
                ty: None,
                value,
            },
        });
    }
    for (i, value) in values.into_iter().enumerate() {
        let name = format!("__karac_pa_{}_{}", span.offset, i);
        let vspan = value.span;
        temp_names.push(name.clone());
        stmts.push(Stmt {
            id: crate::ids::NodeId::DUMMY,
            span: vspan,
            kind: StmtKind::Let {
                is_mut: false,
                pattern: Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Binding(name),
                    span: vspan,
                },
                ty: None,
                value,
            },
        });
    }
    for (target, name) in targets.into_iter().zip(temp_names) {
        let tspan = target.span;
        stmts.push(Stmt {
            id: crate::ids::NodeId::DUMMY,
            span: tspan,
            kind: StmtKind::Assign {
                target,
                value: Expr {
                    id: crate::ids::NodeId::DUMMY,
                    kind: ExprKind::Identifier(name),
                    span: tspan,
                },
            },
        });
    }
    StmtKind::Expr(Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Block(Block {
            stmts,
            final_expr: None,
            span,
        }),
        span,
    })
}

fn walk_expr(expr: &mut Expr, ret: Option<&TypeExpr>, cx: &mut WalkCx) {
    match &mut expr.kind {
        // Leaves — no sub-expressions or blocks.
        ExprKind::Integer(..)
        | ExprKind::Float(..)
        | ExprKind::CharLit(..)
        | ExprKind::ByteLit(..)
        | ExprKind::ByteStringLit(..)
        | ExprKind::StringLit(..)
        | ExprKind::CStringLit { .. }
        | ExprKind::Bool(..)
        | ExprKind::Identifier(..)
        | ExprKind::Path { .. }
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::PipePlaceholder
        | ExprKind::Continue { .. }
        | ExprKind::OffsetOf { .. }
        | ExprKind::Error => {}

        ExprKind::InterpolatedStringLit(parts) => {
            for part in parts.iter_mut() {
                if let ParsedInterpolationPart::Expr(e, _) = part {
                    walk_expr(e, ret, cx);
                }
            }
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::NilCoalesce { left, right }
        | ExprKind::Pipe { left, right } => {
            walk_expr(left, ret, cx);
            walk_expr(right, ret, cx);
        }
        ExprKind::Unary { operand, .. } => walk_expr(operand, ret, cx),
        ExprKind::Question(e) => walk_expr(e, ret, cx),
        ExprKind::OptionalChain { object, args, .. } => {
            walk_expr(object, ret, cx);
            if let Some(args) = args {
                for a in args.iter_mut() {
                    walk_expr(&mut a.value, ret, cx);
                }
            }
        }
        ExprKind::Call { callee, args } => {
            walk_expr(callee, ret, cx);
            for a in args.iter_mut() {
                walk_expr(&mut a.value, ret, cx);
            }
            // B-2026-08-18-27 — `f(<chain>.collect())` against a non-`Vec`
            // parameter. Pass 2 only: the decision needs the whole body's
            // binding set, which pass 1 is what collects.
            if let Some(sigs) = cx.args {
                rewrite_call_arg_collects(callee, args, sigs, &cx.bound);
            }
        }
        ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } => {
            if method == "collect" {
                cx.saw_collect = true;
            }
            if matches!(&object.kind, ExprKind::Identifier(m) if m == "mem")
                && MEM_FNS.contains(&method.as_str())
            {
                cx.saw_mem = true;
            }
            if matches!(
                method.as_str(),
                "unwrap" | "expect" | "unwrap_err" | "expect_err"
            ) {
                cx.saw_unwrap = true;
            }
            walk_expr(object, ret, cx);
            for a in args.iter_mut() {
                walk_expr(&mut a.value, ret, cx);
            }
        }
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            walk_expr(object, ret, cx)
        }
        ExprKind::Index { object, index } => {
            walk_expr(object, ret, cx);
            walk_expr(index, ret, cx);
        }
        ExprKind::Block(b) | ExprKind::Comptime(b) => walk_block(b, ret, cx),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            walk_expr(condition, ret, cx);
            walk_block(then_block, ret, cx);
            if let Some(e) = else_branch {
                walk_expr(e, ret, cx);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_branch,
        } => {
            cx.bind_pattern(pattern);
            walk_expr(value, ret, cx);
            walk_block(then_block, ret, cx);
            if let Some(e) = else_branch {
                walk_expr(e, ret, cx);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, ret, cx);
            for arm in arms.iter_mut() {
                cx.bind_pattern(&arm.pattern);
                if let Some(g) = &mut arm.guard {
                    walk_expr(g, ret, cx);
                }
                walk_expr(&mut arm.body, ret, cx);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            walk_expr(condition, ret, cx);
            walk_block(body, ret, cx);
        }
        ExprKind::WhileLet {
            pattern,
            value,
            body,
            ..
        } => {
            cx.bind_pattern(pattern);
            walk_expr(value, ret, cx);
            walk_block(body, ret, cx);
        }
        ExprKind::For {
            pattern,
            iterable,
            body,
            ..
        } => {
            cx.bind_pattern(pattern);
            walk_expr(iterable, ret, cx);
            walk_block(body, ret, cx);
        }
        ExprKind::Loop { body, .. } => walk_block(body, ret, cx),
        ExprKind::LabeledBlock { body, .. } => walk_block(body, ret, cx),
        // A `return` inside a closure returns from the CLOSURE, not the
        // enclosing fn, so the fn's declared return type must NOT reach here —
        // rewriting against it would target the wrong type exactly where it
        // looks like it works. Closures declare no return type of their own, so
        // there is nothing to substitute: the target is simply dropped.
        ExprKind::Closure { params, body, .. } => {
            for cp in params.iter() {
                cx.bind_pattern(&cp.pattern);
            }
            cx.closure_depth += 1;
            walk_expr(body, None, cx);
            cx.closure_depth -= 1;
        }
        ExprKind::Return(opt) => {
            if let Some(e) = opt {
                walk_expr(e, ret, cx);
                lower_param_unwrap_at(e, cx);
                // B-2026-08-18-18 — `return <chain>.collect()` against a
                // declared non-`Vec` return type, the sibling of the
                // annotated-`let` form. Same syntactic rewrite, same
                // by-construction backend parity; the only new input is which
                // type to aim at, and `ret` is `None` inside a closure.
                if let Some(ty) = ret {
                    desugar_mapped_collect_target(ty, e);
                    desugar_collect_target(ty, e);
                }
            }
        }
        ExprKind::Break { value, .. } => {
            if let Some(e) = value {
                walk_expr(e, ret, cx);
            }
        }
        ExprKind::Tuple(items)
        | ExprKind::ArrayLiteral(items)
        | ExprKind::PrefixCollectionLiteral { items, .. } => {
            for e in items.iter_mut() {
                walk_expr(e, ret, cx);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            walk_expr(value, ret, cx);
            walk_expr(count, ret, cx);
        }
        ExprKind::MapLiteral { entries: pairs, .. } => {
            for (k, v) in pairs.iter_mut() {
                walk_expr(k, ret, cx);
                walk_expr(v, ret, cx);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields.iter_mut() {
                walk_expr(&mut f.value, ret, cx);
            }
            if let Some(s) = spread {
                walk_expr(s, ret, cx);
            }
        }
        ExprKind::Cast { expr: e, .. } => walk_expr(e, ret, cx),
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                walk_expr(s, ret, cx);
            }
            if let Some(e) = end {
                walk_expr(e, ret, cx);
            }
        }
        ExprKind::Unsafe(b) | ExprKind::Try(b) | ExprKind::Seq(b) | ExprKind::Par(b) => {
            walk_block(b, ret, cx)
        }
        ExprKind::Lock { mutex, body, .. } => {
            walk_expr(mutex, ret, cx);
            walk_block(body, ret, cx);
        }
        ExprKind::Providers { bindings, body } => {
            for bnd in bindings.iter_mut() {
                walk_expr(&mut bnd.value, ret, cx);
            }
            walk_block(body, ret, cx);
        }
    }
    if let Some(mem) = cx.mem {
        rewrite_mem_call(expr, mem);
    }
    rewrite_wrapping_from(expr);
}

/// `Option.from(x)` is `Some(x)` and `Result.from(x)` is `Ok(x)`: the
/// standard `impl From[T] for Option[T]` / `impl From[T] for Result[T, E]`
/// (design.md §9 Conversion traits, "Common standard impls";
/// B-2026-11-07-11). `x.into()` at an `Option` / `Result` position already
/// lowers to the same constructor (`try_apply_into_coercion`); this is the
/// associated-call spelling.
fn rewrite_wrapping_from(expr: &mut Expr) {
    let ExprKind::Call { callee, args } = &mut expr.kind else {
        return;
    };
    let ctor = match &callee.kind {
        ExprKind::Path {
            segments,
            generic_args: None,
        } if segments.len() == 2 && segments[1] == "from" => match segments[0].as_str() {
            "Option" => "Some",
            "Result" => "Ok",
            _ => return,
        },
        _ => return,
    };
    if args.len() != 1 || args[0].label.is_some() {
        return;
    }
    callee.kind = ExprKind::Identifier(ctor.to_string());
}

/// The `std.mem` functions a program may call as `mem.<f>(..)`
/// (core-semantics.md §3.7: `mem.take(place)`, `mem.replace(place, value)`,
/// `mem.swap(a, b)`). They are prelude functions, so the qualified call is
/// the bare one (B-2026-10-13-25).
const MEM_FNS: &[&str] = &["swap", "replace", "take", "zeroed"];

type MemFns = std::collections::HashSet<&'static str>;

/// The [`MEM_FNS`] a `mem.<f>(..)` call can name in this program: none when
/// it declares or imports a `mem` of its own, and not one it declares or
/// imports under the same name, which its bare call would reach instead.
fn mem_fns_in_reach(program: &Program) -> MemFns {
    let mut names: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                names.insert(&f.name);
            }
            Item::StructDef(d) => {
                names.insert(&d.name);
            }
            Item::EnumDef(d) => {
                names.insert(&d.name);
            }
            Item::ConstDecl(c) => {
                names.insert(&c.name);
            }
            Item::ModuleBinding(b) => {
                names.insert(&b.name);
            }
            Item::Import(imp) => {
                if let Some(last) = imp.path.last() {
                    names.insert(last);
                }
                for it in &imp.items {
                    names.insert(it.alias.as_deref().unwrap_or(&it.name));
                }
            }
            _ => {}
        }
    }
    if names.contains("mem") {
        return MemFns::new();
    }
    MEM_FNS
        .iter()
        .copied()
        .filter(|f| !names.contains(f))
        .collect()
}

/// `mem.swap(a, b)` → `swap(a, b)`, for a function in `mem`.
fn rewrite_mem_call(expr: &mut Expr, mem: &MemFns) {
    let ExprKind::MethodCall {
        object,
        method,
        args,
        ..
    } = &mut expr.kind
    else {
        return;
    };
    if !matches!(&object.kind, ExprKind::Identifier(m) if m == "mem")
        || !mem.contains(method.as_str())
    {
        return;
    }
    let callee = Expr {
        id: object.id,
        kind: ExprKind::Identifier(method.clone()),
        span: object.span,
    };
    let args = std::mem::take(args);
    expr.kind = ExprKind::Call {
        callee: Box::new(callee),
        args,
    };
}

/// B-2026-09-29-12 — pass 3's rewrite, at one of the WHOLE-VALUE positions it
/// is limited to: a `let` binding's value, a `return` operand, and the
/// function body's tail. A projection (`t.unwrap().id`) or a method receiver
/// is left alone, because codegen cannot type a field read off a `match`
/// receiver and the interpreter runs a `match` temporary's body twice there.
fn lower_param_unwrap_at(expr: &mut Expr, cx: &WalkCx<'_>) {
    if let (Some(uw), 0) = (cx.unwraps, cx.closure_depth) {
        lower_param_unwrap(expr, uw, &cx.shadowed);
    }
}

// ── By-value `Option` / `Result` parameter unwrap (B-2026-09-29-12) ─────

/// Which unwrapping methods [`lower_param_unwrap`] may rewrite on one
/// parameter, read off its declared type.
#[derive(Clone, Copy)]
struct ParamUnwrap {
    /// `Result` rather than `Option`.
    result: bool,
    /// `unwrap` / `expect` (the `Some` / `Ok` payload).
    ok: bool,
    /// `unwrap_err` / `expect_err` (the `Err` payload).
    err: bool,
}

type ParamUnwraps = std::collections::HashMap<String, ParamUnwrap>;

/// What [`param_unwraps`] needs from outside the function: the admitted
/// payload type names, and the generic parameters in scope, which may shadow
/// one of them.
struct UnwrapPayloadTypes<'a> {
    payloads: &'a std::collections::HashSet<String>,
    generics: std::collections::HashSet<String>,
}

fn generic_param_names(lists: &[Option<&GenericParams>]) -> std::collections::HashSet<String> {
    lists
        .iter()
        .flatten()
        .flat_map(|gp| gp.params.iter().map(|p| p.name.clone()))
        .collect()
}

/// The non-`shared` user struct and enum names declared at the top level —
/// the payload types [`param_unwraps`] admits.
fn unwrap_payload_types(program: &Program) -> std::collections::HashSet<String> {
    program
        .items
        .iter()
        .filter_map(|it| match it {
            Item::StructDef(s) if !s.is_shared => Some(s.name.clone()),
            Item::EnumDef(e) if !e.is_shared => Some(e.name.clone()),
            _ => None,
        })
        .collect()
}

/// B-2026-09-29-12 — the by-value `Option` / `Result` parameters whose
/// `unwrap`-family calls [`lower_param_unwrap`] rewrites, with the methods each
/// admits.
///
/// A parameter qualifies when it is a plain binding of declared type
/// `Option[P]` or `Result[P, E]` and the unwrapped payload is a non-`shared`
/// user struct or enum that is not one of `generics`. The payload restriction
/// is scope, not soundness — the rewrite means the same thing for any payload
/// — and keeps the lowering off the `shared` payloads whose RC-elision paths
/// (`ownership/elision.rs`'s option cursors) key on the method spelling, and
/// off primitive and `String` payloads, which were already right.
///
/// `rebound` is every name the body binds or assigns: a parameter shadowed or
/// reassigned anywhere is left alone, since a later `t` may not be the
/// parameter at all. The one shadow it omits is `let t = t.unwrap()`
/// (B-2026-09-29-40): the lowered `match` reads the parameter before the new
/// binding exists, and pass 3 leaves every `t` inside that binding's scope
/// alone ([`WalkCx::shadowed`]).
fn param_unwraps(
    params: &[Param],
    payload_types: &std::collections::HashSet<String>,
    generics: &std::collections::HashSet<String>,
    rebound: &std::collections::HashSet<String>,
) -> ParamUnwraps {
    let admits = |ga: Option<&GenericArg>| {
        let Some(GenericArg::Type(te)) = ga else {
            return false;
        };
        let TypeKind::Path(p) = &te.kind else {
            return false;
        };
        p.segments
            .last()
            .is_some_and(|n| payload_types.contains(n) && !generics.contains(n))
    };
    let mut out = ParamUnwraps::new();
    for p in params {
        let PatternKind::Binding(name) = &p.pattern.kind else {
            continue;
        };
        if rebound.contains(name) {
            continue;
        }
        let TypeKind::Path(path) = &p.ty.kind else {
            continue;
        };
        let [head] = path.segments.as_slice() else {
            continue;
        };
        let args = path.generic_args.as_deref().unwrap_or(&[]);
        let pu = match (head.as_str(), args.len()) {
            ("Option", 1) => ParamUnwrap {
                result: false,
                ok: admits(args.first()),
                err: false,
            },
            ("Result", 2) => ParamUnwrap {
                result: true,
                ok: admits(args.first()),
                err: admits(args.get(1)),
            },
            _ => continue,
        };
        if pu.ok || pu.err {
            out.insert(name.clone(), pu);
        }
    }
    out
}

/// B-2026-09-29-12 — lower `t.unwrap()` on a by-value `Option` / `Result`
/// parameter to the `match` it stands for:
///
/// ```text
/// t.unwrap()        =>  match t { Option.Some(v) => v, n => n.unwrap() }
/// t.expect("m")     =>  match t { Option.Some(v) => v, n => n.expect("m") }
/// t.unwrap_err()    =>  match t { Result.Err(v) => v, n => n.unwrap_err() }
/// ```
///
/// WHY A LOWERING. Both backends already model a parameter destructured by a
/// `match`: the arm binding is the payload's one owner, the caller stands
/// down for the variant the arm takes, and a hand-back of the binding is a
/// hand-back of the payload. The method spelling had no such model. The
/// interpreter ran the payload's `Drop` body once for the binding the unwrap
/// produced and again for the parameter, on every payload kind; codegen
/// freed a boxed `Option`'s box inside the callee while the caller's
/// `__optbox_arg_tmp` owner freed it again after the call (a segfault at
/// -O0, `double free` at -O2, with or without a `Drop` body anywhere).
/// Spelling the method as its match routes it through the one path both
/// backends already agree on, rather than teaching three more places what a
/// consuming method on a parameter means.
///
/// The failing arm keeps the method: `n` holds the `None` / `Err` (or `Ok`)
/// value, so `n.unwrap()` panics with the native message, and its span keeps
/// the original call's line and column, so the panic site is unchanged.
///
/// `expect` / `expect_err` are rewritten only over a string-literal message:
/// the method evaluates its argument before testing the variant and the arm
/// only on failure, so any other argument could reorder a side effect.
///
/// The lowering inherits the `match` spelling's own limits, which are not
/// this function's to fix: a take on only SOME paths (`if c { let x =
/// t.unwrap() }`) runs no body on the others, on every backend. Positions
/// are limited by [`lower_param_unwrap_at`].
fn lower_param_unwrap(
    expr: &mut Expr,
    uw: &ParamUnwraps,
    shadowed: &std::collections::HashSet<String>,
) {
    let ExprKind::MethodCall {
        object,
        method,
        args,
        ..
    } = &expr.kind
    else {
        return;
    };
    let ExprKind::Identifier(name) = &object.kind else {
        return;
    };
    let Some(pu) = uw.get(name).filter(|_| !shadowed.contains(name)) else {
        return;
    };
    let takes_err = match method.as_str() {
        "unwrap" | "expect" if pu.ok => false,
        "unwrap_err" | "expect_err" if pu.err => true,
        _ => return,
    };
    let arity_ok = match method.as_str() {
        "unwrap" | "unwrap_err" => args.is_empty(),
        _ => {
            matches!(args.as_slice(), [a] if a.label.is_none()
                && matches!(a.value.kind, ExprKind::StringLit(_)))
        }
    };
    if !arity_ok {
        return;
    }
    let variant = match (pu.result, takes_err) {
        (false, _) => ["Option", "Some"],
        (true, false) => ["Result", "Ok"],
        (true, true) => ["Result", "Err"],
    };

    let base = expr.span;
    let payload = format!("__karac_uw_v_{}", base.offset);
    let rest = format!("__karac_uw_n_{}", base.offset);
    let s1 = collect_synth_span(&base, 1);
    let s2 = collect_synth_span(&base, 2);
    let s3 = collect_synth_span(&base, 3);
    let s4 = collect_synth_span(&base, 4);
    let s5 = collect_synth_span(&base, 5);
    let s6 = collect_synth_span(&base, 6);

    let placeholder = Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Error,
        span: base,
    };
    let ExprKind::MethodCall {
        object,
        method,
        turbofish,
        args,
        args_close_span,
    } = std::mem::replace(expr, placeholder).kind
    else {
        unreachable!("matched MethodCall above")
    };

    // The failing arm: the original call, now on the arm's binding. The
    // call keeps the original LINE and COLUMN (the panic site) under a
    // zero-length span, so it cannot share a side-table key with the
    // scrutinee, which keeps the receiver's real span.
    let failing = Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::MethodCall {
            object: Box::new(collect_ident(&rest, s1)),
            method,
            turbofish,
            args,
            args_close_span,
        },
        span: s2,
    };
    let arms = vec![
        MatchArm {
            pattern: Pattern {
                id: crate::ids::NodeId::DUMMY,
                kind: PatternKind::TupleVariant {
                    path: variant.iter().map(|s| s.to_string()).collect(),
                    patterns: vec![Pattern {
                        id: crate::ids::NodeId::DUMMY,
                        kind: PatternKind::Binding(payload.clone()),
                        span: s3,
                    }],
                },
                span: s3,
            },
            guard: None,
            body: collect_ident(&payload, s4),
            span: s3,
        },
        MatchArm {
            pattern: Pattern {
                id: crate::ids::NodeId::DUMMY,
                kind: PatternKind::Binding(rest),
                span: s5,
            },
            guard: None,
            body: failing,
            span: s5,
        },
    ];
    // The match takes a synthesized span too: the method call's `Expr.span`
    // is its RECEIVER's, so reusing it would record the payload type at the
    // scrutinee's key.
    *expr = Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Match {
            scrutinee: object,
            arms,
        },
        span: s6,
    };
}

// ── `impl Trait` argument-position desugar ──────────────────────

fn desugar_impl_trait_args_in_program(program: &mut Program) {
    for item in &mut program.items {
        match item {
            Item::Function(f) => desugar_impl_trait_args_in_function(f),
            Item::ImplBlock(imp) => {
                for it in &mut imp.items {
                    if let ImplItem::Method(method) = it {
                        desugar_impl_trait_args_in_function(method);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Rewrite every top-level `TypeKind::ImplTrait` on `f.params[i].ty` into a
/// `TypeKind::Path` reference to a freshly synthesized anonymous generic
/// parameter `T_impl_arg_N`, and append that parameter (with the original
/// trait as its bound) to `f.generic_params`. Per-occurrence: two
/// `impl T` parameters produce two distinct synthetic params so the
/// typechecker never unifies them.
///
/// Only top-level argument-position occurrences are desugared. Return-position
/// `impl Trait` (slice 3) and TAIT-RHS `impl Trait` (slice 6) are intentionally
/// left intact so the typechecker's slice-1 stub continues to surface them.
/// Nested-through-generic-args (`Vec[impl T]`) and trait-method argument
/// position were already rejected at parse (slice 1), so they never reach
/// this pass.
///
/// `use_effects` on argument-position `impl Trait` is dropped: per the parent
/// spec the argument-position desugar produces "the same bounds (no
/// existential, no special handling downstream)" — the `with E'` clause is
/// meaningful only on return-position existentials, where slice 3 + Phase 8
/// pick it up.
/// The type node an argument-position `impl Trait` desugar rewrites: the
/// parameter type itself, or the type under a `ref` / `mut ref` borrow.
fn impl_trait_param_slot(ty: &mut TypeExpr) -> &mut TypeExpr {
    match ty.kind {
        TypeKind::Ref(_) | TypeKind::MutRef(_) => {
            let (TypeKind::Ref(inner) | TypeKind::MutRef(inner)) = &mut ty.kind else {
                unreachable!()
            };
            impl_trait_param_slot(inner)
        }
        _ => ty,
    }
}

fn desugar_impl_trait_args_in_function(f: &mut Function) {
    let mut synthetic_params: Vec<GenericParam> = Vec::new();
    let mut hoisted: Vec<WhereConstraint> = Vec::new();
    let mut counter = 0usize;
    for param in &mut f.params {
        // `ref impl Trait` / `mut ref impl Trait` are the same sugar under a
        // borrow: `[T: Trait](x: ref T)`. Only the `impl Trait` node itself is
        // rewritten; the borrow wrapping it stays.
        let slot = impl_trait_param_slot(&mut param.ty);
        let TypeKind::ImplTrait {
            trait_path,
            args,
            assoc_bindings,
            span: impl_trait_span,
            ..
        } = &slot.kind
        else {
            continue;
        };

        let synthetic_name = format!("T_impl_arg_{counter}");
        counter += 1;

        // An inline associated-type binding on an ARGUMENT-position
        // `impl Trait` is the bound-position case wearing different syntax:
        // the desugar is about to give the parameter a name, and a binding on
        // a named parameter is exactly `WhereConstraint::AssocTypeEq`
        // (B-2026-08-22-4). Emitted directly rather than left on the synthetic
        // bound because `hoist_assoc_bindings_in_program` already ran — it is
        // the FIRST pass in `desugar_program`, precisely so the later
        // synthesizing passes see hoisted input.
        //
        // Return-position `impl Trait` is NOT covered here: it has no name to
        // constrain, so its bindings ride the existential itself through
        // `lower_type_expr` into `Type::Existential::assoc_bindings`.
        for binding in assoc_bindings {
            hoisted.push(WhereConstraint::AssocTypeEq {
                type_name: synthetic_name.clone(),
                assoc_name: binding.name.clone(),
                ty: binding.ty.clone(),
                span: binding.span,
                trait_name: trait_path.segments.last().cloned(),
            });
        }

        let bound = TraitBound {
            path: trait_path.segments.clone(),
            generic_args: if args.is_empty() {
                None
            } else {
                Some(args.clone())
            },
            // Drained into `hoisted` above, in the one form the rest of the
            // compiler understands.
            assoc_bindings: Vec::new(),
            fn_sig: None,
            span: *impl_trait_span,
        };
        synthetic_params.push(GenericParam {
            name: synthetic_name.clone(),
            bounds: vec![bound],
            is_const: false,
            const_type: None,
            variance: Variance::Invariant,
            variance_span: None,
            is_variadic_shape: false,
            default: None,
            span: *impl_trait_span,
        });

        let original_span = slot.span;
        *slot = TypeExpr {
            kind: TypeKind::Path(PathExpr {
                segments: vec![synthetic_name],
                generic_args: None,
                effect_args: None,
                span: original_span,
            }),
            span: original_span,
        };
    }

    if synthetic_params.is_empty() {
        return;
    }

    if !hoisted.is_empty() {
        match &mut f.where_clause {
            Some(wc) => wc.constraints.extend(hoisted),
            none => {
                let span = match &hoisted[0] {
                    WhereConstraint::AssocTypeEq { span, .. } => *span,
                    _ => Span::default(),
                };
                *none = Some(WhereClause {
                    constraints: hoisted,
                    span,
                });
            }
        }
    }

    match &mut f.generic_params {
        Some(existing) => existing.params.extend(synthetic_params),
        None => {
            let span = synthetic_params
                .first()
                .map(|p| p.span)
                .unwrap_or_else(|| Span {
                    line: 0,
                    column: 0,
                    offset: 0,
                    length: 0,
                });
            f.generic_params = Some(GenericParams {
                params: synthetic_params,
                effect_params: Vec::new(),
                span,
            });
        }
    }
}

// ── `collect()` into a non-`Vec` FromIterator target (B-2026-08-17-36) ──────

/// The non-`Vec` `collect()` targets design.md § Iterator Adaptors promises:
/// "Every standard collection (`Vec`, `Map`, `Set`, `VecDeque`, `TreeMap`,
/// `String`) implements `FromIterator` for its natural element type."
///
/// `TreeMap` is the sixth and has no arm here: it cannot be NAMED yet
/// (B-2026-08-17-38), so a `TreeMap` annotation fails before this pass can see
/// it. When that row lands, `TreeMap` joins `Map` below with the same body.
#[derive(Clone, Copy)]
enum CollectTarget {
    Str,
    /// `Set` or `SortedSet` (B-2026-10-14-20), by the name it is built with.
    Set(&'static str),
    VecDeque,
    /// `Map` or `SortedMap` (B-2026-10-14-20), likewise.
    Map(&'static str),
}

/// Recognize a supported `collect()` target from a `let`'s type annotation.
/// Arity is part of the match so a malformed `Set[K, V]` falls through to the
/// normal (unchanged) typecheck error rather than desugaring into nonsense.
fn collect_target_of(ty: &TypeExpr) -> Option<CollectTarget> {
    let TypeKind::Path(p) = &ty.kind else {
        return None;
    };
    if p.segments.len() != 1 {
        return None;
    }
    let nargs = p.generic_args.as_ref().map_or(0, |a| a.len());
    match (p.segments[0].as_str(), nargs) {
        ("String", 0) => Some(CollectTarget::Str),
        ("Set", 1) => Some(CollectTarget::Set("Set")),
        ("SortedSet", 1) => Some(CollectTarget::Set("SortedSet")),
        ("VecDeque", 1) => Some(CollectTarget::VecDeque),
        ("Map", 2) => Some(CollectTarget::Map("Map")),
        ("SortedMap", 2) => Some(CollectTarget::Map("SortedMap")),
        _ => None,
    }
}

/// Synthesized-node span: zero LENGTH at a distinct offset.
///
/// Length zero is the load-bearing half. A `MethodCall`'s `Expr.span` covers
/// only its RECEIVER, so every node of `v.iter().map(f).collect()` already
/// shares one `SpanKey` — the base identifier's. Handing a synthesized node any
/// non-zero length near that offset would risk landing on a real node's key and
/// silently overwriting its recorded type (the collision class B-2026-08-18-7
/// and B-2026-08-18-9 were both about). Real nodes always span at least one
/// character, so a zero-length span cannot collide with one, and distinct `i`
/// keeps the synthesized nodes distinct from each other.
///
/// The offset stays inside the file so diagnostic rendering (which slices
/// `source[offset .. offset + length]`) stays in range and yields "".
fn collect_synth_span(base: &Span, i: usize) -> Span {
    Span {
        line: base.line,
        column: base.column,
        offset: base.offset + i,
        length: 0,
    }
}

fn collect_ident(name: &str, span: Span) -> Expr {
    Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Identifier(name.to_string()),
        span,
    }
}

fn collect_arg(value: Expr) -> CallArg {
    let span = value.span;
    CallArg {
        label: None,
        mut_marker: false,
        mut_marker_span: None,
        value,
        span,
    }
}

fn collect_method_call(object: Expr, method: &str, args: Vec<CallArg>, span: Span) -> Expr {
    Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::MethodCall {
            object: Box::new(object),
            method: method.to_string(),
            turbofish: None,
            args,
            args_close_span: span,
        },
        span,
    }
}

/// Methods that produce or transform an iterator, so a `collect()` on top of
/// one is the `FromIterator` terminal rather than a same-named user method.
/// Deliberately a name whitelist: this pass runs BEFORE typecheck and so has no
/// types to consult, and being wrong in the permissive direction here would
/// rewrite a user's own `collect()`.
const ITER_CHAIN_METHODS: &[&str] = &[
    // sources
    "iter",
    "iter_mut",
    "into_iter",
    "chars",
    "bytes",
    "lines",
    "values",
    "keys",
    "entries",
    "drain",
    "windows",
    "chunks",
    "split",
    "splitn",
    "char_indices",
    "match_indices",
    "matches",
    // adaptors
    "chain",
    "chunk_by",
    "cycle",
    "enumerate",
    "filter",
    "filter_map",
    "flat_map",
    "flatten",
    "inspect",
    "map",
    "peekable",
    "rev",
    "scan",
    "step_by",
    "zip",
    "take",
    "take_while",
    "skip",
    "skip_while",
    "copied",
    "cloned",
    "dedup",
    "unique",
    "sorted",
];

/// Is `e` the receiver of a `collect()` that is genuinely an iterator? A range
/// (`(0..n).collect()`) is one directly; otherwise the receiver must itself be
/// a call to a known iterator source or adaptor.
fn is_iterator_chain(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Range { .. } => true,
        ExprKind::MethodCall { method, .. } => ITER_CHAIN_METHODS.contains(&method.as_str()),
        _ => false,
    }
}

thread_local! {
    static COLLECT_THROUGH_FROM_ITERATOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with the collect-target rewrite off. The MIR pipeline needs it:
/// its library source defines `collect` through `FromIterator`, so a
/// `let s: Set[T] = it.collect()` is typed by the annotation and must reach
/// the checker as written.
pub fn with_collect_through_from_iterator<R>(f: impl FnOnce() -> R) -> R {
    let prev = COLLECT_THROUGH_FROM_ITERATOR.with(|c| c.replace(true));
    let r = f();
    COLLECT_THROUGH_FROM_ITERATOR.with(|c| c.set(prev));
    r
}

/// Rewrite `let x: T = <chain>.collect();` for a non-`Vec` target `T` into the
/// accumulate-into-`T` block the language already supports:
///
/// ```text
/// let x: Set[i64] = {
///     let __karac_collect_src_N = <chain>.collect();      // still Vec[E]
///     let mut __karac_collect_dst_N: Set[i64] = Set.new();
///     for __karac_collect_it_N in __karac_collect_src_N {
///         __karac_collect_dst_N.insert(__karac_collect_it_N);
///     }
///     __karac_collect_dst_N
/// };
/// ```
///
/// WHY A PRE-TYPECHECK DESUGAR rather than a `FromIterator` target inferred in
/// the typechecker: every phase downstream — typecheck, effects, ownership, the
/// interpreter, and codegen — then sees ordinary, already-supported code, so
/// `--interp` and both compiled backends agree BY CONSTRUCTION instead of by
/// three parallel implementations kept in sync. It also means no new span-keyed
/// side table, which is the machinery that made this class of feature expensive
/// before.
///
/// The `String` arm appends `it.to_string()` rather than branching on the
/// element type, because a pre-typecheck pass cannot know whether the element
/// is a `char` (`s.chars()....collect()`) or a `String`
/// (`v.iter().map(|s| s.to_uppercase()).collect()`) — and `push_str` accepts
/// the `to_string()` of both, while `+` accepts neither uniformly. The extra
/// `to_string()` on an already-`String` element is a copy; correctness and
/// backend parity are worth it here, and a later type-directed pass can drop it.
/// B-2026-10-14-7 — `let r: Vec[String] = it.map(|w| <chain>.collect()).collect();`.
/// The annotation's element type is what the `map` closure returns, so a bare
/// `collect()` the closure yields is built as that type, exactly as if its
/// body had been `{ let s: String = <chain>.collect(); s }`. Kara has no
/// turbofish, so without this the outer annotation is the only place the
/// inner target could be written and the chain could not be spelled at all.
/// A `Vec` element needs nothing (`collect()` builds a `Vec` already), and
/// any other element type is left to [`desugar_collect_target_at`], which
/// declines what it cannot build.
///
/// B-2026-10-29-6 — the annotation reaches every value tail of `value`: a
/// block's tail, both branches of an `if` / `if let`, every `match` arm. An
/// `if` in a function's tail position yields its branches' values, so the
/// return type aims a closure's inner `collect()` there as it does when the
/// chain is the tail itself.
fn desugar_mapped_collect_target(ty: &TypeExpr, value: &mut Expr) {
    match &mut value.kind {
        ExprKind::Block(b) => {
            if let Some(tail) = b.final_expr.as_deref_mut() {
                desugar_mapped_collect_target(ty, tail);
            }
            return;
        }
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
            if let Some(tail) = then_block.final_expr.as_deref_mut() {
                desugar_mapped_collect_target(ty, tail);
            }
            if let Some(e) = else_branch.as_deref_mut() {
                desugar_mapped_collect_target(ty, e);
            }
            return;
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                desugar_mapped_collect_target(ty, &mut arm.body);
            }
            return;
        }
        _ => {}
    }
    let TypeKind::Path(p) = &ty.kind else {
        return;
    };
    if p.segments.len() != 1 || !matches!(p.segments[0].as_str(), "Vec" | "Set" | "VecDeque") {
        return;
    }
    let Some([GenericArg::Type(elem)]) = p.generic_args.as_deref() else {
        return;
    };
    let ExprKind::MethodCall {
        method,
        args,
        object,
        ..
    } = &mut value.kind
    else {
        return;
    };
    if method != "collect" || !args.is_empty() {
        return;
    }
    let ExprKind::MethodCall {
        method: map,
        args: map_args,
        ..
    } = &mut object.kind
    else {
        return;
    };
    if map != "map" || map_args.len() != 1 {
        return;
    }
    let ExprKind::Closure { body, .. } = &mut map_args[0].value.kind else {
        return;
    };
    let body: &mut Expr = body;
    let tail = if matches!(body.kind, ExprKind::Block(_)) {
        let ExprKind::Block(b) = &mut body.kind else {
            return;
        };
        match b.final_expr.as_deref_mut() {
            Some(e) => e,
            None => return,
        }
    } else {
        body
    };
    // B-2026-10-14-6 — on the MIR pipeline `collect()` is the library's,
    // generic in its target, and the collect-target desugar stands down. So
    // the closure's `collect()` is given its target the way a programmer
    // would write it, `{ let s: T = <..>.collect(); s }`, for every element
    // type (a `Vec` one included: nothing else defaults the target there).
    if COLLECT_THROUGH_FROM_ITERATOR.with(|c| c.get()) {
        annotate_mapped_collect(elem, tail);
        return;
    }
    let base = tail.span;
    desugar_collect_target_at(elem, tail, base);
}

/// `<chain>.collect()` → `{ let __karac_mapped_collect_N: T = <chain>.collect(); __karac_mapped_collect_N }`.
fn annotate_mapped_collect(elem: &TypeExpr, tail: &mut Expr) {
    match &tail.kind {
        ExprKind::MethodCall {
            method,
            args,
            object,
            ..
        } if method == "collect" && args.is_empty() && is_iterator_chain(object) => {}
        _ => return,
    }
    let base = tail.span;
    let name = format!("__karac_mapped_collect_{}", base.offset);
    let s1 = collect_synth_span(&base, 1);
    let s2 = collect_synth_span(&base, 2);
    let placeholder = Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Error,
        span: base,
    };
    let original = std::mem::replace(tail, placeholder);
    let let_stmt = Stmt {
        id: crate::ids::NodeId::DUMMY,
        span: s1,
        kind: StmtKind::Let {
            is_mut: false,
            pattern: Pattern {
                id: crate::ids::NodeId::DUMMY,
                kind: PatternKind::Binding(name.clone()),
                span: s1,
            },
            ty: Some(elem.clone()),
            value: original,
        },
    };
    // The block takes the annotation's span, as the collect-target desugar's
    // does: the original call keeps its own span inside the `let`.
    *tail = Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Block(Block {
            stmts: vec![let_stmt],
            final_expr: Some(Box::new(collect_ident(&name, s2))),
            span: elem.span,
        }),
        span: elem.span,
    };
}

fn desugar_collect_target(ty: &TypeExpr, value: &mut Expr) {
    desugar_collect_target_at(ty, value, ty.span);
}

/// [`desugar_collect_target`] with the base for the SYNTHESIZED nodes' spans
/// given separately from the target type.
///
/// The two coincide for a `let` annotation and a `return` type — the written
/// type sits at a unique place in the source, so `ty.span` distinguishes one
/// rewrite from every other. In ARGUMENT position it does not: the target type
/// is the CALLEE'S PARAMETER, one span shared by every call site of that
/// function. Deriving the synthetic spans from it would give two call sites the
/// same `SpanKey`s, and a `String` target makes that a real miscompile rather
/// than a tidiness issue — `s.chars()...collect()` at one site and
/// `v.iter().map(to_upper)...collect()` at another record `char` and `String`
/// for the same element key, last write wins. Callers in argument position pass
/// the ARGUMENT's own span instead, which is unique per call.
///
/// The BLOCK keeps `ty.span` in both cases: no expression is recorded at a type
/// annotation's span, and two call sites recording the same target type under
/// one key is a harmless agreement rather than a collision.
fn desugar_collect_target_at(ty: &TypeExpr, value: &mut Expr, synth_base: Span) {
    if COLLECT_THROUGH_FROM_ITERATOR.with(|c| c.get()) {
        return;
    }
    let Some(target) = collect_target_of(ty) else {
        return;
    };
    // Only a bare zero-arg `collect()` whose RECEIVER is recognizably an
    // iterator. `collect` is an ordinary method name, so a user type may define
    // its own returning one of these very targets — rewriting that would
    // silently re-iterate a finished collection instead of building one. Gating
    // on the receiver keeps this closed: an unrecognized chain is left exactly
    // as it is today (the annotation still fails to typecheck), which is a safe
    // failure rather than a wrong one.
    match &value.kind {
        ExprKind::MethodCall {
            method,
            args,
            object,
            ..
        } if method == "collect" && args.is_empty() && is_iterator_chain(object) => {}
        _ => return,
    }

    let base = synth_base;
    let src_name = format!("__karac_collect_src_{}", base.offset);
    let dst_name = format!("__karac_collect_dst_{}", base.offset);
    let it_name = format!("__karac_collect_it_{}", base.offset);

    // The block itself takes the ANNOTATION's span: it is the node whose type
    // is the target, so a diagnostic about the target points at the written
    // target, and no EXPRESSION is recorded at a type annotation's span.
    let block_span = ty.span;
    let s1 = collect_synth_span(&base, 1);
    let s2 = collect_synth_span(&base, 2);
    let s3 = collect_synth_span(&base, 3);
    let s4 = collect_synth_span(&base, 4);
    let s5 = collect_synth_span(&base, 5);
    let s6 = collect_synth_span(&base, 6);
    let s7 = collect_synth_span(&base, 7);
    let s8 = collect_synth_span(&base, 8);
    let s9 = collect_synth_span(&base, 9);

    // `let __src = <the original collect call>;` — untouched, so the chain keeps
    // its own spans and its `Vec[E]` typing.
    let placeholder = Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Error,
        span: value.span,
    };
    let original = std::mem::replace(value, placeholder);
    let src_stmt = Stmt {
        id: crate::ids::NodeId::DUMMY,
        span: s1,
        kind: StmtKind::Let {
            is_mut: false,
            pattern: Pattern {
                id: crate::ids::NodeId::DUMMY,
                kind: PatternKind::Binding(src_name.clone()),
                span: s1,
            },
            ty: None,
            value: original,
        },
    };

    // `let mut __dst: T = <ctor>;`
    let ctor = match target {
        CollectTarget::Str => Expr {
            id: crate::ids::NodeId::DUMMY,
            kind: ExprKind::StringLit(String::new()),
            span: s2,
        },
        CollectTarget::Set(_) | CollectTarget::VecDeque | CollectTarget::Map(_) => {
            let coll = match target {
                CollectTarget::Set(name) | CollectTarget::Map(name) => name,
                _ => "VecDeque",
            };
            Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Call {
                    callee: Box::new(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        kind: ExprKind::Path {
                            segments: vec![coll.to_string(), "new".to_string()],
                            generic_args: None,
                        },
                        span: s2,
                    }),
                    args: Vec::new(),
                },
                span: s2,
            }
        }
    };
    let dst_stmt = Stmt {
        id: crate::ids::NodeId::DUMMY,
        span: s3,
        kind: StmtKind::Let {
            is_mut: true,
            pattern: Pattern {
                id: crate::ids::NodeId::DUMMY,
                kind: PatternKind::Binding(dst_name.clone()),
                span: s3,
            },
            ty: Some(ty.clone()),
            value: ctor,
        },
    };

    // The per-element append.
    let append = match target {
        CollectTarget::Str => {
            let as_string =
                collect_method_call(collect_ident(&it_name, s4), "to_string", Vec::new(), s5);
            collect_method_call(
                collect_ident(&dst_name, s6),
                "push_str",
                vec![collect_arg(as_string)],
                s7,
            )
        }
        CollectTarget::Set(_) => collect_method_call(
            collect_ident(&dst_name, s6),
            "insert",
            vec![collect_arg(collect_ident(&it_name, s4))],
            s7,
        ),
        CollectTarget::VecDeque => collect_method_call(
            collect_ident(&dst_name, s6),
            "push_back",
            vec![collect_arg(collect_ident(&it_name, s4))],
            s7,
        ),
        CollectTarget::Map(_) => {
            // The element is the `(K, V)` pair every `Map` FromIterator takes.
            let k = Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::TupleIndex {
                    object: Box::new(collect_ident(&it_name, s4)),
                    index: 0,
                },
                span: s4,
            };
            let v = Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::TupleIndex {
                    object: Box::new(collect_ident(&it_name, s5)),
                    index: 1,
                },
                span: s5,
            };
            collect_method_call(
                collect_ident(&dst_name, s6),
                "insert",
                vec![collect_arg(k), collect_arg(v)],
                s7,
            )
        }
    };

    let for_stmt = Stmt {
        id: crate::ids::NodeId::DUMMY,
        span: s8,
        kind: StmtKind::Expr(Expr {
            id: crate::ids::NodeId::DUMMY,
            kind: ExprKind::For {
                label: None,
                pattern: Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Binding(it_name),
                    span: s4,
                },
                // B-2026-10-14-16: `into_iter()`, because a bare `for` over a
                // `Vec` lends its elements, and the append moves each one.
                iterable: Box::new(collect_method_call(
                    collect_ident(&src_name, s1),
                    "into_iter",
                    Vec::new(),
                    collect_synth_span(&base, 10),
                )),
                body: Block {
                    stmts: vec![Stmt {
                        id: crate::ids::NodeId::DUMMY,
                        span: s7,
                        kind: StmtKind::Expr(append),
                    }],
                    final_expr: None,
                    span: s8,
                },
                attributes: Vec::new(),
                par: None,
            },
            span: s8,
        }),
    };

    *value = Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: ExprKind::Block(Block {
            stmts: vec![src_stmt, dst_stmt, for_stmt],
            // `s9`, NOT `s6` — the block's tail must not share a span with the
            // `__dst` receiver inside the loop. When it did, the ownership CFG
            // saw the tail's MOVE and the loop body's USE at one `SpanKey` and
            // could not order them, so every `collect()` into a non-`Vec`
            // target reported `perf[rc-fallback]: RC fallback inserted for
            // '__karac_collect_dst_N' (direct re-use after consume)` — a note
            // naming a synthesized binding the user never wrote, attached to an
            // RC box the code does not need. The hand-written equivalent of
            // this same block checks clean, which is what identified the shared
            // span rather than the shape as the cause.
            final_expr: Some(Box::new(collect_ident(&dst_name, s9))),
            span: block_span,
        }),
        span: block_span,
    };
}

/// One `karac_hash_bytes_of_<T>` per type carrying a user `impl Hash`, so a
/// `Map`/`Set` key can be hashed through the impl the author wrote
/// (B-2026-08-26-10).
///
/// # Why a synthesized Kāra function rather than direct emission
///
/// `Hash.hash` is GENERIC over the hasher (`fn hash[H: Hasher](ref self,
/// hasher: mut ref H)`), so calling it needs a monomorph bound to a concrete
/// `H`. Codegen's monomorphizer is driven from CALL SITES — it infers the
/// substitution from an argument list — so requesting an instance from inside
/// the synthesized LLVM hash function, which works below the AST, would mean
/// reimplementing that inference at the wrong layer. Emitting the call as
/// ORDINARY KĀRA source instead lets the existing pipeline do all of it:
/// resolve, typecheck, and mono see a normal call and produce
/// `<T>.hash$KeyByteSink` with no new machinery. The synthesized hash function
/// then calls one plain non-generic symbol.
///
/// It also gives the interpreter and codegen the same bytes by construction,
/// since both run the same wrapper body.
///
/// # Why it returns BYTES rather than a digest
///
/// design.md § `Hash` and `Hasher` splits the two questions: `Hash` decides
/// WHICH BYTES a value contributes, the container's `BuildHasher` decides how
/// they become a digest. Returning the byte string keeps that split — the
/// caller feeds it to whichever hasher the container was built with, so a user
/// `impl Hash` composes with a user `BuildHasher` instead of competing with it.
///
/// Parsed from source rather than hand-built as AST nodes: the body is six
/// lines, and a parsed one cannot drift from what the same text would mean if a
/// user wrote it.
fn synthesize_user_hash_byte_wrappers(program: &mut Program) {
    let targets: Vec<String> = program
        .items
        .iter()
        .filter_map(|item| {
            let Item::ImplBlock(imp) = item else {
                return None;
            };
            let is_hash = imp
                .trait_name
                .as_ref()
                .and_then(|t| t.segments.last())
                .is_some_and(|n| n == "Hash");
            if !is_hash {
                return None;
            }
            match &imp.target_type.kind {
                TypeKind::Path(p) => p.segments.last().cloned(),
                _ => None,
            }
        })
        .collect();
    if targets.is_empty() {
        return;
    }
    let mut src = String::new();
    for t in &targets {
        // A wrapper already present (a re-desugar of an already-desugared
        // program, which the REPL does) must not be added twice.
        if program
            .items
            .iter()
            .any(|i| matches!(i, Item::Function(f) if f.name == format!("karac_hash_bytes_of_{t}")))
        {
            continue;
        }
        src.push_str(&format!(
            "fn karac_hash_bytes_of_{t}(k: ref {t}) -> Vec[u8] {{\n\
             \x20   let mut s = KeyByteSink {{ bytes: [] }};\n\
             \x20   k.hash(mut s);\n\
             \x20   return s.bytes;\n\
             }}\n"
        ));
    }
    if src.is_empty() {
        return;
    }
    let parsed = crate::parse(&src);
    debug_assert!(
        parsed.errors.is_empty(),
        "synthesized hash-byte wrapper failed to parse: {:?}",
        parsed.errors
    );
    program.items.extend(parsed.program.items);
}
