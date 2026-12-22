// src/span_visitor.rs

//! AST span visitor + a per-module `Span → file` lookup table.
//!
//! Used by the multi-file project-mode codegen path so late-phase
//! diagnostics (effect / ownership / concurrency / codegen / link)
//! can recover file-of-origin context. The super-program is built
//! by concatenating all module items; spans keep their original
//! `(offset, length, line, column)`, but the original `PathBuf` is
//! discarded by the concat. We rebuild it: at concat time we walk
//! every item's spans and record which module index owns each key;
//! at format time the diagnostic emitter looks the span up and
//! prefixes the message with `file:line:col`.
//!
//! Collision handling: if the same `(offset, length, line, column)`
//! key appears in two or more modules — which can happen when
//! distinct files have identical leading bytes, or when baked
//! stdlib items are spliced into multiple modules — the lookup
//! returns `None` and the caller falls back to the file-less
//! `line:col` form. Graceful degradation; never an error.

use crate::ast::{
    Block, CallArg, ClosureParam, EnsuresClause, Expr, ExprKind, ExternItem, FieldInit,
    FieldPattern, Function, ImplBlock, ImplItem, Item, MatchArm, Param, ParsedInterpolationPart,
    Pattern, PatternKind, ProviderBinding, Stmt, StmtKind, TypeExpr,
};
use crate::ids::NodeId;
use crate::token::Span;

/// Recursively visit every `Span` reachable from `item`, calling
/// `visit` once per encountered span. Coverage targets the surface
/// most likely to host a late-phase diagnostic — function bodies,
/// statements, expressions, patterns — but the outer span of every
/// item variant is always visited so even item-level errors map.
pub fn visit_item_spans(item: &Item, visit: &mut impl FnMut(&Span)) {
    match item {
        Item::Function(f) => visit_function(f, visit),
        Item::StructDef(s) => {
            visit(&s.span);
            visit(&s.head);
            visit_generics(
                s.generic_params.as_ref(),
                &[],
                s.where_clause.as_ref(),
                visit,
            );
            // The keyword spans the `sync struct` migration's machine-applicable
            // edits are built from (`ownership/concurrent_shared.rs`). Missing
            // them here left them at file-local offsets under the multi-module
            // rebase in `module.rs`, so the migration's edits for every module
            // after the first pointed into the wrong file region — the same
            // class as B-2026-08-11-35, on a different trigger.
            visit(&s.struct_keyword_span);
            if let Some(k) = &s.kind_keyword_span {
                visit(k);
            }
            for field in &s.fields {
                visit(&field.span);
                // The field's name, which the editor's go-to-definition and
                // the `mut ` strip edit read: left behind by the multi-module
                // rebase, it pointed into the first module (B-2026-11-17-71).
                visit(&field.name_span);
                if let Some(m) = &field.mut_keyword_span {
                    visit(m);
                }
                visit_type(&field.ty, visit);
            }
            for inv in s.invariants.iter().chain(s.impl_invariants.iter()) {
                visit_expr(inv, visit);
            }
        }
        Item::UnionDef(u) => {
            visit(&u.span);
            for field in &u.fields {
                visit(&field.span);
                visit_type(&field.ty, visit);
            }
        }
        Item::EnumDef(e) => {
            visit(&e.span);
            visit(&e.head);
            visit_generics(
                e.generic_params.as_ref(),
                &[],
                e.where_clause.as_ref(),
                visit,
            );
            for v in &e.variants {
                visit(&v.span);
                match &v.kind {
                    crate::ast::VariantKind::Unit => {}
                    crate::ast::VariantKind::Tuple(tys) => {
                        for t in tys {
                            visit_type(t, visit);
                        }
                    }
                    crate::ast::VariantKind::Struct(fields) => {
                        for f in fields {
                            visit(&f.span);
                            visit_type(&f.ty, visit);
                        }
                    }
                }
            }
        }
        Item::TraitDef(t) => {
            visit(&t.span);
            visit_generics(
                t.generic_params.as_ref(),
                &t.supertraits,
                t.where_clause.as_ref(),
                visit,
            );
            for ti in &t.items {
                match ti {
                    crate::ast::TraitItem::Method(m) => {
                        visit(&m.span);
                        visit_generics(
                            m.generic_params.as_ref(),
                            &[],
                            m.where_clause.as_ref(),
                            visit,
                        );
                        // The `self` receiver's own token span — not covered by
                        // any `Param`, since the receiver is not one.
                        if let Some(sp) = &m.self_span {
                            visit(sp);
                        }
                        for p in &m.params {
                            visit_param(p, visit);
                        }
                        if let Some(rt) = &m.return_type {
                            visit_type(rt, visit);
                        }
                        for req in &m.requires {
                            visit_expr(req, visit);
                        }
                        for ens in &m.ensures {
                            visit_ensures(ens, visit);
                        }
                        if let Some(body) = &m.body {
                            visit_block(body, visit);
                        }
                    }
                    crate::ast::TraitItem::AssocType(a) => {
                        visit(&a.span);
                        visit_generics(
                            a.generic_params.as_ref(),
                            &a.bounds,
                            a.where_clause.as_ref(),
                            visit,
                        );
                    }
                }
            }
        }
        Item::TraitAlias(a) => {
            visit(&a.span);
            visit_generics(
                a.generic_params.as_ref(),
                &a.bounds,
                a.where_clause.as_ref(),
                visit,
            );
        }
        Item::MarkerTrait(m) => {
            visit(&m.span);
            visit_generics(
                m.generic_params.as_ref(),
                &m.supertraits,
                m.where_clause.as_ref(),
                visit,
            );
        }
        Item::ImplBlock(b) => visit_impl_block(b, visit),
        Item::EffectResource(r) => {
            visit(&r.span);
            if let Some(k) = &r.key_param {
                visit(&k.span);
                visit(&k.name_span);
                visit_type(&k.ty, visit);
            }
            for bound in &r.provider_bounds {
                visit(&bound.name_span);
                if let Some(args) = &bound.args {
                    visit_generic_args(args, visit);
                }
            }
            if let Some(d) = &r.default {
                visit_expr(d, visit);
            }
        }
        Item::EffectGroup(g) => visit(&g.span),
        Item::EffectVerbDecl(v) => visit(&v.span),
        Item::LayoutDef(l) => visit(&l.span),
        // Each segment's and each imported name's span too: a merged test
        // companion's spans are shifted past its sibling's, and an import's
        // diagnostics point at a segment or a name (B-2026-11-13-40).
        Item::Import(i) => {
            visit(&i.span);
            i.path_spans.iter().for_each(&mut *visit);
            i.items.iter().for_each(|ii| visit(&ii.span));
        }
        Item::ConstDecl(c) => {
            visit(&c.span);
            visit_type(&c.ty, visit);
            visit_expr(&c.value, visit);
        }
        Item::ModuleBinding(b) => {
            visit(&b.span);
            // The name's own span, which E_MODULE_LET's fix measures from:
            // unrebased, a module after the first one underflowed it
            // (B-2026-11-18-15).
            visit(&b.name_span);
            if let Some(ref ty) = b.ty {
                visit_type(ty, visit);
            }
            visit_expr(&b.value, visit);
        }
        Item::TestCase(t) => {
            visit(&t.span);
            visit(&t.name_span);
            for a in &t.attributes {
                visit(&a.span);
                for arg in &a.args {
                    visit(&arg.span);
                    if let Some(v) = &arg.value {
                        visit_expr(v, visit);
                    }
                }
            }
            visit_block(&t.body, visit);
        }
        Item::AliasDecl(a) => visit(&a.span),
        Item::IndependentDecl(i) => visit(&i.span),
        Item::ExternFunction(e) => {
            visit(&e.span);
            for p in &e.params {
                visit_param(p, visit);
            }
            if let Some(rt) = &e.return_type {
                visit_type(rt, visit);
            }
        }
        Item::ExternBlock(b) => {
            visit(&b.span);
            for it in &b.items {
                match it {
                    ExternItem::Function(e) => {
                        visit(&e.span);
                        for p in &e.params {
                            visit_param(p, visit);
                        }
                        if let Some(rt) = &e.return_type {
                            visit_type(rt, visit);
                        }
                    }
                    ExternItem::OpaqueType(o) => {
                        visit(&o.span);
                    }
                }
            }
        }
        Item::TypeAlias(a) => {
            visit(&a.span);
            visit_generics(a.generic_params.as_ref(), &[], None, visit);
            visit_type(&a.ty, visit);
            if let Some(r) = &a.refinement {
                visit_expr(r, visit);
            }
        }
        Item::DistinctType(d) => {
            visit(&d.span);
            visit_generics(d.generic_params.as_ref(), &[], None, visit);
            visit_type(&d.base_type, visit);
            if let Some(r) = &d.refinement {
                visit_expr(r, visit);
            }
        }
    }
}

fn visit_function(f: &Function, visit: &mut impl FnMut(&Span)) {
    visit(&f.span);
    visit_generics(
        f.generic_params.as_ref(),
        &[],
        f.where_clause.as_ref(),
        visit,
    );
    for p in &f.params {
        visit_param(p, visit);
    }
    if let Some(rt) = &f.return_type {
        visit_type(rt, visit);
    }
    for req in &f.requires {
        visit_expr(req, visit);
    }
    for ens in &f.ensures {
        visit_ensures(ens, visit);
    }
    visit_block(&f.body, visit);
}

fn visit_impl_block(b: &ImplBlock, visit: &mut impl FnMut(&Span)) {
    visit(&b.span);
    visit_generics(
        b.generic_params.as_ref(),
        &[],
        b.where_clause.as_ref(),
        visit,
    );
    visit_type(&b.target_type, visit);
    for ii in &b.items {
        match ii {
            ImplItem::Method(m) => visit_function(m, visit),
            ImplItem::AssocType(a) => {
                visit(&a.span);
                visit_generics(
                    a.generic_params.as_ref(),
                    &[],
                    a.where_clause.as_ref(),
                    visit,
                );
                visit_type(&a.ty, visit);
            }
        }
    }
}

fn visit_param(p: &Param, visit: &mut impl FnMut(&Span)) {
    visit(&p.span);
    visit_pattern(&p.pattern, visit);
    visit_type(&p.ty, visit);
    if let Some(d) = &p.default_value {
        visit_expr(d, visit);
    }
}

fn visit_ensures(e: &EnsuresClause, visit: &mut impl FnMut(&Span)) {
    visit(&e.span);
    visit_expr(&e.body, visit);
}

fn visit_type(t: &TypeExpr, visit: &mut impl FnMut(&Span)) {
    // The outer span suffices for v1 — late-phase diagnostics rarely
    // pin a sub-region of a type expression. Deeper coverage (per
    // `TypeKind` variant) is a nice-to-have follow-up.
    visit(&t.span);
}

// ── Generics, bounds, where-clauses (B-2026-08-12-30) ────────────
//
// These were absent from the walker ENTIRELY — not a missing field but a
// missing subtree: `generic_params`, `bounds`, `where_clause` and
// `supertraits` appeared nowhere in either half, and `TraitBound` /
// `WhereClause` were never named. Under `module.rs`'s multi-module rebase
// every span around them shifted while they kept their FILE-LOCAL offsets,
// which is exactly the condition that file's own comment warns about: "a span
// this walk MISSES stays at its file-local offset and can still collide".
//
// Adding spans to the walk only WIDENS `module.rs`'s `max_end`, so this is
// additive by construction rather than behaviour-altering.

fn visit_generic_args(args: &[crate::ast::GenericArg], visit: &mut impl FnMut(&Span)) {
    for a in args {
        match a {
            crate::ast::GenericArg::Type(t) => visit_type(t, visit),
            crate::ast::GenericArg::Const(e) => visit_expr(e, visit),
            crate::ast::GenericArg::Shape(s) => {
                visit(&s.span);
                for d in &s.dims {
                    match d {
                        crate::ast::ShapeDim::Const(e) => visit_expr(e, visit),
                        crate::ast::ShapeDim::Dynamic { span }
                        | crate::ast::ShapeDim::Splice { span, .. } => visit(span),
                    }
                }
            }
        }
    }
}

