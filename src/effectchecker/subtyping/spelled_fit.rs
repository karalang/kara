//! A value handed to a place whose type spells its effect variable's set
//! must fit that set (B-2026-12-03-60, review-thread ruling 2026-12-03).
//!
//! `fn host(p: ref Pool[i64, String, with reads(Clock)])` promises that the
//! factory `p` holds only reads the clock, and `host` (with the MIR effect
//! pass) relies on it. So does a struct field, a declared return type and an
//! annotated `let` that spell the set. The value put there is a pool or a bus
//! some other code built, and the function values it holds are whatever its
//! construction and its later bindings put in it (`effect_vars.rs`); the set
//! the place spells must admit every one of their effects, as a function-type
//! slot must admit its argument's (E0404).
//!
//! What a value holds is followed through what this body can see: a value it
//! builds (`Pool.new(f, ..)`, a struct literal, a chain of binding methods),
//! a local such a value went into, together with every binding into that
//! local in the body (their order does not matter, as for the solution
//! itself), and a place or call result whose own type spells a set. Anything
//! else (a parameter whose type leaves the set open, a call whose result type
//! does), the checker cannot see into, so the value is refused with the advice
//! to spell the set where it comes from. All the fits of a body are judged
//! once the whole body has been walked.

use std::collections::HashSet;

use rustc_hash::FxHashSet;

use super::super::effect_vars::{effect_text, VarInstance};
use super::super::{declared_admits, Effect, EffectError, EffectErrorKind, EffectSubtypeTrace};
use super::{peel_borrow, SubtypingWalk};
use crate::ast::*;
use crate::token::Span;

/// The function values a value can hold, as far as one body can tell.
#[derive(Debug, Clone, Default)]
pub(super) struct Held {
    /// Their effects.
    set: HashSet<Effect>,
    /// Locals whose own bindings add to it, judged at the end of the body.
    locals: Vec<String>,
    /// Why some part of it cannot be seen from here.
    unknown: Option<&'static str>,
}

impl Held {
    fn set(set: HashSet<Effect>) -> Self {
        Held {
            set,
            ..Held::default()
        }
    }

    fn unknown(why: &'static str) -> Self {
        Held {
            unknown: Some(why),
            ..Held::default()
        }
    }

    fn union(&mut self, other: Held) {
        self.set.extend(other.set);
        self.locals.extend(other.locals);
        if self.unknown.is_none() {
            self.unknown = other.unknown;
        }
    }
}

/// A value put into a place that spells its set, judged at the body's end.
pub(super) struct PendingFit {
    inst: VarInstance,
    /// The spelled type, for the diagnostic: `Pool[.., with reads(Clock)]`.
    type_name: String,
    subject: String,
    span: Span,
    held: Held,
}

impl<'a> super::super::EffectChecker<'a> {
    /// The set a type spells for its effect variable, through `ref` /
    /// `mut ref`, with the type's name. A set that names an effect variable
    /// (`EventBus[with E]` in `fn serve[with E]`) or `_` is solved from the
    /// value, not fixed, so it spells nothing to fit.
    pub(in crate::effectchecker) fn spelled_instance(
        &self,
        ty: &TypeExpr,
    ) -> Option<(String, VarInstance)> {
        let ty = peel_borrow(ty.clone());
        let TypeKind::Path(p) = &ty.kind else {
            return None;
        };
        if p.effect_args
            .as_ref()?
            .items
            .iter()
            .any(|i| matches!(i, EffectItem::Variable(_) | EffectItem::Polymorphic))
        {
            return None;
        }
        let name = p.segments.last()?.clone();
        Some((name, self.written_instance(&ty)?))
    }

    /// Whether a type declares an effect variable, spelled or not.
    fn names_effect_var_type(&self, ty: &TypeExpr) -> bool {
        let ty = peel_borrow(ty.clone());
        let TypeKind::Path(p) = &ty.kind else {
            return false;
        };
        p.segments
            .last()
            .is_some_and(|n| self.type_effect_var(n).is_some())
    }

