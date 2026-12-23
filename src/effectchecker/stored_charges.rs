//! Where a function value stored in a value with an effect variable is
//! charged (design.md § Effect variables, review-thread ruling 2026-12-03,
//! B-2026-12-03-59, B-2026-12-03-61).
//!
//! Building a value and storing a function value in it performs none of the
//! function value's effects; a call whose callee's clause names the
//! variable (`bus.emit(e)`, `pool.acquire(t)`) performs the set the variable
//! is solved to. The front end follows that in two halves:
//!
//! - A `with E` method call on a receiver whose type spells the set
//!   (a parameter, an annotated `let`, a field, the result of a call whose
//!   return type spells it) is charged that set, through a synthetic callee
//!   holding it ([`EffectChecker::spelled_call_charges`]). The fit check
//!   (`subtyping/spelled_fit.rs`, B-2026-12-03-60) makes the spelling true.
//! - A function value is still charged where it is named (B-2026-08-23-7),
//!   since a `with E` call on a receiver whose type leaves the set open is
//!   charged nothing: the function that builds the value pays. The one
//!   exception is a value that flows straight into a place whose type spells
//!   the set (returned as such a type, put in such a field, bound to such a
//!   `let`, passed to such a parameter): every call through it is charged
//!   from that type, so the function values stored on the way
//!   ([`EffectChecker::stored_fn_values`]) are not charged where named. A
//!   value used any other way in the function keeps the charge.

use std::collections::HashSet;

use rustc_hash::{FxHashMap, FxHashSet};

use super::effect_vars::effect_text;
use super::{Effect, EffectOrigin, EffectSet};
use crate::ast::*;
use crate::ids::NodeId;
use crate::intern::Symbol;

fn peel(ty: &TypeExpr) -> &TypeExpr {
    match &ty.kind {
        TypeKind::Ref(inner) | TypeKind::MutRef(inner) | TypeKind::Frozen(inner) => peel(inner),
        _ => ty,
    }
}

/// The types a function's names are declared or bound with, flat over the
/// body: a name bound twice keeps both, and a call through it is charged
/// what either spells.
type Env = FxHashMap<String, Vec<TypeExpr>>;

impl<'a> super::EffectChecker<'a> {
    /// The methods whose clause names a variable their `impl` declares.
    fn var_clause_methods(&self) -> FxHashSet<Symbol> {
        let mut out = FxHashSet::default();
        for item in &self.program.items {
            let Item::ImplBlock(imp) = item else {
                continue;
            };
            let Some(gp) = &imp.generic_params else {
                continue;
            };
            if gp.effect_params.is_empty() {
                continue;
            }
            let TypeKind::Path(p) = &imp.target_type.kind else {
                continue;
            };
            let Some(type_name) = p.segments.last() else {
                continue;
            };
            for impl_item in &imp.items {
                let ImplItem::Method(m) = impl_item else {
                    continue;
                };
                let names_var = m.effects.as_ref().is_some_and(|c| {
                    c.items.iter().any(|i| {
                        matches!(i, EffectItem::Variable(v)
                            if gp.effect_params.iter().any(|e| &e.name == v))
                    })
                });
                if names_var {
                    out.insert(self.impl_method_key(
                        type_name,
                        &m.name,
                        super::impl_trait_name(imp),
                    ));
                }
            }
        }
        out
    }

    /// The functions to scan: each body with its parameters, its declared
    /// return type, and the type `self` names in it.
    fn charge_bodies(&self) -> Vec<(Option<String>, super::FnHandle<'a>)> {
        self.function_bodies
            .values()
            .map(|f| (None, f.clone()))
            .chain(self.method_bodies.iter().map(|(k, f)| {
                let key = self.interner.resolve(*k);
                (key.split('.').next().map(str::to_string), f.clone())
            }))
            .collect()
    }