fn visit_trait_bound(b: &crate::ast::TraitBound, visit: &mut impl FnMut(&Span)) {
    visit(&b.span);
    if let Some(args) = &b.generic_args {
        visit_generic_args(args, visit);
    }
    if let Some(sig) = &b.fn_sig {
        visit_type(sig, visit);
    }
}

fn visit_generic_params(g: &crate::ast::GenericParams, visit: &mut impl FnMut(&Span)) {
    visit(&g.span);
    for p in &g.params {
        visit(&p.span);
        if let Some(v) = &p.variance_span {
            visit(v);
        }
        if let Some(ct) = &p.const_type {
            visit_type(ct, visit);
        }
        for b in &p.bounds {
            visit_trait_bound(b, visit);
        }
    }
    for ep in &g.effect_params {
        visit(&ep.span);
        for b in &ep.bounds {
            visit_trait_bound(b, visit);
        }
    }
}

fn visit_where_clause(w: &crate::ast::WhereClause, visit: &mut impl FnMut(&Span)) {
    visit(&w.span);
    for c in &w.constraints {
        match c {
            crate::ast::WhereConstraint::TypeBound { bounds, span, .. } => {
                visit(span);
                for b in bounds {
                    visit_trait_bound(b, visit);
                }
            }
            crate::ast::WhereConstraint::AssocTypeEq { ty, span, .. } => {
                visit(span);
                visit_type(ty, visit);
            }
            crate::ast::WhereConstraint::ProjectionBound {
                projection,
                bounds,
                span,
            } => {
                visit(span);
                visit_type(projection, visit);
                for b in bounds {
                    visit_trait_bound(b, visit);
                }
            }
            crate::ast::WhereConstraint::ConstPredicate { expr, span } => {
                visit(span);
                visit_expr(expr, visit);
            }
        }
    }
}

/// The three-in-one call every generics-carrying item arm makes. Keeping it
/// one helper is what makes the audit tractable: a new carrier needs one line,
/// not three that can drift apart.
fn visit_generics(
    generic_params: Option<&crate::ast::GenericParams>,
    bounds: &[crate::ast::TraitBound],
    where_clause: Option<&crate::ast::WhereClause>,
    visit: &mut impl FnMut(&Span),
) {
    if let Some(g) = generic_params {
        visit_generic_params(g, visit);
    }
    for b in bounds {
        visit_trait_bound(b, visit);
    }
    if let Some(w) = where_clause {
        visit_where_clause(w, visit);
    }
}

fn visit_block(b: &Block, visit: &mut impl FnMut(&Span)) {
    visit(&b.span);
    for s in &b.stmts {
        visit_stmt(s, visit);
    }
    if let Some(fe) = &b.final_expr {
        visit_expr(fe, visit);
    }
}

fn visit_stmt(s: &Stmt, visit: &mut impl FnMut(&Span)) {
    visit(&s.span);
    match &s.kind {
        StmtKind::Let {
            pattern, ty, value, ..
        } => {
            visit_pattern(pattern, visit);
            if let Some(t) = ty {
                visit_type(t, visit);
            }
            visit_expr(value, visit);
        }
        StmtKind::LetUninit { name_span, ty, .. } => {
            visit(name_span);
            visit_type(ty, visit);
        }
        StmtKind::LetElse {
            pattern,
            ty,
            value,
            else_block,
            ..
        } => {
            visit_pattern(pattern, visit);
            if let Some(t) = ty {
                visit_type(t, visit);
            }
            visit_expr(value, visit);
            visit_block(else_block, visit);
        }
        StmtKind::Defer { body } => visit_block(body, visit),
        StmtKind::ErrDefer { body, .. } => visit_block(body, visit),
        StmtKind::Assign { target, value } => {
            visit_expr(target, visit);
            visit_expr(value, visit);
        }
        StmtKind::MultiAssign { targets, values } => {
            for t in targets {
                visit_expr(t, visit);
            }
            for v in values {
                visit_expr(v, visit);
            }
        }
        StmtKind::CompoundAssign { target, value, .. } => {
            visit_expr(target, visit);
            visit_expr(value, visit);
        }
        StmtKind::Expr(e) => visit_expr(e, visit),
    }
}