    /// The effects of the function values a binding call puts into a value:
    /// the arguments at the positions that name the variable.
    pub(super) fn bound_by_call(
        &self,
        callee: crate::intern::Symbol,
        args: &[CallArg],
        w: &SubtypingWalk,
    ) -> Option<Held> {
        let by_var = self.impl_effect_var_positions.get(&callee)?;
        let mut held = Held::default();
        for idx in by_var.values().flatten() {
            if let Some(a) = args.get(*idx) {
                for v in self.bound_values(&a.value) {
                    held.union(self.fn_value_held(v, w));
                }
            }
        }
        Some(held)
    }

    /// The effects of one function value bound into a value. A name is a
    /// function's, a local closure's, or a parameter's or annotated local's
    /// whose function type declares its clause; a function-typed name whose
    /// type declares none has the effects of whatever reaches it, which
    /// this body does not see.
    fn fn_value_held(&self, v: &Expr, w: &SubtypingWalk) -> Held {
        let ExprKind::Identifier(name) = &v.kind else {
            return Held::set(self.bound_effects(v));
        };
        if self.coerced_methods(v).is_some() {
            return Held::set(self.bound_effects(v));
        }
        if let Some(ty) = w.slot(name) {
            return match &peel_borrow(ty.clone()).kind {
                TypeKind::FnType {
                    effect_spec: Some(EffectSpec::Specific(list)),
                    ..
                } => Held::set(self.resolve_effect_list_to_set(list, None)),
                _ => Held::unknown("a function value whose type declares no effects"),
            };
        }
        if let Some(set) = w.fn_locals.get(name) {
            return Held::set(set.clone());
        }
        if w.params.contains(name) {
            return Held::unknown("a function value whose type declares no effects");
        }
        let is_fn = self.interner.get(name).is_some_and(|s| {
            self.function_bodies.contains_key(&s) || self.declared_effects.contains_key(&s)
        });
        if is_fn {
            Held::set(self.bound_effects(v))
        } else {
            Held::unknown("a function value this body does not show")
        }
    }