    fn body_env(&self, f: &Function) -> Env {
        let mut env: Env = FxHashMap::default();
        for p in &f.params {
            if let PatternKind::Binding(n) = &p.pattern.kind {
                env.entry(n.clone()).or_default().push(p.ty.clone());
            }
        }
        let mut lets: Vec<(String, Option<TypeExpr>, Expr)> = Vec::new();
        crate::span_visitor::for_each_stmt_in_block(&f.body, &mut |st: &Stmt| {
            if let StmtKind::Let {
                pattern:
                    Pattern {
                        kind: PatternKind::Binding(n),
                        ..
                    },
                ty,
                value,
                ..
            } = &st.kind
            {
                lets.push((n.clone(), ty.clone(), value.clone()));
            }
        });
        for (n, ty, value) in lets {
            let tys = match ty {
                Some(t) => vec![t],
                None => self.value_types(&value, &env, None),
            };
            env.entry(n).or_default().extend(tys);
        }
        env
    }

    /// The declared types an expression's value can have, as far as the
    /// names and signatures in view say.
    fn value_types(&self, e: &Expr, env: &Env, self_type: Option<&str>) -> Vec<TypeExpr> {
        match &e.kind {
            ExprKind::Identifier(n) => env.get(n).cloned().unwrap_or_default(),
            ExprKind::FieldAccess { object, field } => {
                let heads: Vec<String> = match &object.kind {
                    ExprKind::SelfValue => self_type.map(str::to_string).into_iter().collect(),
                    _ => self
                        .value_types(object, env, self_type)
                        .iter()
                        .filter_map(|t| match &peel(t).kind {
                            TypeKind::Path(p) => p.segments.last().cloned(),
                            _ => None,
                        })
                        .collect(),
                };
                heads
                    .iter()
                    .filter_map(|h| self.struct_field_type(h, field))
                    .collect()
            }
            ExprKind::Call { callee, .. } => self
                .extract_callee_name(callee)
                .and_then(|k| self.callee_return_type(k))
                .into_iter()
                .collect(),
            ExprKind::MethodCall { .. } => self
                .resolve_method_callee_key(e)
                .and_then(|k| self.callee_return_type(k))
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The `with E` method calls on receivers whose type spells the set,
    /// each charged that set through a synthetic callee seeded here.
    pub(crate) fn compute_spelled_call_charges(&mut self) {
        let methods = self.var_clause_methods();
        if methods.is_empty() {
            return;
        }
        let mut charges: Vec<(NodeId, String, HashSet<Effect>)> = Vec::new();
        for (self_type, f) in self.charge_bodies() {
            let env = self.body_env(&f);
            crate::span_visitor::for_each_expr_in_block(&f.body, &mut |e: &Expr| {
                let ExprKind::MethodCall { object, .. } = &e.kind else {
                    return;
                };
                let Some(key) = self.resolve_method_callee_key(e) else {
                    return;
                };
                if !methods.contains(&key) {
                    return;
                }
                let mut set: Option<(String, HashSet<Effect>)> = None;
                for t in self.value_types(object, &env, self_type.as_deref()) {
                    if let Some((name, inst)) = self.spelled_instance(&t) {
                        let s = set.get_or_insert_with(|| (name, HashSet::new()));
                        s.1.extend(inst.set);
                    }
                }
                if let Some((name, s)) = set {
                    charges.push((e.id, name, s));
                }
            });
        }
        for (id, name, set) in charges {
            let mut text: Vec<String> = set.iter().map(effect_text).collect();
            text.sort();
            let sym = self.interner.intern(&format!(
                "{name}[.., with {}]",
                if text.is_empty() {
                    "()".to_string()
                } else {
                    text.join(" ")
                }
            ));
            self.inferred_effects.entry(sym).or_insert_with(|| {
                let mut es = EffectSet::new();
                for eff in set {
                    es.add(eff, EffectOrigin::Direct(crate::token::Span::default()));
                }
                es
            });
            self.spelled_call_charges.insert(id, sym);
        }
    }

    /// The function values stored on the way into a place whose type spells
    /// the set; see the module comment.
    pub(crate) fn compute_stored_fn_values(&mut self) {
        // A spelled place needs a type declaring an effect variable;
        // without one every destination test below is false, and the
        // per-body walk that decides it was the effects phase's
        // largest cost on a long function (162ms of 467ms at gen13
        // closures N=3200, B-2026-12-04-75).
        let any_var_type = self.program.items.iter().any(|i| match i {
            Item::StructDef(sd) => sd
                .generic_params
                .as_ref()
                .is_some_and(|g| !g.effect_params.is_empty()),
            Item::EnumDef(ed) => ed
                .generic_params
                .as_ref()
                .is_some_and(|g| !g.effect_params.is_empty()),
            _ => false,
        });
        if !any_var_type {
            return;
        }
        let mut out: FxHashSet<NodeId> = FxHashSet::default();
        for (_, f) in self.charge_bodies() {
            if super::body_calls_through_value(&f.params, &f.body) {
                continue;
            }
            let mut dests: Vec<&Expr> = Vec::new();
            let spelled = |t: &TypeExpr| self.spelled_instance(t).is_some();
            if f.return_type.as_ref().is_some_and(spelled) {
                if let Some(t) = &f.body.final_expr {
                    dests.push(t);
                }
            }
            let mut found: Vec<Expr> = Vec::new();
            crate::span_visitor::for_each_expr_in_block(&f.body, &mut |e: &Expr| match &e.kind {
                ExprKind::Return(Some(v)) if f.return_type.as_ref().is_some_and(spelled) => {
                    found.push((**v).clone())
                }
                ExprKind::StructLiteral { path, fields, .. } => {
                    for fl in fields {
                        let ty = path
                            .last()
                            .and_then(|s| self.struct_field_type(s, &fl.name));
                        if ty.as_ref().is_some_and(spelled) {
                            found.push(fl.value.clone());
                        }
                    }
                }
                ExprKind::Call { callee, args } => {
                    let params = self
                        .extract_callee_name(callee)
                        .and_then(|k| self.fn_params_of(k));
                    for (p, a) in params.iter().flatten().zip(args) {
                        if spelled(&p.ty) {
                            found.push(a.value.clone());
                        }
                    }
                }
                ExprKind::MethodCall { args, .. } => {
                    let params = self
                        .resolve_method_callee_key(e)
                        .and_then(|k| self.fn_params_of(k));
                    for (p, a) in params.iter().flatten().zip(args) {
                        if spelled(&p.ty) {
                            found.push(a.value.clone());
                        }
                    }
                }
                _ => {}
            });
            crate::span_visitor::for_each_stmt_in_block(&f.body, &mut |st: &Stmt| {
                if let StmtKind::Let {
                    ty: Some(t), value, ..
                } = &st.kind
                {
                    if spelled(t) {
                        found.push(value.clone());
                    }
                }
            });
            let found_refs: Vec<&Expr> = found.iter().collect();
            dests.extend(found_refs);
            for d in dests {
                self.mark_flows_out(d, &f.body, &mut out, 0);
            }
        }
        self.stored_fn_values = out;
    }

    fn fn_params_of(&self, key: Symbol) -> Option<Vec<Param>> {
        self.function_bodies
            .get(&key)
            .or_else(|| self.method_bodies.get(&key))
            .map(|f| f.params.clone())
    }

    /// The function values a call binding into its result or receiver
    /// stores, when `callee` is such a call.
    fn stored_by_call(
        &self,
        callee: Symbol,
        args: &[CallArg],
        out: &mut FxHashSet<NodeId>,
    ) -> bool {
        let Some(by_var) = self.impl_effect_var_positions.get(&callee) else {
            return false;
        };
        for idx in by_var.values().flatten() {
            if let Some(a) = args.get(*idx) {
                out.extend(self.bound_values(&a.value).iter().map(|v| v.id));
            }
        }
        true
    }

    /// `e`'s value goes into a place whose type spells the set: what it
    /// stores on the way is not charged where named.
    fn mark_flows_out(&self, e: &Expr, body: &Block, out: &mut FxHashSet<NodeId>, depth: usize) {
        if depth > 8 {
            return;
        }
        match &e.kind {
            ExprKind::StructLiteral { path, fields, .. } => {
                let Some(sname) = path.last() else { return };
                let Some(var) = self.type_effect_var(sname) else {
                    return;
                };
                for f in fields {
                    let Some(ty) = self.struct_field_type(sname, &f.name) else {
                        continue;
                    };
                    if super::effect_vars::mentions_var(&ty, &var) {
                        out.extend(self.bound_values(&f.value).iter().map(|v| v.id));
                    }
                }
            }
            ExprKind::Call { callee, args } => {
                if let Some(k) = self.extract_callee_name(callee) {
                    self.stored_by_call(k, args, out);
                }
            }
            ExprKind::MethodCall { object, args, .. } => {
                if let Some(k) = self.resolve_method_callee_key(e) {
                    if self.stored_by_call(k, args, out) {
                        self.mark_flows_out(object, body, out, depth + 1);
                    }
                }
            }
            ExprKind::Block(b) => {
                if let Some(t) = &b.final_expr {
                    self.mark_flows_out(t, body, out, depth + 1);
                }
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
                if let Some(t) = &then_block.final_expr {
                    self.mark_flows_out(t, body, out, depth + 1);
                }
                if let Some(x) = else_branch {
                    self.mark_flows_out(x, body, out, depth + 1);
                }
            }
            ExprKind::Match { arms, .. } => {
                for a in arms {
                    self.mark_flows_out(&a.body, body, out, depth + 1);
                }
            }
            ExprKind::Identifier(x) => self.mark_local_flows_out(x, e.id, body, out, depth),
            _ => {}
        }
    }

    /// The local `x`, used at `dest` to fill the place: when the body binds
    /// it once and uses it otherwise only as the receiver of calls that
    /// store into it, its value and those calls' function values flow out.
    fn mark_local_flows_out(
        &self,
        x: &str,
        dest: NodeId,
        body: &Block,
        out: &mut FxHashSet<NodeId>,
        depth: usize,
    ) {
        let mut lets: Vec<Expr> = Vec::new();
        crate::span_visitor::for_each_stmt_in_block(body, &mut |st: &Stmt| {
            if let StmtKind::Let {
                pattern:
                    Pattern {
                        kind: PatternKind::Binding(n),
                        ..
                    },
                value,
                ..
            } = &st.kind
            {
                if n == x {
                    lets.push(value.clone());
                }
            }
        });
        let [value] = lets.as_slice() else {
            return;
        };
        let mut uses: Vec<NodeId> = Vec::new();
        let mut allowed: FxHashSet<NodeId> = FxHashSet::default();
        allowed.insert(dest);
        let mut storing: Vec<Expr> = Vec::new();
        crate::span_visitor::for_each_expr_in_block(body, &mut |e: &Expr| match &e.kind {
            ExprKind::Identifier(n) if n == x => uses.push(e.id),
            ExprKind::MethodCall { object, .. } => {
                if matches!(&object.kind, ExprKind::Identifier(n) if n == x) {
                    let stores = self
                        .resolve_method_callee_key(e)
                        .is_some_and(|k| self.impl_effect_var_positions.contains_key(&k));
                    if stores {
                        allowed.insert(object.id);
                        storing.push(e.clone());
                    }
                }
            }
            _ => {}
        });
        if uses.iter().any(|u| !allowed.contains(u)) {
            return;
        }
        self.mark_flows_out(value, body, out, depth + 1);
        for s in &storing {
            if let ExprKind::MethodCall { args, .. } = &s.kind {
                if let Some(k) = self.resolve_method_callee_key(s) {
                    self.stored_by_call(k, args, out);
                }
            }
        }
    }
}