fn visit_expr(e: &Expr, visit: &mut impl FnMut(&Span)) {
    visit(&e.span);
    match &e.kind {
        ExprKind::Integer(_, _)
        | ExprKind::Float(_, _)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CStringLit { .. }
        | ExprKind::Bool(_)
        | ExprKind::Identifier(_)
        | ExprKind::Path { .. }
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::PipePlaceholder
        | ExprKind::Continue { .. }
        | ExprKind::Error => {}
        ExprKind::InterpolatedStringLit(parts) => {
            for p in parts {
                if let ParsedInterpolationPart::Expr(inner, _) = p {
                    visit_expr(inner, visit);
                }
            }
        }
        ExprKind::Binary { left, right, .. } => {
            visit_expr(left, visit);
            visit_expr(right, visit);
        }
        ExprKind::Unary { operand, .. } => visit_expr(operand, visit),
        ExprKind::Question(inner) => visit_expr(inner, visit),
        ExprKind::OptionalChain { object, args, .. } => {
            visit_expr(object, visit);
            if let Some(a) = args {
                for arg in a {
                    visit_call_arg(arg, visit);
                }
            }
        }
        ExprKind::NilCoalesce { left, right } => {
            visit_expr(left, visit);
            visit_expr(right, visit);
        }
        ExprKind::Call { callee, args } => {
            visit_expr(callee, visit);
            for a in args {
                visit_call_arg(a, visit);
            }
        }
        ExprKind::MethodCall {
            object,
            args,
            args_close_span,
            ..
        } => {
            visit_expr(object, visit);
            for a in args {
                visit_call_arg(a, visit);
            }
            // The closing `)`'s own span, which no other span covers: the
            // typechecker keys side-table entries on it (a bit intrinsic's
            // receiver width, a sort's element type). B-2026-10-03-47: the
            // f-string rebase skipped it, so every method call inside a hole
            // kept the synthetic wrapper's coordinates and two holes'
            // entries collided, the later one winning.
            visit(args_close_span);
        }
        ExprKind::FieldAccess { object, .. } => visit_expr(object, visit),
        ExprKind::TupleIndex { object, .. } => visit_expr(object, visit),
        ExprKind::Index { object, index } => {
            visit_expr(object, visit);
            visit_expr(index, visit);
        }
        ExprKind::Block(b) | ExprKind::Comptime(b) => visit_block(b, visit),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            visit_expr(condition, visit);
            visit_block(then_block, visit);
            if let Some(e) = else_branch {
                visit_expr(e, visit);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_branch,
        } => {
            visit_pattern(pattern, visit);
            visit_expr(value, visit);
            visit_block(then_block, visit);
            if let Some(e) = else_branch {
                visit_expr(e, visit);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            visit_expr(scrutinee, visit);
            for arm in arms {
                visit_match_arm(arm, visit);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            visit_expr(condition, visit);
            visit_block(body, visit);
        }
        ExprKind::WhileLet {
            pattern,
            value,
            body,
            ..
        } => {
            visit_pattern(pattern, visit);
            visit_expr(value, visit);
            visit_block(body, visit);
        }
        ExprKind::For {
            pattern,
            iterable,
            body,
            par,
            ..
        } => {
            if let Some(n) = par.as_ref().and_then(|p| p.limit.as_ref()) {
                visit_expr(n, visit);
            }
            visit_pattern(pattern, visit);
            visit_expr(iterable, visit);
            visit_block(body, visit);
        }
        ExprKind::Loop { body, .. } => visit_block(body, visit),
        ExprKind::LabeledBlock {
            label_span, body, ..
        } => {
            visit(label_span);
            visit_block(body, visit);
        }
        ExprKind::Closure {
            params,
            prefix_span,
            body,
            ..
        } => {
            if let Some(ps) = prefix_span {
                visit(ps);
            }
            for cp in params {
                visit_closure_param(cp, visit);
            }
            visit_expr(body, visit);
        }
        ExprKind::Return(opt) => {
            if let Some(inner) = opt {
                visit_expr(inner, visit);
            }
        }
        ExprKind::Break { value, .. } => {
            if let Some(v) = value {
                visit_expr(v, visit);
            }
        }
        ExprKind::Tuple(exprs) | ExprKind::ArrayLiteral(exprs) => {
            for x in exprs {
                visit_expr(x, visit);
            }
        }
        ExprKind::PrefixCollectionLiteral { items, .. } => {
            for x in items {
                visit_expr(x, visit);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            visit_expr(value, visit);
            visit_expr(count, visit);
        }
        ExprKind::MapLiteral { entries: pairs, .. } => {
            for (k, v) in pairs {
                visit_expr(k, visit);
                visit_expr(v, visit);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                visit_field_init(f, visit);
            }
            if let Some(sp) = spread {
                visit_expr(sp, visit);
            }
        }
        ExprKind::Pipe { left, right } => {
            visit_expr(left, visit);
            visit_expr(right, visit);
        }
        ExprKind::Cast { expr, ty } => {
            visit_expr(expr, visit);
            visit_type(ty, visit);
        }
        ExprKind::OffsetOf { ty, field_path: _ } => {
            visit_type(ty, visit);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                visit_expr(s, visit);
            }
            if let Some(e) = end {
                visit_expr(e, visit);
            }
        }
        ExprKind::Unsafe(b) | ExprKind::Try(b) | ExprKind::Seq(b) | ExprKind::Par(b) => {
            visit_block(b, visit);
        }
        ExprKind::Lock { mutex, body, .. } => {
            visit_expr(mutex, visit);
            visit_block(body, visit);
        }
        ExprKind::Providers { bindings, body } => {
            for pb in bindings {
                visit_provider_binding(pb, visit);
            }
            visit_block(body, visit);
        }
    }
}

fn visit_call_arg(a: &CallArg, visit: &mut impl FnMut(&Span)) {
    visit(&a.span);
    // The `mut` keyword's OWN span, not covered by `a.span` (which starts at
    // the label in `f(name: mut x)`). B-2026-08-11-35: missing it here meant
    // the f-string rebase left it at the synthetic wrapper's coordinates
    // while everything around it moved, and the machine-applicable deletion
    // built from it then landed ~77 bytes early and ate the file.
    if let Some(m) = &a.mut_marker_span {
        visit(m);
    }
    visit_expr(&a.value, visit);
}

fn visit_match_arm(a: &MatchArm, visit: &mut impl FnMut(&Span)) {
    visit(&a.span);
    visit_pattern(&a.pattern, visit);
    if let Some(g) = &a.guard {
        visit_expr(g, visit);
    }
    visit_expr(&a.body, visit);
}

fn visit_closure_param(cp: &ClosureParam, visit: &mut impl FnMut(&Span)) {
    visit(&cp.span);
    visit_pattern(&cp.pattern, visit);
    if let Some(t) = &cp.ty {
        visit_type(t, visit);
    }
}

fn visit_field_init(f: &FieldInit, visit: &mut impl FnMut(&Span)) {
    visit(&f.span);
    visit_expr(&f.value, visit);
}

fn visit_provider_binding(pb: &ProviderBinding, visit: &mut impl FnMut(&Span)) {
    visit(&pb.resource_span);
    visit_expr(&pb.value, visit);
}

fn visit_pattern(p: &Pattern, visit: &mut impl FnMut(&Span)) {
    visit(&p.span);
    match &p.kind {
        PatternKind::Wildcard
        | PatternKind::Binding(_)
        | PatternKind::Literal(_)
        | PatternKind::RangePattern { .. } => {}
        PatternKind::AtBinding { pattern, .. } => visit_pattern(pattern, visit),
        PatternKind::Struct { fields, .. } => {
            for fp in fields {
                visit_field_pattern(fp, visit);
            }
        }
        PatternKind::TupleVariant { patterns, .. } | PatternKind::Tuple(patterns) => {
            for inner in patterns {
                visit_pattern(inner, visit);
            }
        }
        PatternKind::Or(alts) => {
            for inner in alts {
                visit_pattern(inner, visit);
            }
        }
        PatternKind::Slice {
            prefix,
            rest: _,
            suffix,
        } => {
            for inner in prefix.iter().chain(suffix.iter()) {
                visit_pattern(inner, visit);
            }
        }
    }
}

fn visit_field_pattern(fp: &FieldPattern, visit: &mut impl FnMut(&Span)) {
    visit(&fp.span);
    if let Some(inner) = &fp.pattern {
        visit_pattern(inner, visit);
    }
}

// ── Mutable span shift (f-string interpolation rebase) ─────────
//
// `shift_expr_spans` rebases every `Span` reachable from an expression
// from re-parse-wrapper coordinates to absolute source coordinates. The
// parser uses it after re-parsing an f-string interpolation hole inside
// the synthetic `fn __interp__() { … }` wrapper: the re-parse produces
// spans relative to that wrapper string, so without rebasing (a) distinct
// holes at the same syntactic position alias in the `(offset, length)`
// SpanKey that every codegen/typecheck side-table keys on
// (B-2026-06-09-1), and (b) `line`/`column` point into the synthetic
// wrapper, so any diagnostic that targets a sub-expr of the hole reports
// the wrong source position (B-2026-06-09-1a).
//
// The wrapper is `fn __interp__() { RAW; }`; RAW's first byte sits at
// wrapper offset 18 / line 1 / column 19 (1-indexed). Given the hole's
// absolute `(offset, line, column)` in the source, every wrapper-relative
// span maps back exactly: `offset` shifts by a constant; a span on wrapper
// line 1 shares the hole's start line and shifts its column; a span on a
// later line (a multi-line hole body) keeps its column verbatim — RAW is a
// verbatim copy, so its internal line breaks align wrapper and source
// line-for-line and the column is already source-accurate — and only its
// line number offsets past the hole's start line.
//
// This mirrors the immutable `visit_*` walkers above over the
// expression-reachable surface; keep the two in lockstep when the AST
// grows a node — a missed arm leaves a stale span, which is exactly the
// bug class this fixes.
/// Rebase ONE span from the synthetic `fn __interp__() { … }` wrapper back onto
/// the enclosing source.
///
/// Split out of `shift_expr_spans` for B-2026-08-11-5: the nested parse of an
/// interpolation hole produces DIAGNOSTICS and FIX-EDITS as well as an
/// expression, and all three need the identical rebase. Keeping one
/// implementation is the point — a second copy of these two deltas would be
/// free to drift, and a diagnostic that points at the wrong line is barely
/// better than the discarded one it replaces.
pub fn shift_interp_span(s: &mut Span, hole_offset: usize, hole_line: usize, hole_column: usize) {
    const PREFIX_LEN: usize = "fn __interp__() { ".len(); // 18
    let offset_delta = hole_offset as isize - PREFIX_LEN as isize;
    // RAW begins at wrapper column PREFIX_LEN + 1 (1-indexed) on line 1.
    let col_delta = hole_column as isize - (PREFIX_LEN as isize + 1);
    // `.max(0)` matters only for the diagnostic path: an expression span always
    // starts at or past the prefix, but a parse ERROR can point INTO the
    // synthetic prologue (offset < PREFIX_LEN), which would wrap to a huge
    // `usize` and produce a nonsense span rather than a clamped one.
    s.offset = (s.offset as isize + offset_delta).max(0) as usize;
    if s.line <= 1 {
        s.column = (s.column as isize + col_delta).max(1) as usize;
        s.line = hole_line;
    } else {
        s.line = hole_line + s.line - 1;
    }
}

pub fn shift_expr_spans(e: &mut Expr, hole_offset: usize, hole_line: usize, hole_column: usize) {
    visit_expr_spans_mut(e, &mut |s| {
        shift_interp_span(s, hole_offset, hole_line, hole_column)
    });
}

/// What the mutable walkers below call back with: every span, and every
/// expression, pattern and statement [`NodeId`]. A plain
/// `FnMut(&mut Span)` closure is a span-only visitor.
pub trait MutVisitor {
    fn span(&mut self, span: &mut Span);
    fn node_id(&mut self, _id: &mut NodeId) {}
    /// Every type expression, before its parts are walked.
    fn type_expr(&mut self, _t: &mut TypeExpr) {}
    /// Every expression, before anything in it is visited, so a visitor
    /// can rewrite the node and have the walk continue into the result.
    fn expr(&mut self, _e: &mut Expr) {}
    /// Every pattern, before its parts are walked.
    fn pattern(&mut self, _p: &mut Pattern) {}
    /// Every statement, before its parts are walked.
    fn stmt(&mut self, _s: &mut Stmt) {}
    /// Every block, before its statements are walked.
    fn block(&mut self, _b: &mut Block) {}
}

struct SpanOnly<F>(F);

impl<F: FnMut(&mut Span)> MutVisitor for SpanOnly<F> {
    fn span(&mut self, span: &mut Span) {
        (self.0)(span)
    }
}

pub fn visit_expr_spans_mut(e: &mut Expr, visit: &mut impl FnMut(&mut Span)) {
    walk_expr_mut(e, &mut SpanOnly(visit));
}

pub fn visit_item_spans_mut(item: &mut Item, visit: &mut impl FnMut(&mut Span)) {
    walk_item_mut(item, &mut SpanOnly(visit));
}

/// Visit every span and every expression, pattern and statement id in `item`.
pub fn walk_item_mut_with(item: &mut Item, visit: &mut impl MutVisitor) {
    walk_item_mut(item, visit);
}

/// [`walk_item_mut_with`] for one expression.
pub fn walk_expr_mut_with(e: &mut Expr, visit: &mut impl MutVisitor) {
    walk_expr_mut(e, visit);
}

/// [`walk_item_mut_with`] for one statement.
pub fn walk_stmt_mut_with(s: &mut Stmt, visit: &mut impl MutVisitor) {
    visit_stmt_spans_mut(s, visit);
}

/// [`walk_item_mut_with`] for one function or method.
pub fn walk_function_mut_with(f: &mut Function, visit: &mut impl MutVisitor) {
    visit_function_mut(f, visit);
}

/// [`walk_function_mut_with`] over shared references: no clone of the
/// function to scan it.
pub fn walk_function_ref_with(f: &Function, visit: &mut impl Visitor) {
    visit_function_ref(f, visit);
}

/// Every expression, pattern and statement id in `e`, in walk order (which
/// Every expression, pattern and statement id in `e`, in walk order (which
/// is source order).
pub fn expr_node_ids(e: &Expr) -> Vec<NodeId> {
    struct Ids(Vec<NodeId>);
    impl Visitor for Ids {
        fn span(&mut self, _: &Span) {}
        fn node_id(&mut self, id: &NodeId) {
            self.0.push(*id);
        }
    }
    let mut ids = Ids(Vec::new());
    walk_expr_ref(e, &mut ids);
    ids.0
}

/// Call `f` on every expression in `b`, outermost first.
pub fn for_each_expr_in_block(b: &Block, f: &mut impl FnMut(&Expr)) {
    struct Each<'f, F>(&'f mut F);
    impl<F: FnMut(&Expr)> Visitor for Each<'_, F> {
        fn span(&mut self, _: &Span) {}
        fn expr(&mut self, e: &Expr) {
            (self.0)(e)
        }
    }
    visit_block_spans_ref(b, &mut Each(f));
}

/// Call `f` on every statement in `b`, nested blocks' included, outermost
/// first.
pub fn for_each_stmt_in_block(b: &Block, f: &mut impl FnMut(&Stmt)) {
    struct Each<'f, F>(&'f mut F);
    impl<F: FnMut(&Stmt)> Visitor for Each<'_, F> {
        fn span(&mut self, _: &Span) {}
        fn stmt(&mut self, s: &Stmt) {
            (self.0)(s)
        }
    }
    visit_block_spans_ref(b, &mut Each(f));
}

/// Call `f` on every block nested in `b` (not `b` itself), outermost first.
pub fn for_each_block_in_block(b: &Block, f: &mut impl FnMut(&Block)) {
    struct Each<'f, F>(&'f mut F, usize);
    impl<F: FnMut(&Block)> Visitor for Each<'_, F> {
        fn span(&mut self, _: &Span) {}
        fn block(&mut self, b: &Block) {
            self.1 += 1;
            if self.1 > 1 {
                (self.0)(b)
            }
        }
    }
    visit_block_spans_ref(b, &mut Each(f, 0));
}

/// Call `f` on every statement in `e`, nested blocks' included, outermost
/// first.
pub fn for_each_stmt(e: &Expr, f: &mut impl FnMut(&Stmt)) {
    struct Each<'f, F>(&'f mut F);
    impl<F: FnMut(&Stmt)> Visitor for Each<'_, F> {
        fn span(&mut self, _: &Span) {}
        fn stmt(&mut self, s: &Stmt) {
            (self.0)(s)
        }
    }
    walk_expr_ref(e, &mut Each(f));
}

/// Call `f` on every expression in `e`, outermost first.
pub fn for_each_expr(e: &Expr, f: &mut impl FnMut(&Expr)) {
    struct Each<'f, F>(&'f mut F);
    impl<F: FnMut(&Expr)> Visitor for Each<'_, F> {
        fn span(&mut self, _: &Span) {}
        fn expr(&mut self, e: &Expr) {
            (self.0)(e)
        }
    }
    walk_expr_ref(e, &mut Each(f));
}

/// Call `f` on every type expression in `t`, outermost first.
pub fn for_each_type_expr(t: &TypeExpr, f: &mut impl FnMut(&TypeExpr)) {
    struct Each<'f, F>(&'f mut F);
    impl<F: FnMut(&TypeExpr)> Visitor for Each<'_, F> {
        fn span(&mut self, _: &Span) {}
        fn type_expr(&mut self, t: &TypeExpr) {
            (self.0)(t)
        }
    }
    visit_type_spans_ref(t, &mut Each(f));
}

/// The ids of the `self` expressions in `e`.
pub fn self_value_ids(e: &Expr) -> Vec<NodeId> {
    struct Ids(Vec<NodeId>);
    impl Visitor for Ids {
        fn span(&mut self, _: &Span) {}
        fn expr(&mut self, e: &Expr) {
            if matches!(e.kind, ExprKind::SelfValue) {
                self.0.push(e.id);
            }
        }
    }
    let mut ids = Ids(Vec::new());
    walk_expr_ref(e, &mut ids);
    ids.0
}