    /// What `e` holds, as far as this body can see.
    pub(super) fn held_by(&self, e: &Expr, w: &SubtypingWalk) -> Held {
        match &e.kind {
            ExprKind::Identifier(name) => {
                if let Some(ty) = w.slot(name) {
                    if let Some((_, inst)) = self.spelled_instance(ty) {
                        return Held::set(inst.set);
                    }
                }
                if w.params.contains(name) {
                    return Held::unknown("a parameter whose type does not spell the set");
                }
                Held {
                    locals: vec![name.clone()],
                    ..Held::default()
                }
            }
            ExprKind::StructLiteral { path, fields, .. } => {
                let Some(sname) = path.last() else {
                    return Held::unknown("a value the checker cannot follow");
                };
                let Some(var) = self.type_effect_var(sname) else {
                    return Held::unknown("a value the checker cannot follow");
                };
                let mut held = Held::default();
                for f in fields {
                    let Some(field_ty) = self.struct_field_type(sname, &f.name) else {
                        continue;
                    };
                    if !super::super::effect_vars::mentions_var(&field_ty, &var) {
                        continue;
                    }
                    for v in self.bound_values(&f.value) {
                        held.union(self.fn_value_held(v, w));
                    }
                }
                held
            }
            ExprKind::Call { callee, args } => {
                let Some(key) = self.extract_callee_name(callee) else {
                    return Held::unknown("a call the checker cannot follow");
                };
                if let Some(h) = self.bound_by_call(key, args, w) {
                    return h;
                }
                self.solved_held(key, args, w)
                    .unwrap_or_else(|| self.declared_held(e, w))
            }
            ExprKind::MethodCall { object, args, .. } => {
                let Some(key) = self.resolve_method_callee_key(e) else {
                    return self.declared_held(e, w);
                };
                match self.bound_by_call(key, args, w) {
                    // A binding method returns its receiver with the new
                    // values in it (`pool.with_health_check(c)`).
                    Some(mut h) => {
                        h.union(self.held_by(object, w));
                        h
                    }
                    None => self
                        .solved_held(key, args, w)
                        .unwrap_or_else(|| self.declared_held(e, w)),
                }
            }
            ExprKind::Block(b) => match &b.final_expr {
                Some(t) => self.held_by(t, w),
                None => Held::unknown("a value the checker cannot follow"),
            },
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
                let mut h = match &then_block.final_expr {
                    Some(t) => self.held_by(t, w),
                    None => Held::unknown("a value the checker cannot follow"),
                };
                match else_branch {
                    Some(e) => h.union(self.held_by(e, w)),
                    None => h.union(Held::unknown("a value the checker cannot follow")),
                }
                h
            }
            ExprKind::Match { arms, .. } => {
                let mut h = Held::default();
                for arm in arms {
                    h.union(self.held_by(&arm.body, w));
                }
                h
            }
            _ => self.declared_held(e, w),
        }
    }

    /// A call whose return type's set is only effect variables
    /// (`EventBus.new() -> EventBus[with E]`, `fn mk[with F](f: Fn() with
    /// F) -> Pool[.., with F]`): the value holds what the call binds to
    /// them, which for a constructor that takes none is nothing.
    fn solved_held(
        &self,
        key: crate::intern::Symbol,
        args: &[CallArg],
        w: &SubtypingWalk,
    ) -> Option<Held> {
        let ret = peel_borrow(self.callee_return_type(key)?);
        let TypeKind::Path(p) = &ret.kind else {
            return None;
        };
        let list = p.effect_args.as_ref()?;
        let vars: Vec<&String> = list
            .items
            .iter()
            .map(|i| match i {
                EffectItem::Variable(v) => Some(v),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let mut held = Held::default();
        if let Some(by_var) = self.fn_effect_var_positions.get(&key) {
            for v in vars {
                for idx in by_var.get(v).into_iter().flatten() {
                    if let Some(a) = args.get(*idx) {
                        for b in self.bound_values(&a.value) {
                            held.union(self.fn_value_held(b, w));
                        }
                    }
                }
            }
        }
        Some(held)
    }

    /// A place or call result whose declared type spells the set holds
    /// that set; one whose type leaves it open, the checker cannot see into.
    fn declared_held(&self, e: &Expr, w: &SubtypingWalk) -> Held {
        match self.receiver_declared_type(e, w) {
            Some(ty) => match self.spelled_instance(&ty) {
                Some((_, inst)) => Held::set(inst.set),
                None => Held::unknown("a value whose type does not spell the set"),
            },
            None => Held::unknown("a value the checker cannot follow"),
        }
    }

    /// `value` goes into a place of type `ty`: when `ty` spells its set,
    /// the fit is judged at the end of the body.
    pub(super) fn fit_spelled(
        &self,
        ty: &TypeExpr,
        subject: String,
        value: &Expr,
        w: &mut SubtypingWalk,
    ) {
        let Some((type_name, inst)) = self.spelled_instance(ty) else {
            return;
        };
        let held = self.held_by(value, w);
        w.pending.push(PendingFit {
            inst,
            type_name,
            subject,
            span: value.span,
            held,
        });
    }

    /// Each argument of a call to `callee` whose parameter type spells its
    /// set must fit it.
    pub(super) fn fit_spelled_args(
        &self,
        callee: crate::intern::Symbol,
        args: &[CallArg],
        w: &mut SubtypingWalk,
    ) {
        let Some(params) = self
            .function_bodies
            .get(&callee)
            .or_else(|| self.method_bodies.get(&callee))
            .map(|f| f.params.clone())
        else {
            return;
        };
        for (i, (param, arg)) in params.iter().zip(args).enumerate() {
            self.fit_spelled(&param.ty, format!("argument {}", i + 1), &arg.value, w);
        }
    }

    /// `let name = value;` or a binding call on the local `name`: what it
    /// adds to the value under `name`.
    pub(super) fn note_held(&self, name: &str, held: Held, w: &mut SubtypingWalk) {
        w.held.entry(name.to_string()).or_default().push(held);
    }

    /// `let name: ty = value;`: the value under `name` holds the set `ty`
    /// spells, which `value` must fit; or, when `ty` leaves it open, what
    /// `value` holds.
    pub(super) fn note_let(
        &self,
        name: &str,
        ty: Option<&TypeExpr>,
        value: &Expr,
        w: &mut SubtypingWalk,
    ) {
        if let Some(ty) = ty {
            if let Some((_, inst)) = self.spelled_instance(ty) {
                self.fit_spelled(ty, format!("binding `{name}`"), value, w);
                self.note_held(name, Held::set(inst.set), w);
                return;
            }
            if !self.names_effect_var_type(ty) {
                return;
            }
        }
        let held = self.held_by(value, w);
        self.note_held(name, held, w);
    }

    /// Judge every fit the body recorded.
    pub(super) fn judge_spelled_fits(&mut self, w: &mut SubtypingWalk) {
        let pending = std::mem::take(&mut w.pending);
        for p in pending {
            let held = resolve(&w.held, p.held);
            let mut set_str: Vec<String> = p.inst.set.iter().map(effect_text).collect();
            set_str.sort();
            let spelled = format!(
                "{}[.., with {}]",
                p.type_name,
                if set_str.is_empty() {
                    "()".to_string()
                } else {
                    set_str.join(" ")
                }
            );
            if let Some(why) = held.unknown {
                self.errors.push(EffectError {
                    message: format!(
                        "{} is put where `{spelled}` is spelled, but what it holds is not known here \
                         ({why}), so its effects cannot be checked against that set",
                        p.subject
                    ),
                    span: p.span,
                    kind: EffectErrorKind::EffectSubtypeViolation,
                    subtype_trace: None,
                    replacement: None,
                    undeclared: None,
                    help: Some(format!(
                        "spell the set on the type the value comes through (`{}[.., with ..]`)",
                        p.type_name
                    )),
                });
                continue;
            }
            let mut held_str: Vec<String> = held.set.iter().map(effect_text).collect();
            held_str.sort();
            let mut extra: Vec<String> = held
                .set
                .iter()
                .filter(|e| !self.is_slot_transparent(e) && !declared_admits(&p.inst.set, e))
                .map(effect_text)
                .collect();
            extra.sort();
            extra.dedup();
            for e in &extra {
                let mut widened = set_str.clone();
                widened.push(e.clone());
                self.errors.push(EffectError {
                    message: format!(
                        "{} holds a function value with effect {e}, not declared in `{spelled}`",
                        p.subject
                    ),
                    span: p.span,
                    kind: EffectErrorKind::EffectSubtypeViolation,
                    subtype_trace: Some(EffectSubtypeTrace {
                        slot_effects: set_str.clone(),
                        argument_effects: held_str.clone(),
                        offending_effects: extra.clone(),
                        monomorphized_signature: None,
                    }),
                    replacement: None,
                    undeclared: None,
                    help: Some(format!(
                        "add `{e}` to the set (`with {}`), or build the value from function values that do not perform it",
                        widened.join(" ")
                    )),
                });
            }
        }
    }
}

/// A [`Held`] with its locals replaced by what the body put into them.
fn resolve(held_by_local: &rustc_hash::FxHashMap<String, Vec<Held>>, held: Held) -> Held {
    let mut out = Held {
        set: held.set,
        locals: Vec::new(),
        unknown: held.unknown,
    };
    let mut seen: FxHashSet<String> = FxHashSet::default();
    let mut todo = held.locals;
    while let Some(l) = todo.pop() {
        if !seen.insert(l.clone()) {
            continue;
        }
        let Some(parts) = held_by_local.get(&l) else {
            out.union(Held::unknown("a value this function does not build"));
            continue;
        };
        for p in parts {
            out.set.extend(p.set.iter().cloned());
            todo.extend(p.locals.iter().cloned());
            if out.unknown.is_none() {
                out.unknown = p.unknown;
            }
        }
    }
    out
}