fn walk_expr_mut(e: &mut Expr, visit: &mut impl MutVisitor) {
    visit.expr(e);
    visit.span(&mut e.span);
    visit.node_id(&mut e.id);
    match &mut e.kind {
        ExprKind::Integer(_, _)
        | ExprKind::Float(_, _)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CStringLit { .. }
        | ExprKind::Bool(_)
        | ExprKind::Identifier(_)
        | ExprKind::Path { .. }
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::PipePlaceholder
        | ExprKind::Continue { .. }
        | ExprKind::Error => {}
        ExprKind::InterpolatedStringLit(parts) => {
            for p in parts {
                if let ParsedInterpolationPart::Expr(inner, _) = p {
                    walk_expr_mut(inner, visit);
                }
            }
        }
        ExprKind::Binary { left, right, .. } => {
            walk_expr_mut(left, visit);
            walk_expr_mut(right, visit);
        }
        ExprKind::Unary { operand, .. } => walk_expr_mut(operand, visit),
        ExprKind::Question(inner) => walk_expr_mut(inner, visit),
        ExprKind::OptionalChain { object, args, .. } => {
            walk_expr_mut(object, visit);
            if let Some(a) = args {
                for arg in a {
                    visit_call_arg_spans_mut(arg, visit);
                }
            }
        }
        ExprKind::NilCoalesce { left, right } => {
            walk_expr_mut(left, visit);
            walk_expr_mut(right, visit);
        }
        ExprKind::Call { callee, args } => {
            walk_expr_mut(callee, visit);
            for a in args {
                visit_call_arg_spans_mut(a, visit);
            }
        }
        ExprKind::MethodCall {
            object,
            args,
            args_close_span,
            ..
        } => {
            walk_expr_mut(object, visit);
            for a in args {
                visit_call_arg_spans_mut(a, visit);
            }
            // See `visit_expr` — this is the arm B-2026-10-03-47 was filed for.
            visit.span(args_close_span);
        }
        ExprKind::FieldAccess { object, .. } => walk_expr_mut(object, visit),
        ExprKind::TupleIndex { object, .. } => walk_expr_mut(object, visit),
        ExprKind::Index { object, index } => {
            walk_expr_mut(object, visit);
            walk_expr_mut(index, visit);
        }
        ExprKind::Block(b) | ExprKind::Comptime(b) => visit_block_spans_mut(b, visit),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            walk_expr_mut(condition, visit);
            visit_block_spans_mut(then_block, visit);
            if let Some(e) = else_branch {
                walk_expr_mut(e, visit);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_branch,
        } => {
            visit_pattern_spans_mut(pattern, visit);
            walk_expr_mut(value, visit);
            visit_block_spans_mut(then_block, visit);
            if let Some(e) = else_branch {
                walk_expr_mut(e, visit);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr_mut(scrutinee, visit);
            for arm in arms {
                visit_match_arm_spans_mut(arm, visit);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            walk_expr_mut(condition, visit);
            visit_block_spans_mut(body, visit);
        }
        ExprKind::WhileLet {
            pattern,
            value,
            body,
            ..
        } => {
            visit_pattern_spans_mut(pattern, visit);
            walk_expr_mut(value, visit);
            visit_block_spans_mut(body, visit);
        }
        ExprKind::For {
            pattern,
            iterable,
            body,
            par,
            ..
        } => {
            if let Some(n) = par.as_mut().and_then(|p| p.limit.as_mut()) {
                walk_expr_mut(n, visit);
            }
            visit_pattern_spans_mut(pattern, visit);
            walk_expr_mut(iterable, visit);
            visit_block_spans_mut(body, visit);
        }
        ExprKind::Loop { body, .. } => visit_block_spans_mut(body, visit),
        ExprKind::LabeledBlock {
            label_span, body, ..
        } => {
            visit.span(label_span);
            visit_block_spans_mut(body, visit);
        }
        ExprKind::Closure {
            params,
            prefix_span,
            body,
            ..
        } => {
            if let Some(ps) = prefix_span {
                visit.span(ps);
            }
            for cp in params {
                visit_closure_param_spans_mut(cp, visit);
            }
            walk_expr_mut(body, visit);
        }
        ExprKind::Return(opt) => {
            if let Some(inner) = opt {
                walk_expr_mut(inner, visit);
            }
        }
        ExprKind::Break { value, .. } => {
            if let Some(v) = value {
                walk_expr_mut(v, visit);
            }
        }
        ExprKind::Tuple(exprs) | ExprKind::ArrayLiteral(exprs) => {
            for x in exprs {
                walk_expr_mut(x, visit);
            }
        }
        ExprKind::PrefixCollectionLiteral { items, .. } => {
            for x in items {
                walk_expr_mut(x, visit);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            walk_expr_mut(value, visit);
            walk_expr_mut(count, visit);
        }
        ExprKind::MapLiteral { entries: pairs, .. } => {
            for (k, v) in pairs {
                walk_expr_mut(k, visit);
                walk_expr_mut(v, visit);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                visit_field_init_spans_mut(f, visit);
            }
            if let Some(sp) = spread {
                walk_expr_mut(sp, visit);
            }
        }
        ExprKind::Pipe { left, right } => {
            walk_expr_mut(left, visit);
            walk_expr_mut(right, visit);
        }
        ExprKind::Cast { expr, ty } => {
            walk_expr_mut(expr, visit);
            visit.span(&mut ty.span);
        }
        ExprKind::OffsetOf { ty, field_path: _ } => {
            visit.span(&mut ty.span);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                walk_expr_mut(s, visit);
            }
            if let Some(e) = end {
                walk_expr_mut(e, visit);
            }
        }
        ExprKind::Unsafe(b) | ExprKind::Try(b) | ExprKind::Seq(b) | ExprKind::Par(b) => {
            visit_block_spans_mut(b, visit);
        }
        ExprKind::Lock { mutex, body, .. } => {
            walk_expr_mut(mutex, visit);
            visit_block_spans_mut(body, visit);
        }
        ExprKind::Providers { bindings, body } => {
            for pb in bindings {
                visit.span(&mut pb.resource_span);
                walk_expr_mut(&mut pb.value, visit);
            }
            visit_block_spans_mut(body, visit);
        }
    }
}

fn visit_block_spans_mut(b: &mut Block, visit: &mut impl MutVisitor) {
    visit.block(b);
    visit.span(&mut b.span);
    for s in &mut b.stmts {
        visit_stmt_spans_mut(s, visit);
    }
    if let Some(fe) = &mut b.final_expr {
        walk_expr_mut(fe, visit);
    }
}

fn visit_stmt_spans_mut(s: &mut Stmt, visit: &mut impl MutVisitor) {
    visit.stmt(s);
    visit.span(&mut s.span);
    visit.node_id(&mut s.id);
    match &mut s.kind {
        StmtKind::Let {
            pattern, ty, value, ..
        } => {
            visit_pattern_spans_mut(pattern, visit);
            if let Some(t) = ty {
                visit.span(&mut t.span);
            }
            walk_expr_mut(value, visit);
        }
        StmtKind::LetUninit { name_span, ty, .. } => {
            visit.span(name_span);
            visit.span(&mut ty.span);
        }
        StmtKind::LetElse {
            pattern,
            ty,
            value,
            else_block,
            ..
        } => {
            visit_pattern_spans_mut(pattern, visit);
            if let Some(t) = ty {
                visit.span(&mut t.span);
            }
            walk_expr_mut(value, visit);
            visit_block_spans_mut(else_block, visit);
        }
        StmtKind::Defer { body } => visit_block_spans_mut(body, visit),
        StmtKind::ErrDefer { body, .. } => visit_block_spans_mut(body, visit),
        StmtKind::Assign { target, value } => {
            walk_expr_mut(target, visit);
            walk_expr_mut(value, visit);
        }
        StmtKind::MultiAssign { targets, values } => {
            for t in targets {
                walk_expr_mut(t, visit);
            }
            for v in values {
                walk_expr_mut(v, visit);
            }
        }
        StmtKind::CompoundAssign { target, value, .. } => {
            walk_expr_mut(target, visit);
            walk_expr_mut(value, visit);
        }
        StmtKind::Expr(e) => walk_expr_mut(e, visit),
    }
}

fn visit_call_arg_spans_mut(a: &mut CallArg, visit: &mut impl MutVisitor) {
    visit.span(&mut a.span);
    // See `visit_call_arg` — this is the arm B-2026-08-11-35 was filed for.
    if let Some(m) = &mut a.mut_marker_span {
        visit.span(m);
    }
    walk_expr_mut(&mut a.value, visit);
}

fn visit_match_arm_spans_mut(a: &mut MatchArm, visit: &mut impl MutVisitor) {
    visit.span(&mut a.span);
    visit_pattern_spans_mut(&mut a.pattern, visit);
    if let Some(g) = &mut a.guard {
        walk_expr_mut(g, visit);
    }
    walk_expr_mut(&mut a.body, visit);
}

fn visit_closure_param_spans_mut(cp: &mut ClosureParam, visit: &mut impl MutVisitor) {
    visit.span(&mut cp.span);
    visit_pattern_spans_mut(&mut cp.pattern, visit);
    if let Some(t) = &mut cp.ty {
        visit.span(&mut t.span);
    }
}

fn visit_field_init_spans_mut(f: &mut FieldInit, visit: &mut impl MutVisitor) {
    visit.span(&mut f.span);
    walk_expr_mut(&mut f.value, visit);
}

fn visit_pattern_spans_mut(p: &mut Pattern, visit: &mut impl MutVisitor) {
    visit.pattern(p);
    visit.span(&mut p.span);
    visit.node_id(&mut p.id);
    match &mut p.kind {
        PatternKind::Wildcard
        | PatternKind::Binding(_)
        | PatternKind::Literal(_)
        | PatternKind::RangePattern { .. } => {}
        PatternKind::AtBinding { pattern, .. } => visit_pattern_spans_mut(pattern, visit),
        PatternKind::Struct { fields, .. } => {
            for fp in fields {
                visit.span(&mut fp.span);
                if let Some(inner) = &mut fp.pattern {
                    visit_pattern_spans_mut(inner, visit);
                }
            }
        }
        PatternKind::TupleVariant { patterns, .. } | PatternKind::Tuple(patterns) => {
            for inner in patterns {
                visit_pattern_spans_mut(inner, visit);
            }
        }
        PatternKind::Or(alts) => {
            for inner in alts {
                visit_pattern_spans_mut(inner, visit);
            }
        }
        PatternKind::Slice {
            prefix,
            rest: _,
            suffix,
        } => {
            for inner in prefix.iter_mut().chain(suffix.iter_mut()) {
                visit_pattern_spans_mut(inner, visit);
            }
        }
    }
}

// ── Mutable item-level span walk (cross-module offset rebase) ──
//
// `visit_item_spans_mut` is the mutable twin of `visit_item_spans`
// above, extended to FULL coverage (the immutable walker stops at a
// type's outer span; this one recurses every type sub-span too). It
// exists so `module::build_program_tree_with` can rebase every module's
// file-local span offsets into a globally-unique range — distinct
// `.kara` files each restart their byte offsets at 0, so two modules
// can mint spans with identical `(offset, length)` SpanKeys, and the
// global `method_callee_types` side-table (and every other SpanKey-keyed
// table) then clobbers one module's entry with the other's
// (B-2026-06-19 #46). Adding a per-module base offset makes every
// SpanKey globally unique; `line`/`column` stay file-local (untouched),
// which is what diagnostics render.
//
// Completeness matters here in a way it does not for the immutable
// walker: a span this walk MISSES stays at its file-local offset and can
// still collide. Mirror `visit_item_spans` arm-for-arm and recurse types
// fully; reuse the existing `visit_*_spans_mut` expression/statement/
// pattern walkers (kept in lockstep with the AST by the f-string rebase).
fn walk_item_mut(item: &mut Item, visit: &mut impl MutVisitor) {
    match item {
        Item::Function(f) => {
            // A function's attributes are reported at (`#[test]` on a
            // `fn`, E_TEST_ATTR_INVALID_TARGET), so their spans move with
            // it when a test companion is merged past its sibling: the
            // error then names the test file (B-2026-11-24-14).
            for a in &mut f.attributes {
                visit.span(&mut a.span);
                for arg in &mut a.args {
                    visit.span(&mut arg.span);
                }
            }
            visit_function_mut(f, visit)
        }
        Item::StructDef(s) => {
            visit.span(&mut s.span);
            visit.span(&mut s.head);
            visit_generics_mut(
                s.generic_params.as_mut(),
                &mut [],
                s.where_clause.as_mut(),
                visit,
            );
            // See the read-only arm: these three feed the `sync struct`
            // migration's edits and must move with the rest.
            visit.span(&mut s.struct_keyword_span);
            if let Some(k) = &mut s.kind_keyword_span {
                visit.span(k);
            }
            for field in &mut s.fields {
                visit.span(&mut field.span);
                visit.span(&mut field.name_span);
                if let Some(m) = &mut field.mut_keyword_span {
                    visit.span(m);
                }
                visit_type_spans_mut(&mut field.ty, visit);
            }
            for inv in s.invariants.iter_mut().chain(s.impl_invariants.iter_mut()) {
                walk_expr_mut(inv, visit);
            }
        }
        Item::UnionDef(u) => {
            visit.span(&mut u.span);
            for field in &mut u.fields {
                visit.span(&mut field.span);
                visit_type_spans_mut(&mut field.ty, visit);
            }
        }
        Item::EnumDef(e) => {
            visit.span(&mut e.span);
            visit.span(&mut e.head);
            visit_generics_mut(
                e.generic_params.as_mut(),
                &mut [],
                e.where_clause.as_mut(),
                visit,
            );
            for v in &mut e.variants {
                visit.span(&mut v.span);
                match &mut v.kind {
                    crate::ast::VariantKind::Unit => {}
                    crate::ast::VariantKind::Tuple(tys) => {
                        for t in tys {
                            visit_type_spans_mut(t, visit);
                        }
                    }
                    crate::ast::VariantKind::Struct(fields) => {
                        for f in fields {
                            visit.span(&mut f.span);
                            visit_type_spans_mut(&mut f.ty, visit);
                        }
                    }
                }
            }
        }
        Item::TraitDef(t) => {
            visit.span(&mut t.span);
            visit_generics_mut(
                t.generic_params.as_mut(),
                &mut t.supertraits,
                t.where_clause.as_mut(),
                visit,
            );
            for ti in &mut t.items {
                match ti {
                    crate::ast::TraitItem::Method(m) => {
                        visit.span(&mut m.span);
                        visit_generics_mut(
                            m.generic_params.as_mut(),
                            &mut [],
                            m.where_clause.as_mut(),
                            visit,
                        );
                        // See the read-only arm.
                        if let Some(sp) = &mut m.self_span {
                            visit.span(sp);
                        }
                        for p in &mut m.params {
                            visit_param_mut(p, visit);
                        }
                        if let Some(rt) = &mut m.return_type {
                            visit_type_spans_mut(rt, visit);
                        }
                        for req in &mut m.requires {
                            walk_expr_mut(req, visit);
                        }
                        for ens in &mut m.ensures {
                            visit_ensures_mut(ens, visit);
                        }
                        if let Some(body) = &mut m.body {
                            visit_block_spans_mut(body, visit);
                        }
                    }
                    crate::ast::TraitItem::AssocType(a) => {
                        visit.span(&mut a.span);
                        visit_generics_mut(
                            a.generic_params.as_mut(),
                            &mut a.bounds,
                            a.where_clause.as_mut(),
                            visit,
                        );
                    }
                }
            }
        }
        Item::TraitAlias(a) => {
            visit.span(&mut a.span);
            visit_generics_mut(
                a.generic_params.as_mut(),
                &mut a.bounds,
                a.where_clause.as_mut(),
                visit,
            );
        }
        Item::MarkerTrait(m) => {
            visit.span(&mut m.span);
            visit_generics_mut(
                m.generic_params.as_mut(),
                &mut m.supertraits,
                m.where_clause.as_mut(),
                visit,
            );
        }
        Item::ImplBlock(b) => visit_impl_block_mut(b, visit),
        Item::EffectResource(r) => {
            visit.span(&mut r.span);
            if let Some(k) = &mut r.key_param {
                visit.span(&mut k.span);
                visit.span(&mut k.name_span);
                visit_type_spans_mut(&mut k.ty, visit);
            }
            for bound in r.provider_bounds.iter_mut() {
                visit.span(&mut bound.name_span);
                if let Some(args) = &mut bound.args {
                    for a in args.iter_mut() {
                        visit_generic_arg_mut(a, visit);
                    }
                }
            }
            if let Some(d) = &mut r.default {
                walk_expr_mut(d, visit);
            }
        }
        Item::EffectGroup(g) => visit.span(&mut g.span),
        Item::EffectVerbDecl(v) => visit.span(&mut v.span),
        Item::LayoutDef(l) => visit.span(&mut l.span),
        Item::Import(i) => {
            visit.span(&mut i.span);
            for sp in &mut i.path_spans {
                visit.span(sp);
            }
            for ii in &mut i.items {
                visit.span(&mut ii.span);
            }
        }
        Item::ConstDecl(c) => {
            visit.span(&mut c.span);
            visit_type_spans_mut(&mut c.ty, visit);
            walk_expr_mut(&mut c.value, visit);
        }
        Item::ModuleBinding(b) => {
            visit.span(&mut b.span);
            visit.span(&mut b.name_span);
            if let Some(ty) = &mut b.ty {
                visit_type_spans_mut(ty, visit);
            }
            walk_expr_mut(&mut b.value, visit);
        }
        Item::TestCase(t) => {
            visit.span(&mut t.span);
            visit.span(&mut t.name_span);
            // A case's `#[test(requires: [R])]` is checked, and reported at
            // `R` (B-2026-11-16-284): its spans move with the case when a
            // test companion is merged past its sibling.
            for a in &mut t.attributes {
                visit.span(&mut a.span);
                for arg in &mut a.args {
                    visit.span(&mut arg.span);
                    if let Some(v) = &mut arg.value {
                        walk_expr_mut(v, visit);
                    }
                }
            }
            visit_block_spans_mut(&mut t.body, visit);
        }
        Item::AliasDecl(a) => visit.span(&mut a.span),
        Item::IndependentDecl(i) => visit.span(&mut i.span),
        Item::ExternFunction(e) => {
            visit.span(&mut e.span);
            for p in &mut e.params {
                visit_param_mut(p, visit);
            }
            if let Some(rt) = &mut e.return_type {
                visit_type_spans_mut(rt, visit);
            }
        }
        Item::ExternBlock(b) => {
            visit.span(&mut b.span);
            for it in &mut b.items {
                match it {
                    ExternItem::Function(e) => {
                        visit.span(&mut e.span);
                        for p in &mut e.params {
                            visit_param_mut(p, visit);
                        }
                        if let Some(rt) = &mut e.return_type {
                            visit_type_spans_mut(rt, visit);
                        }
                    }
                    ExternItem::OpaqueType(o) => {
                        visit.span(&mut o.span);
                    }
                }
            }
        }
        Item::TypeAlias(a) => {
            visit.span(&mut a.span);
            visit_generics_mut(a.generic_params.as_mut(), &mut [], None, visit);
            visit_type_spans_mut(&mut a.ty, visit);
            if let Some(r) = &mut a.refinement {
                walk_expr_mut(r, visit);
            }
        }
        Item::DistinctType(d) => {
            visit.span(&mut d.span);
            visit_generics_mut(d.generic_params.as_mut(), &mut [], None, visit);
            visit_type_spans_mut(&mut d.base_type, visit);
            if let Some(r) = &mut d.refinement {
                walk_expr_mut(r, visit);
            }
        }
    }
}

fn visit_function_mut(f: &mut Function, visit: &mut impl MutVisitor) {
    visit.span(&mut f.span);
    visit_generics_mut(
        f.generic_params.as_mut(),
        &mut [],
        f.where_clause.as_mut(),
        visit,
    );
    for p in &mut f.params {
        visit_param_mut(p, visit);
    }
    if let Some(rt) = &mut f.return_type {
        visit_type_spans_mut(rt, visit);
    }
    for req in &mut f.requires {
        walk_expr_mut(req, visit);
    }
    for ens in &mut f.ensures {
        visit_ensures_mut(ens, visit);
    }
    visit_block_spans_mut(&mut f.body, visit);
}

fn visit_impl_block_mut(b: &mut ImplBlock, visit: &mut impl MutVisitor) {
    visit.span(&mut b.span);
    visit_generics_mut(
        b.generic_params.as_mut(),
        &mut [],
        b.where_clause.as_mut(),
        visit,
    );
    visit_type_spans_mut(&mut b.target_type, visit);
    for ii in &mut b.items {
        match ii {
            ImplItem::Method(m) => visit_function_mut(m, visit),
            ImplItem::AssocType(a) => {
                visit.span(&mut a.span);
                visit_generics_mut(
                    a.generic_params.as_mut(),
                    &mut [],
                    a.where_clause.as_mut(),
                    visit,
                );
                visit_type_spans_mut(&mut a.ty, visit);
            }
        }
    }
}

fn visit_param_mut(p: &mut Param, visit: &mut impl MutVisitor) {
    visit.span(&mut p.span);
    visit_pattern_spans_mut(&mut p.pattern, visit);
    visit_type_spans_mut(&mut p.ty, visit);
    if let Some(d) = &mut p.default_value {
        walk_expr_mut(d, visit);
    }
}

fn visit_ensures_mut(e: &mut EnsuresClause, visit: &mut impl MutVisitor) {
    visit.span(&mut e.span);
    walk_expr_mut(&mut e.body, visit);
}

/// Recurse every `Span` reachable from a type expression. Unlike the
/// immutable `visit_type` (outer span only), this descends every nested
/// type, the embedded const exprs (`Array` size, `GenericArg::Const`,
/// shape dims), and path/generic-arg spans — so a rebase leaves no
/// file-local offset behind to collide.
fn visit_type_spans_mut(t: &mut TypeExpr, visit: &mut impl MutVisitor) {
    visit.type_expr(t);
    visit.span(&mut t.span);
    match &mut t.kind {
        crate::ast::TypeKind::Path(p) => visit_path_expr_mut(p, visit),
        crate::ast::TypeKind::Tuple(tys) => {
            for inner in tys {
                visit_type_spans_mut(inner, visit);
            }
        }
        crate::ast::TypeKind::Array { element, size } => {
            visit_type_spans_mut(element, visit);
            walk_expr_mut(size, visit);
        }
        crate::ast::TypeKind::Pointer { inner, .. }
        | crate::ast::TypeKind::Ref(inner)
        | crate::ast::TypeKind::MutRef(inner)
        | crate::ast::TypeKind::MutSlice(inner)
        | crate::ast::TypeKind::Weak(inner)
        | crate::ast::TypeKind::Frozen(inner) => visit_type_spans_mut(inner, visit),
        crate::ast::TypeKind::FnType {
            params,
            return_type,
            ..
        } => {
            for p in params {
                visit_type_spans_mut(p, visit);
            }
            if let Some(rt) = return_type {
                visit_type_spans_mut(rt, visit);
            }
        }
        crate::ast::TypeKind::ImplTrait {
            trait_path,
            args,
            assoc_bindings,
            span,
            ..
        }
        | crate::ast::TypeKind::Dyn {
            trait_path,
            args,
            assoc_bindings,
            span,
            ..
        } => {
            visit.span(span);
            visit_path_expr_mut(trait_path, visit);
            for a in args {
                visit_generic_arg_mut(a, visit);
            }
            for b in assoc_bindings {
                visit.span(&mut b.span);
                visit_type_spans_mut(&mut b.ty, visit);
            }
        }
        crate::ast::TypeKind::Unit | crate::ast::TypeKind::Error => {}
    }
}

fn visit_path_expr_mut(p: &mut crate::ast::PathExpr, visit: &mut impl MutVisitor) {
    visit.span(&mut p.span);
    if let Some(args) = &mut p.generic_args {
        for a in args {
            visit_generic_arg_mut(a, visit);
        }
    }
}

fn visit_generic_arg_mut(a: &mut crate::ast::GenericArg, visit: &mut impl MutVisitor) {
    match a {
        crate::ast::GenericArg::Type(t) => visit_type_spans_mut(t, visit),
        crate::ast::GenericArg::Const(e) => walk_expr_mut(e, visit),
        crate::ast::GenericArg::Shape(s) => {
            visit.span(&mut s.span);
            for d in &mut s.dims {
                match d {
                    crate::ast::ShapeDim::Const(e) => walk_expr_mut(e, visit),
                    crate::ast::ShapeDim::Dynamic { span } => visit.span(span),
                    crate::ast::ShapeDim::Splice { span, .. } => visit.span(span),
                }
            }
        }
    }
}

// ── Generics, bounds, where-clauses — mut half (B-2026-08-12-30) ─
//
// Mirrors the read-only helpers above arm for arm. The two halves have to stay
// in step: the read-only walk decides which spans get a module attributed to
// them, and the mut walk decides which get REBASED. A span in one and not the
// other is worse than a span in neither.

fn visit_trait_bound_mut(b: &mut crate::ast::TraitBound, visit: &mut impl MutVisitor) {
    visit.span(&mut b.span);
    if let Some(args) = &mut b.generic_args {
        for a in args {
            visit_generic_arg_mut(a, visit);
        }
    }
    if let Some(sig) = &mut b.fn_sig {
        visit_type_spans_mut(sig, visit);
    }
}

fn visit_generic_params_mut(g: &mut crate::ast::GenericParams, visit: &mut impl MutVisitor) {
    visit.span(&mut g.span);
    for p in &mut g.params {
        visit.span(&mut p.span);
        if let Some(v) = &mut p.variance_span {
            visit.span(v);
        }
        if let Some(ct) = &mut p.const_type {
            visit_type_spans_mut(ct, visit);
        }
        for b in &mut p.bounds {
            visit_trait_bound_mut(b, visit);
        }
    }
    for ep in &mut g.effect_params {
        visit.span(&mut ep.span);
        for b in &mut ep.bounds {
            visit_trait_bound_mut(b, visit);
        }
    }
}

fn visit_where_clause_mut(w: &mut crate::ast::WhereClause, visit: &mut impl MutVisitor) {
    visit.span(&mut w.span);
    for c in &mut w.constraints {
        match c {
            crate::ast::WhereConstraint::TypeBound { bounds, span, .. } => {
                visit.span(span);
                for b in bounds {
                    visit_trait_bound_mut(b, visit);
                }
            }
            crate::ast::WhereConstraint::AssocTypeEq { ty, span, .. } => {
                visit.span(span);
                visit_type_spans_mut(ty, visit);
            }
            crate::ast::WhereConstraint::ProjectionBound {
                projection,
                bounds,
                span,
            } => {
                visit.span(span);
                visit_type_spans_mut(projection, visit);
                for b in bounds {
                    visit_trait_bound_mut(b, visit);
                }
            }
            crate::ast::WhereConstraint::ConstPredicate { expr, span } => {
                visit.span(span);
                walk_expr_mut(expr, visit);
            }
        }
    }
}

/// Mut sibling of [`visit_generics`].
fn visit_generics_mut(
    generic_params: Option<&mut crate::ast::GenericParams>,
    bounds: &mut [crate::ast::TraitBound],
    where_clause: Option<&mut crate::ast::WhereClause>,
    visit: &mut impl MutVisitor,
) {
    if let Some(g) = generic_params {
        visit_generic_params_mut(g, visit);
    }
    for b in bounds {
        visit_trait_bound_mut(b, visit);
    }
    if let Some(w) = where_clause {
        visit_where_clause_mut(w, visit);
    }
}

// ── Immutable walkers ────────────────────────────────────────────
//
// The same walk as the mutable one above, over shared references.
// The `for_each_*` helpers used to clone the whole block/expression
// to reuse the mutable walkers, which made every read-only scan
// pay a deep copy of the body it scanned (162ms of the effects
// phase at gen13 closures N=3200, B-2026-12-04-75). Keep the two
// walks in step: a new AST node goes in both.

/// What the immutable walkers call back with: every span, and every
/// expression, pattern and statement [`NodeId`].
pub trait Visitor {
    fn span(&mut self, span: &Span);
    fn node_id(&mut self, _id: &NodeId) {}
    /// Every type expression, before its parts are walked.
    fn type_expr(&mut self, _t: &TypeExpr) {}
    /// Every expression, before anything in it is visited.
    fn expr(&mut self, _e: &Expr) {}
    /// Every pattern, before its parts are walked.
    fn pattern(&mut self, _p: &Pattern) {}
    /// Every statement, before its parts are walked.
    fn stmt(&mut self, _s: &Stmt) {}
    /// Every block, before its statements are walked.
    fn block(&mut self, _b: &Block) {}
}

fn walk_expr_ref(e: &Expr, visit: &mut impl Visitor) {
    visit.expr(e);
    visit.span(&e.span);
    visit.node_id(&e.id);
    match &e.kind {
        ExprKind::Integer(_, _)
        | ExprKind::Float(_, _)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CStringLit { .. }
        | ExprKind::Bool(_)
        | ExprKind::Identifier(_)
        | ExprKind::Path { .. }
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::PipePlaceholder
        | ExprKind::Continue { .. }
        | ExprKind::Error => {}
        ExprKind::InterpolatedStringLit(parts) => {
            for p in parts {
                if let ParsedInterpolationPart::Expr(inner, _) = p {
                    walk_expr_ref(inner, visit);
                }
            }
        }
        ExprKind::Binary { left, right, .. } => {
            walk_expr_ref(left, visit);
            walk_expr_ref(right, visit);
        }
        ExprKind::Unary { operand, .. } => walk_expr_ref(operand, visit),
        ExprKind::Question(inner) => walk_expr_ref(inner, visit),
        ExprKind::OptionalChain { object, args, .. } => {
            walk_expr_ref(object, visit);
            if let Some(a) = args {
                for arg in a {
                    visit_call_arg_spans_ref(arg, visit);
                }
            }
        }
        ExprKind::NilCoalesce { left, right } => {
            walk_expr_ref(left, visit);
            walk_expr_ref(right, visit);
        }
        ExprKind::Call { callee, args } => {
            walk_expr_ref(callee, visit);
            for a in args {
                visit_call_arg_spans_ref(a, visit);
            }
        }
        ExprKind::MethodCall {
            object,
            args,
            args_close_span,
            ..
        } => {
            walk_expr_ref(object, visit);
            for a in args {
                visit_call_arg_spans_ref(a, visit);
            }
            // See `visit_expr` — this is the arm B-2026-10-03-47 was filed for.
            visit.span(args_close_span);
        }
        ExprKind::FieldAccess { object, .. } => walk_expr_ref(object, visit),
        ExprKind::TupleIndex { object, .. } => walk_expr_ref(object, visit),
        ExprKind::Index { object, index } => {
            walk_expr_ref(object, visit);
            walk_expr_ref(index, visit);
        }
        ExprKind::Block(b) | ExprKind::Comptime(b) => visit_block_spans_ref(b, visit),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            walk_expr_ref(condition, visit);
            visit_block_spans_ref(then_block, visit);
            if let Some(e) = else_branch {
                walk_expr_ref(e, visit);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_branch,
        } => {
            visit_pattern_spans_ref(pattern, visit);
            walk_expr_ref(value, visit);
            visit_block_spans_ref(then_block, visit);
            if let Some(e) = else_branch {
                walk_expr_ref(e, visit);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr_ref(scrutinee, visit);
            for arm in arms {
                visit_match_arm_spans_ref(arm, visit);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            walk_expr_ref(condition, visit);
            visit_block_spans_ref(body, visit);
        }
        ExprKind::WhileLet {
            pattern,
            value,
            body,
            ..
        } => {
            visit_pattern_spans_ref(pattern, visit);
            walk_expr_ref(value, visit);
            visit_block_spans_ref(body, visit);
        }
        ExprKind::For {
            pattern,
            iterable,
            body,
            par,
            ..
        } => {
            if let Some(n) = par.as_ref().and_then(|p| p.limit.as_ref()) {
                walk_expr_ref(n, visit);
            }
            visit_pattern_spans_ref(pattern, visit);
            walk_expr_ref(iterable, visit);
            visit_block_spans_ref(body, visit);
        }
        ExprKind::Loop { body, .. } => visit_block_spans_ref(body, visit),
        ExprKind::LabeledBlock {
            label_span, body, ..
        } => {
            visit.span(label_span);
            visit_block_spans_ref(body, visit);
        }
        ExprKind::Closure {
            params,
            prefix_span,
            body,
            ..
        } => {
            if let Some(ps) = prefix_span {
                visit.span(ps);
            }
            for cp in params {
                visit_closure_param_spans_ref(cp, visit);
            }
            walk_expr_ref(body, visit);
        }
        ExprKind::Return(opt) => {
            if let Some(inner) = opt {
                walk_expr_ref(inner, visit);
            }
        }
        ExprKind::Break { value, .. } => {
            if let Some(v) = value {
                walk_expr_ref(v, visit);
            }
        }
        ExprKind::Tuple(exprs) | ExprKind::ArrayLiteral(exprs) => {
            for x in exprs {
                walk_expr_ref(x, visit);
            }
        }
        ExprKind::PrefixCollectionLiteral { items, .. } => {
            for x in items {
                walk_expr_ref(x, visit);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            walk_expr_ref(value, visit);
            walk_expr_ref(count, visit);
        }
        ExprKind::MapLiteral { entries: pairs, .. } => {
            for (k, v) in pairs {
                walk_expr_ref(k, visit);
                walk_expr_ref(v, visit);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                visit_field_init_spans_ref(f, visit);
            }
            if let Some(sp) = spread {
                walk_expr_ref(sp, visit);
            }
        }
        ExprKind::Pipe { left, right } => {
            walk_expr_ref(left, visit);
            walk_expr_ref(right, visit);
        }
        ExprKind::Cast { expr, ty } => {
            walk_expr_ref(expr, visit);
            visit.span(&ty.span);
        }
        ExprKind::OffsetOf { ty, field_path: _ } => {
            visit.span(&ty.span);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                walk_expr_ref(s, visit);
            }
            if let Some(e) = end {
                walk_expr_ref(e, visit);
            }
        }
        ExprKind::Unsafe(b) | ExprKind::Try(b) | ExprKind::Seq(b) | ExprKind::Par(b) => {
            visit_block_spans_ref(b, visit);
        }
        ExprKind::Lock { mutex, body, .. } => {
            walk_expr_ref(mutex, visit);
            visit_block_spans_ref(body, visit);
        }
        ExprKind::Providers { bindings, body } => {
            for pb in bindings {
                visit.span(&pb.resource_span);
                walk_expr_ref(&pb.value, visit);
            }
            visit_block_spans_ref(body, visit);
        }
    }
}

fn visit_block_spans_ref(b: &Block, visit: &mut impl Visitor) {
    visit.block(b);
    visit.span(&b.span);
    for s in &b.stmts {
        visit_stmt_spans_ref(s, visit);
    }
    if let Some(fe) = &b.final_expr {
        walk_expr_ref(fe, visit);
    }
}

fn visit_stmt_spans_ref(s: &Stmt, visit: &mut impl Visitor) {
    visit.stmt(s);
    visit.span(&s.span);
    visit.node_id(&s.id);
    match &s.kind {
        StmtKind::Let {
            pattern, ty, value, ..
        } => {
            visit_pattern_spans_ref(pattern, visit);
            if let Some(t) = ty {
                visit.span(&t.span);
            }
            walk_expr_ref(value, visit);
        }
        StmtKind::LetUninit { name_span, ty, .. } => {
            visit.span(name_span);
            visit.span(&ty.span);
        }
        StmtKind::LetElse {
            pattern,
            ty,
            value,
            else_block,
            ..
        } => {
            visit_pattern_spans_ref(pattern, visit);
            if let Some(t) = ty {
                visit.span(&t.span);
            }
            walk_expr_ref(value, visit);
            visit_block_spans_ref(else_block, visit);
        }
        StmtKind::Defer { body } => visit_block_spans_ref(body, visit),
        StmtKind::ErrDefer { body, .. } => visit_block_spans_ref(body, visit),
        StmtKind::Assign { target, value } => {
            walk_expr_ref(target, visit);
            walk_expr_ref(value, visit);
        }
        StmtKind::MultiAssign { targets, values } => {
            for t in targets {
                walk_expr_ref(t, visit);
            }
            for v in values {
                walk_expr_ref(v, visit);
            }
        }
        StmtKind::CompoundAssign { target, value, .. } => {
            walk_expr_ref(target, visit);
            walk_expr_ref(value, visit);
        }
        StmtKind::Expr(e) => walk_expr_ref(e, visit),
    }
}

fn visit_call_arg_spans_ref(a: &CallArg, visit: &mut impl Visitor) {
    visit.span(&a.span);
    // See `visit_call_arg` — this is the arm B-2026-08-11-35 was filed for.
    if let Some(m) = &a.mut_marker_span {
        visit.span(m);
    }
    walk_expr_ref(&a.value, visit);
}

fn visit_match_arm_spans_ref(a: &MatchArm, visit: &mut impl Visitor) {
    visit.span(&a.span);
    visit_pattern_spans_ref(&a.pattern, visit);
    if let Some(g) = &a.guard {
        walk_expr_ref(g, visit);
    }
    walk_expr_ref(&a.body, visit);
}

fn visit_closure_param_spans_ref(cp: &ClosureParam, visit: &mut impl Visitor) {
    visit.span(&cp.span);
    visit_pattern_spans_ref(&cp.pattern, visit);
    if let Some(t) = &cp.ty {
        visit.span(&t.span);
    }
}

fn visit_field_init_spans_ref(f: &FieldInit, visit: &mut impl Visitor) {
    visit.span(&f.span);
    walk_expr_ref(&f.value, visit);
}

fn visit_pattern_spans_ref(p: &Pattern, visit: &mut impl Visitor) {
    visit.pattern(p);
    visit.span(&p.span);
    visit.node_id(&p.id);
    match &p.kind {
        PatternKind::Wildcard
        | PatternKind::Binding(_)
        | PatternKind::Literal(_)
        | PatternKind::RangePattern { .. } => {}
        PatternKind::AtBinding { pattern, .. } => visit_pattern_spans_ref(pattern, visit),
        PatternKind::Struct { fields, .. } => {
            for fp in fields {
                visit.span(&fp.span);
                if let Some(inner) = &fp.pattern {
                    visit_pattern_spans_ref(inner, visit);
                }
            }
        }
        PatternKind::TupleVariant { patterns, .. } | PatternKind::Tuple(patterns) => {
            for inner in patterns {
                visit_pattern_spans_ref(inner, visit);
            }
        }
        PatternKind::Or(alts) => {
            for inner in alts {
                visit_pattern_spans_ref(inner, visit);
            }
        }
        PatternKind::Slice {
            prefix,
            rest: _,
            suffix,
        } => {
            for inner in prefix.iter().chain(suffix.iter()) {
                visit_pattern_spans_ref(inner, visit);
            }
        }
    }
}

// ── Mutable item-level span walk (cross-module offset rebase) ──
//
// `visit_item_spans` is the mutable twin of `visit_item_spans`
// above, extended to FULL coverage (the immutable walker stops at a
// type's outer span; this one recurses every type sub-span too). It
// exists so `module::build_program_tree_with` can rebase every module's
// file-local span offsets into a globally-unique range — distinct
// `.kara` files each restart their byte offsets at 0, so two modules
// can mint spans with identical `(offset, length)` SpanKeys, and the
// global `method_callee_types` side-table (and every other SpanKey-keyed
// table) then clobbers one module's entry with the other's
// (B-2026-06-19 #46). Adding a per-module base offset makes every
// SpanKey globally unique; `line`/`column` stay file-local (untouched),
// which is what diagnostics render.
//
// Completeness matters here in a way it does not for the immutable
// walker: a span this walk MISSES stays at its file-local offset and can
// still collide. Mirror `visit_item_spans` arm-for-arm and recurse types
// fully; reuse the existing `visit_*_spans` expression/statement/
// pattern walkers (kept in lockstep with the AST by the f-string rebase).
fn walk_item_ref(item: &Item, visit: &mut impl Visitor) {
    match item {
        Item::Function(f) => {
            // A function's attributes are reported at (`#[test]` on a
            // `fn`, E_TEST_ATTR_INVALID_TARGET), so their spans move with
            // it when a test companion is merged past its sibling: the
            // error then names the test file (B-2026-11-24-14).
            for a in &f.attributes {
                visit.span(&a.span);
                for arg in &a.args {
                    visit.span(&arg.span);
                }
            }
            visit_function_ref(f, visit)
        }
        Item::StructDef(s) => {
            visit.span(&s.span);
            visit.span(&s.head);
            visit_generics_ref(
                s.generic_params.as_ref(),
                &[],
                s.where_clause.as_ref(),
                visit,
            );
            // See the read-only arm: these three feed the `sync struct`
            // migration's edits and must move with the rest.
            visit.span(&s.struct_keyword_span);
            if let Some(k) = &s.kind_keyword_span {
                visit.span(k);
            }
            for field in &s.fields {
                visit.span(&field.span);
                visit.span(&field.name_span);
                if let Some(m) = &field.mut_keyword_span {
                    visit.span(m);
                }
                visit_type_spans_ref(&field.ty, visit);
            }
            for inv in s.invariants.iter().chain(s.impl_invariants.iter()) {
                walk_expr_ref(inv, visit);
            }
        }
        Item::UnionDef(u) => {
            visit.span(&u.span);
            for field in &u.fields {
                visit.span(&field.span);
                visit_type_spans_ref(&field.ty, visit);
            }
        }
        Item::EnumDef(e) => {
            visit.span(&e.span);
            visit.span(&e.head);
            visit_generics_ref(
                e.generic_params.as_ref(),
                &[],
                e.where_clause.as_ref(),
                visit,
            );
            for v in &e.variants {
                visit.span(&v.span);
                match &v.kind {
                    crate::ast::VariantKind::Unit => {}
                    crate::ast::VariantKind::Tuple(tys) => {
                        for t in tys {
                            visit_type_spans_ref(t, visit);
                        }
                    }
                    crate::ast::VariantKind::Struct(fields) => {
                        for f in fields {
                            visit.span(&f.span);
                            visit_type_spans_ref(&f.ty, visit);
                        }
                    }
                }
            }
        }
        Item::TraitDef(t) => {
            visit.span(&t.span);
            visit_generics_ref(
                t.generic_params.as_ref(),
                &t.supertraits,
                t.where_clause.as_ref(),
                visit,
            );
            for ti in &t.items {
                match ti {
                    crate::ast::TraitItem::Method(m) => {
                        visit.span(&m.span);
                        visit_generics_ref(
                            m.generic_params.as_ref(),
                            &[],
                            m.where_clause.as_ref(),
                            visit,
                        );
                        // See the read-only arm.
                        if let Some(sp) = &m.self_span {
                            visit.span(sp);
                        }
                        for p in &m.params {
                            visit_param_ref(p, visit);
                        }
                        if let Some(rt) = &m.return_type {
                            visit_type_spans_ref(rt, visit);
                        }
                        for req in &m.requires {
                            walk_expr_ref(req, visit);
                        }
                        for ens in &m.ensures {
                            visit_ensures_ref(ens, visit);
                        }
                        if let Some(body) = &m.body {
                            visit_block_spans_ref(body, visit);
                        }
                    }
                    crate::ast::TraitItem::AssocType(a) => {
                        visit.span(&a.span);
                        visit_generics_ref(
                            a.generic_params.as_ref(),
                            &a.bounds,
                            a.where_clause.as_ref(),
                            visit,
                        );
                    }
                }
            }
        }
        Item::TraitAlias(a) => {
            visit.span(&a.span);
            visit_generics_ref(
                a.generic_params.as_ref(),
                &a.bounds,
                a.where_clause.as_ref(),
                visit,
            );
        }
        Item::MarkerTrait(m) => {
            visit.span(&m.span);
            visit_generics_ref(
                m.generic_params.as_ref(),
                &m.supertraits,
                m.where_clause.as_ref(),
                visit,
            );
        }
        Item::ImplBlock(b) => visit_impl_block_ref(b, visit),
        Item::EffectResource(r) => {
            visit.span(&r.span);
            if let Some(k) = &r.key_param {
                visit.span(&k.span);
                visit.span(&k.name_span);
                visit_type_spans_ref(&k.ty, visit);
            }
            for bound in r.provider_bounds.iter() {
                visit.span(&bound.name_span);
                if let Some(args) = &bound.args {
                    for a in args.iter() {
                        visit_generic_arg_ref(a, visit);
                    }
                }
            }
            if let Some(d) = &r.default {
                walk_expr_ref(d, visit);
            }
        }
        Item::EffectGroup(g) => visit.span(&g.span),
        Item::EffectVerbDecl(v) => visit.span(&v.span),
        Item::LayoutDef(l) => visit.span(&l.span),
        Item::Import(i) => {
            visit.span(&i.span);
            for sp in &i.path_spans {
                visit.span(sp);
            }
            for ii in &i.items {
                visit.span(&ii.span);
            }
        }
        Item::ConstDecl(c) => {
            visit.span(&c.span);
            visit_type_spans_ref(&c.ty, visit);
            walk_expr_ref(&c.value, visit);
        }
        Item::ModuleBinding(b) => {
            visit.span(&b.span);
            visit.span(&b.name_span);
            if let Some(ty) = &b.ty {
                visit_type_spans_ref(ty, visit);
            }
            walk_expr_ref(&b.value, visit);
        }
        Item::TestCase(t) => {
            visit.span(&t.span);
            visit.span(&t.name_span);
            // A case's `#[test(requires: [R])]` is checked, and reported at
            // `R` (B-2026-11-16-284): its spans move with the case when a
            // test companion is merged past its sibling.
            for a in &t.attributes {
                visit.span(&a.span);
                for arg in &a.args {
                    visit.span(&arg.span);
                    if let Some(v) = &arg.value {
                        walk_expr_ref(v, visit);
                    }
                }
            }
            visit_block_spans_ref(&t.body, visit);
        }
        Item::AliasDecl(a) => visit.span(&a.span),
        Item::IndependentDecl(i) => visit.span(&i.span),
        Item::ExternFunction(e) => {
            visit.span(&e.span);
            for p in &e.params {
                visit_param_ref(p, visit);
            }
            if let Some(rt) = &e.return_type {
                visit_type_spans_ref(rt, visit);
            }
        }
        Item::ExternBlock(b) => {
            visit.span(&b.span);
            for it in &b.items {
                match it {
                    ExternItem::Function(e) => {
                        visit.span(&e.span);
                        for p in &e.params {
                            visit_param_ref(p, visit);
                        }
                        if let Some(rt) = &e.return_type {
                            visit_type_spans_ref(rt, visit);
                        }
                    }
                    ExternItem::OpaqueType(o) => {
                        visit.span(&o.span);
                    }
                }
            }
        }
        Item::TypeAlias(a) => {
            visit.span(&a.span);
            visit_generics_ref(a.generic_params.as_ref(), &[], None, visit);
            visit_type_spans_ref(&a.ty, visit);
            if let Some(r) = &a.refinement {
                walk_expr_ref(r, visit);
            }
        }
        Item::DistinctType(d) => {
            visit.span(&d.span);
            visit_generics_ref(d.generic_params.as_ref(), &[], None, visit);
            visit_type_spans_ref(&d.base_type, visit);
            if let Some(r) = &d.refinement {
                walk_expr_ref(r, visit);
            }
        }
    }
}

fn visit_function_ref(f: &Function, visit: &mut impl Visitor) {
    visit.span(&f.span);
    visit_generics_ref(
        f.generic_params.as_ref(),
        &[],
        f.where_clause.as_ref(),
        visit,
    );
    for p in &f.params {
        visit_param_ref(p, visit);
    }
    if let Some(rt) = &f.return_type {
        visit_type_spans_ref(rt, visit);
    }
    for req in &f.requires {
        walk_expr_ref(req, visit);
    }
    for ens in &f.ensures {
        visit_ensures_ref(ens, visit);
    }
    visit_block_spans_ref(&f.body, visit);
}

fn visit_impl_block_ref(b: &ImplBlock, visit: &mut impl Visitor) {
    visit.span(&b.span);
    visit_generics_ref(
        b.generic_params.as_ref(),
        &[],
        b.where_clause.as_ref(),
        visit,
    );
    visit_type_spans_ref(&b.target_type, visit);
    for ii in &b.items {
        match ii {
            ImplItem::Method(m) => visit_function_ref(m, visit),
            ImplItem::AssocType(a) => {
                visit.span(&a.span);
                visit_generics_ref(
                    a.generic_params.as_ref(),
                    &[],
                    a.where_clause.as_ref(),
                    visit,
                );
                visit_type_spans_ref(&a.ty, visit);
            }
        }
    }
}

fn visit_param_ref(p: &Param, visit: &mut impl Visitor) {
    visit.span(&p.span);
    visit_pattern_spans_ref(&p.pattern, visit);
    visit_type_spans_ref(&p.ty, visit);
    if let Some(d) = &p.default_value {
        walk_expr_ref(d, visit);
    }
}

fn visit_ensures_ref(e: &EnsuresClause, visit: &mut impl Visitor) {
    visit.span(&e.span);
    walk_expr_ref(&e.body, visit);
}

/// Recurse every `Span` reachable from a type expression. Unlike the
/// immutable `visit_type` (outer span only), this descends every nested
/// type, the embedded const exprs (`Array` size, `GenericArg::Const`,
/// shape dims), and path/generic-arg spans — so a rebase leaves no
/// file-local offset behind to collide.
fn visit_type_spans_ref(t: &TypeExpr, visit: &mut impl Visitor) {
    visit.type_expr(t);
    visit.span(&t.span);
    match &t.kind {
        crate::ast::TypeKind::Path(p) => visit_path_expr_ref(p, visit),
        crate::ast::TypeKind::Tuple(tys) => {
            for inner in tys {
                visit_type_spans_ref(inner, visit);
            }
        }
        crate::ast::TypeKind::Array { element, size } => {
            visit_type_spans_ref(element, visit);
            walk_expr_ref(size, visit);
        }
        crate::ast::TypeKind::Pointer { inner, .. }
        | crate::ast::TypeKind::Ref(inner)
        | crate::ast::TypeKind::MutRef(inner)
        | crate::ast::TypeKind::MutSlice(inner)
        | crate::ast::TypeKind::Weak(inner)
        | crate::ast::TypeKind::Frozen(inner) => visit_type_spans_ref(inner, visit),
        crate::ast::TypeKind::FnType {
            params,
            return_type,
            ..
        } => {
            for p in params {
                visit_type_spans_ref(p, visit);
            }
            if let Some(rt) = return_type {
                visit_type_spans_ref(rt, visit);
            }
        }
        crate::ast::TypeKind::ImplTrait {
            trait_path,
            args,
            assoc_bindings,
            span,
            ..
        }
        | crate::ast::TypeKind::Dyn {
            trait_path,
            args,
            assoc_bindings,
            span,
            ..
        } => {
            visit.span(span);
            visit_path_expr_ref(trait_path, visit);
            for a in args {
                visit_generic_arg_ref(a, visit);
            }
            for b in assoc_bindings {
                visit.span(&b.span);
                visit_type_spans_ref(&b.ty, visit);
            }
        }
        crate::ast::TypeKind::Unit | crate::ast::TypeKind::Error => {}
    }
}

fn visit_path_expr_ref(p: &crate::ast::PathExpr, visit: &mut impl Visitor) {
    visit.span(&p.span);
    if let Some(args) = &p.generic_args {
        for a in args {
            visit_generic_arg_ref(a, visit);
        }
    }
}

fn visit_generic_arg_ref(a: &crate::ast::GenericArg, visit: &mut impl Visitor) {
    match a {
        crate::ast::GenericArg::Type(t) => visit_type_spans_ref(t, visit),
        crate::ast::GenericArg::Const(e) => walk_expr_ref(e, visit),
        crate::ast::GenericArg::Shape(s) => {
            visit.span(&s.span);
            for d in &s.dims {
                match d {
                    crate::ast::ShapeDim::Const(e) => walk_expr_ref(e, visit),
                    crate::ast::ShapeDim::Dynamic { span } => visit.span(span),
                    crate::ast::ShapeDim::Splice { span, .. } => visit.span(span),
                }
            }
        }
    }
}

// ── Generics, bounds, where-clauses — mut half (B-2026-08-12-30) ─
//
// Mirrors the read-only helpers above arm for arm. The two halves have to stay
// in step: the read-only walk decides which spans get a module attributed to
// them, and the mut walk decides which get REBASED. A span in one and not the
// other is worse than a span in neither.

fn visit_trait_bound_ref(b: &crate::ast::TraitBound, visit: &mut impl Visitor) {
    visit.span(&b.span);
    if let Some(args) = &b.generic_args {
        for a in args {
            visit_generic_arg_ref(a, visit);
        }
    }
    if let Some(sig) = &b.fn_sig {
        visit_type_spans_ref(sig, visit);
    }
}

fn visit_generic_params_ref(g: &crate::ast::GenericParams, visit: &mut impl Visitor) {
    visit.span(&g.span);
    for p in &g.params {
        visit.span(&p.span);
        if let Some(v) = &p.variance_span {
            visit.span(v);
        }
        if let Some(ct) = &p.const_type {
            visit_type_spans_ref(ct, visit);
        }
        for b in &p.bounds {
            visit_trait_bound_ref(b, visit);
        }
    }
    for ep in &g.effect_params {
        visit.span(&ep.span);
        for b in &ep.bounds {
            visit_trait_bound_ref(b, visit);
        }
    }
}

fn visit_where_clause_ref(w: &crate::ast::WhereClause, visit: &mut impl Visitor) {
    visit.span(&w.span);
    for c in &w.constraints {
        match c {
            crate::ast::WhereConstraint::TypeBound { bounds, span, .. } => {
                visit.span(span);
                for b in bounds {
                    visit_trait_bound_ref(b, visit);
                }
            }
            crate::ast::WhereConstraint::AssocTypeEq { ty, span, .. } => {
                visit.span(span);
                visit_type_spans_ref(ty, visit);
            }
            crate::ast::WhereConstraint::ProjectionBound {
                projection,
                bounds,
                span,
            } => {
                visit.span(span);
                visit_type_spans_ref(projection, visit);
                for b in bounds {
                    visit_trait_bound_ref(b, visit);
                }
            }
            crate::ast::WhereConstraint::ConstPredicate { expr, span } => {
                visit.span(span);
                walk_expr_ref(expr, visit);
            }
        }
    }
}

/// Mut sibling of [`visit_generics_ref`].
fn visit_generics_ref(
    generic_params: Option<&crate::ast::GenericParams>,
    bounds: &[crate::ast::TraitBound],
    where_clause: Option<&crate::ast::WhereClause>,
    visit: &mut impl Visitor,
) {
    if let Some(g) = generic_params {
        visit_generic_params_ref(g, visit);
    }
    for b in bounds {
        visit_trait_bound_ref(b, visit);
    }
    if let Some(w) = where_clause {
        visit_where_clause_ref(w, visit);
    }
}

// ── ModuleSpanTable ────────────────────────────────────────────

/// Lookup key for cross-module span → file resolution. Pulls all four
/// `Span` fields rather than just `offset` because the super-program
/// concat preserves the per-module offsets verbatim, which means two
/// distinct modules can have spans with identical offsets but different
/// `(line, column)` — and vice versa. Hashing on all four narrows the
/// collision rate without ever fully eliminating it; collisions degrade
/// gracefully via `ModuleSpanTable::lookup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpanLookupKey {
    pub offset: usize,
    pub length: usize,
    pub line: usize,
    pub column: usize,
}

impl SpanLookupKey {
    pub fn from_span(s: &Span) -> Self {
        SpanLookupKey {
            offset: s.offset,
            length: s.length,
            line: s.line,
            column: s.column,
        }
    }
}

/// Cross-module diagnostic file resolution table built at multi-file
/// codegen concat. Lookup returns `Some(file)` only when the span maps
/// to exactly one module — ambiguous keys (collision across modules)
/// resolve to `None` and the caller falls back to a file-less
/// diagnostic.
#[derive(Default)]
pub struct ModuleSpanTable {
    /// Module file paths, indexed by concat order.
    pub files: Vec<std::path::PathBuf>,
    /// Per-key, the module indices that emitted a span matching the key.
    /// Stored as `Vec` to detect collisions; 1-element vecs are the
    /// unambiguous case (>99% in practice).
    by_span: std::collections::HashMap<SpanLookupKey, Vec<usize>>,
}

impl ModuleSpanTable {
    pub fn new() -> Self {
        ModuleSpanTable::default()
    }

    /// Register a module file and return its index. Call once per
    /// module *before* feeding its items through `record_item`.
    pub fn register_module(&mut self, file: std::path::PathBuf) -> usize {
        let idx = self.files.len();
        self.files.push(file);
        idx
    }

    /// Walk every span reachable from `item` and record the module
    /// index that owns it.
    pub fn record_item(&mut self, module_idx: usize, item: &Item) {
        visit_item_spans(item, &mut |s| {
            let key = SpanLookupKey::from_span(s);
            let entry = self.by_span.entry(key).or_default();
            if !entry.contains(&module_idx) {
                entry.push(module_idx);
            }
        });
    }

    /// Resolve a span to its owning file. Returns `None` if the span
    /// was never seen (e.g., a synthetic span minted post-concat) or
    /// if multiple modules registered the same key (collision —
    /// degrade gracefully to file-less diagnostic).
    pub fn lookup(&self, span: &Span) -> Option<&std::path::Path> {
        let key = SpanLookupKey::from_span(span);
        let mods = self.by_span.get(&key)?;
        if mods.len() == 1 {
            Some(self.files[mods[0]].as_path())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    #[test]
    fn unique_span_resolves_to_its_module() {
        let mut table = ModuleSpanTable::new();
        let a = parse("fn alpha() -> i64 { 1 }\n");
        let b = parse("fn beta() -> i64 { 2 }\n");
        let idx_a = table.register_module(std::path::PathBuf::from("a.kara"));
        let idx_b = table.register_module(std::path::PathBuf::from("b.kara"));
        for it in &a.program.items {
            table.record_item(idx_a, it);
        }
        for it in &b.program.items {
            table.record_item(idx_b, it);
        }
        // Pick the body's only stmt span from b — it should resolve.
        let Item::Function(fb) = &b.program.items[0] else {
            panic!()
        };
        let body_span = &fb.body.span;
        assert_eq!(
            table
                .lookup(body_span)
                .map(|p| p.to_string_lossy().into_owned()),
            Some("b.kara".to_string()),
        );
    }

    #[test]
    fn collision_returns_none() {
        // Identical source bytes → identical `(offset, length, line, col)`
        // across two distinct modules. Lookup must degrade to `None`.
        let mut table = ModuleSpanTable::new();
        let a = parse("fn dup() -> i64 { 7 }\n");
        let b = parse("fn dup() -> i64 { 7 }\n");
        let idx_a = table.register_module(std::path::PathBuf::from("a.kara"));
        let idx_b = table.register_module(std::path::PathBuf::from("b.kara"));
        for it in &a.program.items {
            table.record_item(idx_a, it);
        }
        for it in &b.program.items {
            table.record_item(idx_b, it);
        }
        let Item::Function(fa) = &a.program.items[0] else {
            panic!()
        };
        assert!(table.lookup(&fa.span).is_none());
    }
}
