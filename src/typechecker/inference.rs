//! Type-inference primitives: structural substitution, call-site
//! metavariable plumbing, unification, type-variable resolution, and
//! unbound-parameter detection.
//!
//! These are pure tree-walking utilities — no `TypeChecker` state is
//! threaded. The `TypeChecker::unify` / `resolve_type` / `fresh_type_var`
//! methods in `super` are thin wrappers that consult its
//! `substitutions` / `const_substitutions` maps; the algorithms here
//! operate on borrowed `HashMap` substrate so they're callable from
//! anywhere without a `&mut TypeChecker`.

use crate::ast::*;
use rustc_hash::FxHashMap;
use std::collections::{HashMap, HashSet};

use super::const_eval::substitute_const_arg;
use super::types::{
    type_display, types_compatible, ConstArg, ConstVarId, DimArg, SubstValue, Type, TypeVarId,
};
use crate::ast::narrow_literal_to_i64;

/// design.md § Type inference: an unsuffixed integer or float literal that
/// nothing types where it is written is a variable a later use may fix, and
/// takes `i64` / `f64` only at the end of its body (B-2026-11-07-3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LiteralKind {
    Int,
    Float,
}

thread_local! {
    /// The literal variables of the check in progress, with their kind.
    /// Kept beside the substitution map rather than in it so that
    /// [`unify_types`], which has only that map, can refuse a literal a
    /// non-number type: one checker runs per thread at a time.
    static LITERAL_VARS: std::cell::RefCell<FxHashMap<TypeVarId, LiteralKind>> =
        std::cell::RefCell::new(FxHashMap::default());
}

pub(crate) fn register_literal_var(id: TypeVarId, kind: LiteralKind) {
    LITERAL_VARS.with(|m| m.borrow_mut().insert(id, kind));
}

pub(crate) fn literal_var_kind(id: TypeVarId) -> Option<LiteralKind> {
    LITERAL_VARS.with(|m| m.borrow().get(&id).copied())
}

pub(crate) fn clear_literal_vars() {
    LITERAL_VARS.with(|m| m.borrow_mut().clear());
}

/// Whether a literal's variable can take the type `ty`: an integer
/// literal's any integer, a float literal's any float. An integer literal
/// written into a float slot takes it on the checking path, not as a
/// variable.
pub(crate) fn literal_takes(kind: LiteralKind, ty: &Type) -> bool {
    matches!(
        (kind, ty),
        (_, Type::Error)
            | (LiteralKind::Int, Type::Int(_) | Type::UInt(_))
            | (LiteralKind::Float, Type::Float(_))
    )
}

/// `ref t`. A borrow of a borrow is the borrow (design.md: `ref r` of a
/// `r: ref T` stays `ref T`), so a `ref Self.Item` whose item is `ref T` is a
/// `ref T`.
pub(crate) fn ref_of(t: Type) -> Type {
    match t {
        Type::Ref(t) | Type::MutRef(t) => Type::Ref(t),
        t => Type::Ref(Box::new(t)),
    }
}

/// `mut ref t`, collapsing a borrow of a borrow as [`ref_of`] does.
pub(crate) fn mut_ref_of(t: Type) -> Type {
    match t {
        Type::Ref(t) => Type::Ref(t),
        Type::MutRef(t) => Type::MutRef(t),
        t => Type::MutRef(Box::new(t)),
    }
}

/// An `impl Trait` type with `f` applied to its trait's arguments and
/// inline bindings. Its origin is its identity and stays; what the bindings
/// name is the signature's, so a substitution reaches them like any other
/// part of it (`impl Iterator[Item = T]` at `T := i64`, `Item = Self.Item`
/// at `Self := C`, B-2026-10-20-32).
pub(super) fn map_existential(ty: &Type, f: impl Fn(&Type) -> Type) -> Type {
    match ty {
        Type::Existential {
            trait_name,
            trait_args,
            assoc_bindings,
            origin,
            tait_alias,
            scope,
        } => Type::Existential {
            trait_name: trait_name.clone(),
            trait_args: trait_args.iter().map(&f).collect(),
            assoc_bindings: assoc_bindings
                .iter()
                .map(|(n, t)| (n.clone(), f(t)))
                .collect(),
            origin: *origin,
            tait_alias: tait_alias.clone(),
            scope: scope.iter().map(|(n, t)| (n.clone(), f(t))).collect(),
        },
        // A `dyn` type maps the same parts: its trait's arguments and bound
        // associated types.
        Type::Dyn {
            trait_name,
            args,
            assoc,
            cross_task,
            clause,
        } => Type::Dyn {
            trait_name: trait_name.clone(),
            args: args.iter().map(&f).collect(),
            assoc: assoc.iter().map(|(n, t)| (n.clone(), f(t))).collect(),
            cross_task: *cross_task,
            clause: clause.clone(),
        },
        _ => ty.clone(),
    }
}

/// Structural substitution of `Type::TypeParam(name)` → concrete type
/// from `subs`. Callers build `subs` externally from concrete types and
/// use this purely as a tree-walk utility — they do *not* perform type
/// inference. Inference at call sites uses the metavar substrate
/// (`instantiate_signature_with_fresh_vars` + `unify_types` +
/// `resolve_type_vars`, item 131 sub-step 2b) instead.
///
/// Post-F1 (const generics slice 1) the substitution map carries
/// `SubstValue::Type | Const` so a single context flows both type-args
/// and const-args. `Type::TypeParam(name)` lookups extract the `Type`
/// payload via `SubstValue::as_type`; `Const` entries are inert here
/// (consumed by slice 2's evaluator + slice 4's codegen).
///
/// Unsolved params pass through unchanged.

/// Would `substitute_type_params` change anything in `ty`? A tower with
/// no substitutable name (B-2026-12-05-2's adapter chain) clones in one
/// pass instead of rebuilding node by node.
fn substitutable(ty: &Type, subs: &HashMap<String, SubstValue>) -> bool {
    match ty {
        Type::TypeParam(name) => subs.get(name).and_then(SubstValue::as_type).is_some(),
        Type::Tuple(elems) => elems.iter().any(|e| substitutable(e, subs)),
        Type::Array { element, size } => {
            substitutable(element, subs)
                || matches!(size, ConstArg::ConstParam(n) if subs.contains_key(n))
        }
        Type::Shape(dims) => dims.iter().any(|d| match d {
            DimArg::Const(ConstArg::ConstParam(n)) => subs.contains_key(n),
            DimArg::Splice(n) => subs.get(n).and_then(SubstValue::as_type).is_some(),
            _ => false,
        }),
        Type::Slice { element, .. } => substitutable(element, subs),
        Type::Ref(inner) | Type::MutRef(inner) => {
            matches!(**inner, Type::Ref(_) | Type::MutRef(_)) || substitutable(inner, subs)
        }
        Type::Weak(inner) | Type::Pointer { inner, .. } => substitutable(inner, subs),
        Type::Named { args, .. } => args.iter().any(|a| substitutable(a, subs)),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => params.iter().any(|p| substitutable(p, subs)) || substitutable(return_type, subs),
        Type::AssocProjection {
            param,
            args,
            receiver_args,
            ..
        } => {
            subs.get(param).and_then(SubstValue::as_type).is_some()
                || args.iter().any(|a| substitutable(a, subs))
                || receiver_args.iter().any(|a| substitutable(a, subs))
        }
        Type::Refinement { base, .. } => substitutable(base, subs),
        Type::Existential { .. } | Type::Dyn { .. } => true,
        _ => false,
    }
}

pub(crate) fn substitute_type_params(ty: &Type, subs: &HashMap<String, SubstValue>) -> Type {
    if subs.is_empty() || !substitutable(ty, subs) {
        return ty.clone();
    }
    match ty {
        Type::TypeParam(name) => subs
            .get(name)
            .and_then(SubstValue::as_type)
            .cloned()
            .unwrap_or_else(|| ty.clone()),
        Type::Tuple(elems) => Type::Tuple(
            elems
                .iter()
                .map(|e| substitute_type_params(e, subs))
                .collect(),
        ),
        Type::Array { element, size } => Type::Array {
            element: Box::new(substitute_type_params(element, subs)),
            // Const generics slice 3 sub-step (g): substitute
            // `ConstArg::ConstParam(name)` against the same
            // `SubstValue` map used for type params. When the map binds
            // `name` → `Const(cv)`, rewrite the array's size to a
            // `Literal` carrying the resolved value. `Literal` and
            // `ConstVar` arms pass through unchanged.
            size: substitute_const_arg(size, subs),
        },
        // Phase 11 Q1: dim params substitute like Array const params; a
        // named splice whose param solved to a shape expands inline.
        Type::Shape(dims) => {
            let mut out: Vec<DimArg> = Vec::new();
            for d in dims {
                match d {
                    DimArg::Const(c) => out.push(DimArg::Const(substitute_const_arg(c, subs))),
                    DimArg::Splice(n) => match subs.get(n).and_then(SubstValue::as_type) {
                        Some(Type::Shape(inner)) => out.extend(inner.iter().cloned()),
                        _ => out.push(d.clone()),
                    },
                    _ => out.push(d.clone()),
                }
            }
            Type::Shape(out)
        }
        Type::Slice { element, mutable } => Type::Slice {
            element: Box::new(substitute_type_params(element, subs)),
            mutable: *mutable,
        },
        // A borrow of a borrow is the borrow (design.md: `ref r` of a
        // `r: ref T` stays `ref T`), so a `ref Self.Item` whose item is
        // `ref T` is a `ref T`.
        Type::Ref(inner) => ref_of(substitute_type_params(inner, subs)),
        Type::MutRef(inner) => mut_ref_of(substitute_type_params(inner, subs)),
        Type::Weak(inner) => Type::Weak(Box::new(substitute_type_params(inner, subs))),
        Type::Pointer { is_mut, inner } => Type::Pointer {
            is_mut: *is_mut,
            inner: Box::new(substitute_type_params(inner, subs)),
        },
        Type::Named { name, args } => Type::Named {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| substitute_type_params(a, subs))
                .collect(),
        },
        Type::Function {
            params,
            return_type,
            cross_task,
        } => Type::Function {
            cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
            params: params
                .iter()
                .map(|p| substitute_type_params(p, subs))
                .collect(),
            return_type: Box::new(substitute_type_params(return_type, subs)),
        },
        Type::OnceFunction {
            params,
            return_type,
            cross_task,
        } => Type::OnceFunction {
            cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
            params: params
                .iter()
                .map(|p| substitute_type_params(p, subs))
                .collect(),
            return_type: Box::new(substitute_type_params(return_type, subs)),
        },
        // If the param is solved but we can't resolve the assoc type yet
        // (requires impl table lookup), keep as AssocProjection so the
        // caller can post-resolve via `resolve_assoc_projections`. The
        // projection's own `args` (the `i64` in `F.Mapped[i64]` — GAT
        // slice 4) are walked too so a `F.Mapped[T]` with `T` solved
        // becomes `F.Mapped[<concrete>]` before resolution. The
        // `receiver_args` field (slice 5) is also walked recursively
        // so an already-resolved generic receiver like
        // `Wrapper<T>.Mapped[U]` propagates further substitutions
        // into `T`.
        Type::AssocProjection {
            param,
            assoc,
            args,
            receiver_args,
            trait_name,
        } => {
            let new_args: Vec<Type> = args
                .iter()
                .map(|a| substitute_type_params(a, subs))
                .collect();
            let walked_receiver_args: Vec<Type> = receiver_args
                .iter()
                .map(|a| substitute_type_params(a, subs))
                .collect();
            // An `impl Iterator[Item = i64]` receiver names its `Item`
            // inline, so `<it>.Item` is `i64` (B-2026-10-20-35); so does a
            // `dyn Iterator[Item = i64]` one.
            let inline = match subs.get(param).and_then(SubstValue::as_type) {
                Some(Type::Existential { assoc_bindings, .. }) => Some(assoc_bindings),
                Some(Type::Dyn { assoc, .. }) => Some(assoc),
                _ => None,
            };
            if let Some(bindings) = inline.filter(|_| new_args.is_empty()) {
                if let Some((_, bound)) = bindings.iter().find(|(n, _)| n == assoc) {
                    return bound.clone();
                }
            }
            if let Some(concrete) = subs.get(param).and_then(SubstValue::as_type) {
                // GAT slice 5: when the receiver resolves to a generic
                // concrete type (`Type::Named`/`Shared`/`Rc`/`Arc`),
                // capture the base name in `param` and the receiver's
                // args in `receiver_args` so the lookup at
                // `resolve_assoc_projections` can key by bare name and
                // build an impl-side substitution. The pre-slice-5 path
                // used `type_display(concrete)` directly, which produced
                // `"Wrapper<String>"` and failed the bare-name lookup.
                let (param_name, captured_recv_args) = match concrete {
                    Type::Named { name, args } => (name.clone(), args.clone()),
                    Type::Shared(name) => (name.clone(), vec![]),
                    Type::Rc(inner) => ("Rc".to_string(), vec![(**inner).clone()]),
                    Type::Arc(inner) => ("Arc".to_string(), vec![(**inner).clone()]),
                    other => (type_display(other), vec![]),
                };
                Type::AssocProjection {
                    param: param_name,
                    assoc: assoc.clone(),
                    args: new_args,
                    receiver_args: captured_recv_args,
                    trait_name: trait_name.clone(),
                }
            } else {
                Type::AssocProjection {
                    param: param.clone(),
                    assoc: assoc.clone(),
                    args: new_args,
                    receiver_args: walked_receiver_args,
                    trait_name: trait_name.clone(),
                }
            }
        }
        // A GENERIC refinement alias (`type NonEmpty[T] = Vec[T] where
        // self.len() > 0`) lowers to `Refinement { name, base: Vec<T> }`,
        // so the use-site args live in the *base*, not in the wrapper. The
        // nominal `name` is identity-only and never substituted; walking
        // `base` is what carries `NonEmpty[Item]`'s `Item` into `Vec<T>`.
        // Without this arm the wrapper fell to `_ => ty.clone()` and the
        // element type stayed the unsubstituted `Vec<T>` — the generic half
        // of B-2026-07-29-26 (the same alias with no `where` clause has no
        // wrapper and substituted fine).
        Type::Refinement { name, base } => Type::Refinement {
            name: name.clone(),
            base: Box::new(substitute_type_params(base, subs)),
        },
        Type::Existential { .. } | Type::Dyn { .. } => {
            map_existential(ty, |t| substitute_type_params(t, subs))
        }
        _ => ty.clone(),
    }
}

/// Replace every `Type::TypeParam(name)` in `params` and `return_type`
/// with a fresh `Type::TypeVar(id)`, allocating ids out of the supplied
/// `next_type_var` counter. Returns the substituted (params, return)
/// alongside both directions of the name↔id mapping. Used by item 131
/// sub-step 2b at generic call sites: each call gets its own fresh
/// metavariables so cross-call collisions are impossible (`id(id(7))`
/// gets `?M0` for outer T and `?M1` for inner T even though both have
/// the spelling `T`). Names appear once in the order they're first
/// encountered; this stability isn't required by callers but keeps
/// diagnostic output deterministic.
pub(super) fn instantiate_signature_with_fresh_vars(
    params: &[Type],
    return_type: &Type,
    next_type_var: &mut u32,
    next_const_var: &mut u32,
) -> InstantiatedSignature {
    fn collect(
        ty: &Type,
        names: &mut Vec<String>,
        seen: &mut HashSet<String>,
        const_names: &mut Vec<String>,
        const_seen: &mut HashSet<String>,
    ) {
        match ty {
            Type::TypeParam(n) if seen.insert(n.clone()) => {
                names.push(n.clone());
            }
            Type::TypeParam(_) => {}
            Type::Tuple(es) => {
                for e in es {
                    collect(e, names, seen, const_names, const_seen);
                }
            }
            Type::Array { element, size } => {
                collect(element, names, seen, const_names, const_seen);
                // Const generics slice 3b: descend into the Array size
                // to gather `ConstArg::ConstParam(n)` names so the
                // signature instantiation mints a fresh `ConstVarId`
                // per unique const-param name.
                if let ConstArg::ConstParam(n) = size {
                    if const_seen.insert(n.clone()) {
                        const_names.push(n.clone());
                    }
                }
            }
            Type::Slice { element, .. } => collect(element, names, seen, const_names, const_seen),
            Type::Ref(i) | Type::MutRef(i) | Type::Weak(i) => {
                collect(i, names, seen, const_names, const_seen)
            }
            Type::Pointer { inner, .. } => collect(inner, names, seen, const_names, const_seen),
            // A generic refinement (`NonEmpty[T]` over `Vec[T]`): its
            // parameters are its base's (B-2026-10-31-14).
            Type::Refinement { base, .. } => collect(base, names, seen, const_names, const_seen),
            Type::Named { args, .. } => {
                for a in args {
                    collect(a, names, seen, const_names, const_seen);
                }
            }
            // Phase 11 Q1: dim params inside shape literals are
            // discovered exactly like Array const params; a `...S`
            // splice name joins the *type*-var pool (its binding value
            // is a whole `Type::Shape`), shared with any bare
            // `TypeParam(S)` occurrence of the same param.
            Type::Shape(dims) => {
                for d in dims {
                    match d {
                        DimArg::Const(ConstArg::ConstParam(n)) if const_seen.insert(n.clone()) => {
                            const_names.push(n.clone());
                        }
                        DimArg::Splice(n) if seen.insert(n.clone()) => {
                            names.push(n.clone());
                        }
                        _ => {}
                    }
                }
            }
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
                for p in params {
                    collect(p, names, seen, const_names, const_seen);
                }
                collect(return_type, names, seen, const_names, const_seen);
            }
            // AssocProjection.param is a String holding the resolved
            // concrete type name; not a TypeParam introduction site.
            // GAT slice 4: the projection's own `args` (the `T` in
            // `F.Mapped[T]`) IS an introduction site — walk it so the
            // outer signature gets fresh vars for nested params.
            // GAT slice 5: `receiver_args` is empty at signature-source
            // lowering time (the parser produces a bare-receiver path),
            // but walking it preserves correctness if a synthesised
            // signature ever carries pre-resolved receiver args.
            Type::AssocProjection {
                args,
                receiver_args,
                ..
            } => {
                for a in args {
                    collect(a, names, seen, const_names, const_seen);
                }
                for a in receiver_args {
                    collect(a, names, seen, const_names, const_seen);
                }
            }
            Type::Existential {
                trait_args: args,
                assoc_bindings: assoc,
                ..
            }
            | Type::Dyn { args, assoc, .. } => {
                for a in args.iter().chain(assoc.iter().map(|(_, t)| t)) {
                    collect(a, names, seen, const_names, const_seen);
                }
            }
            _ => {}
        }
    }
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut const_names: Vec<String> = Vec::new();
    let mut const_seen: HashSet<String> = HashSet::new();
    for p in params {
        collect(p, &mut names, &mut seen, &mut const_names, &mut const_seen);
    }
    collect(
        return_type,
        &mut names,
        &mut seen,
        &mut const_names,
        &mut const_seen,
    );

    let mut name_to_id: HashMap<String, TypeVarId> = HashMap::new();
    let mut id_to_name: HashMap<TypeVarId, String> = HashMap::new();
    for name in &names {
        let id = TypeVarId(*next_type_var);
        *next_type_var += 1;
        name_to_id.insert(name.clone(), id);
        id_to_name.insert(id, name.clone());
    }

    let mut name_to_const_id: HashMap<String, ConstVarId> = HashMap::new();
    let mut const_id_to_name: HashMap<ConstVarId, String> = HashMap::new();
    for name in &const_names {
        let id = ConstVarId(*next_const_var);
        *next_const_var += 1;
        name_to_const_id.insert(name.clone(), id);
        const_id_to_name.insert(id, name.clone());
    }

    fn substitute(
        ty: &Type,
        name_to_id: &HashMap<String, TypeVarId>,
        name_to_const_id: &HashMap<String, ConstVarId>,
    ) -> Type {
        match ty {
            Type::TypeParam(n) => name_to_id
                .get(n)
                .map(|&id| Type::TypeVar(id))
                .unwrap_or_else(|| ty.clone()),
            Type::Tuple(es) => Type::Tuple(
                es.iter()
                    .map(|e| substitute(e, name_to_id, name_to_const_id))
                    .collect(),
            ),
            Type::Array { element, size } => Type::Array {
                element: Box::new(substitute(element, name_to_id, name_to_const_id)),
                size: substitute_const_param_to_var(size, name_to_const_id),
            },
            Type::Shape(dims) => Type::Shape(
                dims.iter()
                    .map(|d| match d {
                        DimArg::Const(c) => {
                            DimArg::Const(substitute_const_param_to_var(c, name_to_const_id))
                        }
                        DimArg::Splice(n) => match name_to_id.get(n) {
                            Some(&id) => DimArg::SpliceVar(id),
                            None => d.clone(),
                        },
                        _ => d.clone(),
                    })
                    .collect(),
            ),
            Type::Slice { element, mutable } => Type::Slice {
                element: Box::new(substitute(element, name_to_id, name_to_const_id)),
                mutable: *mutable,
            },
            Type::Ref(inner) => {
                Type::Ref(Box::new(substitute(inner, name_to_id, name_to_const_id)))
            }
            Type::MutRef(inner) => {
                Type::MutRef(Box::new(substitute(inner, name_to_id, name_to_const_id)))
            }
            Type::Weak(inner) => {
                Type::Weak(Box::new(substitute(inner, name_to_id, name_to_const_id)))
            }
            Type::Pointer { is_mut, inner } => Type::Pointer {
                is_mut: *is_mut,
                inner: Box::new(substitute(inner, name_to_id, name_to_const_id)),
            },
            Type::Refinement { name, base } => Type::Refinement {
                name: name.clone(),
                base: Box::new(substitute(base, name_to_id, name_to_const_id)),
            },
            Type::Named { name, args } => Type::Named {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|a| substitute(a, name_to_id, name_to_const_id))
                    .collect(),
            },
            Type::Function {
                params,
                return_type,
                cross_task,
            } => Type::Function {
                cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
                params: params
                    .iter()
                    .map(|p| substitute(p, name_to_id, name_to_const_id))
                    .collect(),
                return_type: Box::new(substitute(return_type, name_to_id, name_to_const_id)),
            },
            Type::OnceFunction {
                params,
                return_type,
                cross_task,
            } => Type::OnceFunction {
                cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
                params: params
                    .iter()
                    .map(|p| substitute(p, name_to_id, name_to_const_id))
                    .collect(),
                return_type: Box::new(substitute(return_type, name_to_id, name_to_const_id)),
            },
            // GAT slice 4: walk the projection's own type-args so a
            // `F.Mapped[T]` in the signature gets `T` swapped for its
            // fresh `TypeVar`. The outer `param` is a TypeParam name
            // pre-resolution and stays as a String here; the call-site
            // solver re-maps it once `F` itself is bound (the
            // `substitute_type_params` arm in this same file handles
            // that direction post-call-site solve). GAT slice 5:
            // `receiver_args` is empty for parsed signatures; walking
            // it here keeps the structure stable for any synthesised
            // projection that already carries pre-resolved receiver
            // args.
            Type::AssocProjection {
                param,
                assoc,
                args,
                receiver_args,
                trait_name,
            } => Type::AssocProjection {
                param: param.clone(),
                assoc: assoc.clone(),
                args: args
                    .iter()
                    .map(|a| substitute(a, name_to_id, name_to_const_id))
                    .collect(),
                receiver_args: receiver_args
                    .iter()
                    .map(|a| substitute(a, name_to_id, name_to_const_id))
                    .collect(),
                trait_name: trait_name.clone(),
            },
            Type::Existential { .. } | Type::Dyn { .. } => {
                map_existential(ty, |t| substitute(t, name_to_id, name_to_const_id))
            }
            _ => ty.clone(),
        }
    }
    let new_params: Vec<Type> = params
        .iter()
        .map(|p| substitute(p, &name_to_id, &name_to_const_id))
        .collect();
    let new_ret = substitute(return_type, &name_to_id, &name_to_const_id);
    InstantiatedSignature {
        params: new_params,
        return_type: new_ret,
        name_to_id,
        id_to_name,
        name_to_const_id,
        const_id_to_name,
    }
}

/// Result of `instantiate_signature_with_fresh_vars`. Kept as a named
/// struct (slice 3b — fork G1) so the 6-tuple return doesn't accrete
/// positional noise at the caller. Mirrors the slice-2 typechecker-side
/// SubstValue layering: type-side maps for `Type::TypeParam` ↔
/// `Type::TypeVar`, const-side maps for `ConstArg::ConstParam` ↔
/// `ConstArg::ConstVar`.
pub(super) struct InstantiatedSignature {
    pub(super) params: Vec<Type>,
    pub(super) return_type: Type,
    pub(super) name_to_id: HashMap<String, TypeVarId>,
    pub(super) id_to_name: HashMap<TypeVarId, String>,
    #[allow(dead_code)]
    pub(super) name_to_const_id: HashMap<String, ConstVarId>,
    pub(super) const_id_to_name: HashMap<ConstVarId, String>,
}

/// Const generics slice 3c: walk `expr` and substitute any
/// `ExprKind::Identifier(name)` whose `name` is in `subst` with an
/// `Integer(value)` literal. Used by the where-clause discharge
/// engine to inline resolved const-args into the predicate Expr
/// before evaluation. Composite shapes (Tuple / ArrayLiteral) recurse
/// element-wise; non-substitutable shapes (calls, closures, etc.)
/// pass through unchanged — slice 2's `eval_const_expr` rejects them
/// downstream as `NonConstShape`.
pub(super) fn substitute_const_idents_in_expr(expr: &Expr, subst: &HashMap<String, i64>) -> Expr {
    let new_kind = match &expr.kind {
        ExprKind::Identifier(name) => match subst.get(name) {
            Some(&value) => ExprKind::Integer(value.into(), None),
            None => expr.kind.clone(),
        },
        ExprKind::Unary { op, operand } => ExprKind::Unary {
            op: op.clone(),
            operand: Box::new(substitute_const_idents_in_expr(operand, subst)),
        },
        ExprKind::Binary { op, left, right } => ExprKind::Binary {
            op: op.clone(),
            left: Box::new(substitute_const_idents_in_expr(left, subst)),
            right: Box::new(substitute_const_idents_in_expr(right, subst)),
        },
        ExprKind::Tuple(elems) => ExprKind::Tuple(
            elems
                .iter()
                .map(|e| substitute_const_idents_in_expr(e, subst))
                .collect(),
        ),
        ExprKind::ArrayLiteral(elems) => ExprKind::ArrayLiteral(
            elems
                .iter()
                .map(|e| substitute_const_idents_in_expr(e, subst))
                .collect(),
        ),
        _ => expr.kind.clone(),
    };
    Expr {
        id: crate::ids::NodeId::DUMMY,
        kind: new_kind,
        span: expr.span,
    }
}

/// Convert an `Expr` parsed in value position back to a `TypeExpr` when
/// the expression actually denotes a type. Used by the layout-query
/// intrinsic intercept (`size_of[T]()` / `align_of[T]()`) where the
/// parser produces `Call { callee: Index { Ident, T_expr } }` for the
/// single-arg shape because `lookahead_generic_args_call` requires a
/// top-level comma to disambiguate from `arr[i]()`. Returns `None` for
/// expression shapes that don't denote a type (literals, calls, binary
/// ops, etc.) — the caller emits a focused diagnostic in that branch.
pub(super) fn expr_as_type_expr(expr: &Expr) -> Option<TypeExpr> {
    match &expr.kind {
        ExprKind::Identifier(name) => Some(TypeExpr {
            kind: TypeKind::Path(PathExpr {
                segments: vec![name.clone()],
                generic_args: None,
                effect_args: None,
                span: expr.span,
            }),
            span: expr.span,
        }),
        ExprKind::Path {
            segments,
            generic_args,
        } => Some(TypeExpr {
            kind: TypeKind::Path(PathExpr {
                segments: segments.clone(),
                generic_args: generic_args.clone(),
                effect_args: None,
                span: expr.span,
            }),
            span: expr.span,
        }),
        _ => None,
    }
}

/// Slice 1c / 3c: recognize a literal const-arg expression shape at a
/// call-site bracket position. Integer / bool / char literals plus
/// `Unary { Neg, Integer }` (negative-integer literals) qualify.
pub(super) fn is_literal_const_arg_expr(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Integer(_, _)
        | ExprKind::Bool(_)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_) => true,
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => matches!(operand.kind, ExprKind::Integer(_, _)),
        _ => false,
    }
}

/// Extract a literal integer / bool / char value from an `Expr` and
/// coerce to `i64` for the `ConstArg::Literal` shape. Used by the
/// slice-1c explicit-generic-args pre-binding at call sites.
/// Negative-integer literals (`-1`) parse as `Unary { Neg,
/// Integer(1) }`; recover the literal value here for the
/// `f[-1]()` call shape.
pub(super) fn const_value_from_literal(expr: &Expr) -> Option<i64> {
    match &expr.kind {
        ExprKind::Integer(n, _) => Some(narrow_literal_to_i64(*n)),
        ExprKind::Bool(b) => Some(*b as i64),
        ExprKind::CharLit(c) => Some(*c as i64),
        ExprKind::ByteLit(b) => Some(i64::from(*b)),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => {
            if let ExprKind::Integer(n, _) = &operand.kind {
                Some((-*n).try_into().unwrap())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Replace `ConstArg::ConstParam(name)` with `ConstArg::ConstVar(id)`
/// for every name in the substitution map. Used by signature
/// instantiation at call sites (slice 3b).
fn substitute_const_param_to_var(
    arg: &ConstArg,
    name_to_const_id: &HashMap<String, ConstVarId>,
) -> ConstArg {
    match arg {
        ConstArg::ConstParam(name) => match name_to_const_id.get(name) {
            Some(&id) => ConstArg::ConstVar(id),
            None => arg.clone(),
        },
        _ => arg.clone(),
    }
}

/// Walk `ty` and replace every `Type::TypeVar(id)` with the
/// substitution recorded for `id` in `substitutions`, recursively
/// resolving chains. Unresolved TypeVars are converted back to
/// `Type::TypeParam(original_name)` via `id_to_name` so the existing
/// `find_unbound_type_param` (slice 2a) detects them at the consuming
/// context. Each substitution result is itself recursively resolved so
/// `?M0 → ?M1 → i32` collapses to `i32`.
/// Whether binding `id` to `ty` would make a type that contains itself:
/// `id` is reached from `ty` through the substitutions. Walked with a
/// visited set, so a cycle already present cannot loop it (FX1).
pub(super) fn occurs_in(
    id: TypeVarId,
    ty: &Type,
    substitutions: &FxHashMap<TypeVarId, Type>,
) -> bool {
    let mut stack = Vec::new();
    super::exprs::type_var_ids(ty, &mut stack);
    let mut seen: HashSet<TypeVarId> = HashSet::new();
    while let Some(v) = stack.pop() {
        if v == id {
            return true;
        }
        if seen.insert(v) {
            if let Some(t) = substitutions.get(&v) {
                super::exprs::type_var_ids(t, &mut stack);
            }
        }
    }
    false
}

/// How deep `resolve_type_vars` may follow variables into their bindings
/// before it gives up with `Type::Error` rather than overflow the stack on a
/// cyclic substitution: no shape of program may crash `check` (FX1). Far
/// beyond any type a program writes.
const RESOLVE_DEPTH_LIMIT: u32 = 2048;

thread_local! {
    static RESOLVE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(super) fn resolve_type_vars(
    ty: &Type,
    substitutions: &FxHashMap<TypeVarId, Type>,
    id_to_name: &HashMap<TypeVarId, String>,
    const_substitutions: &FxHashMap<ConstVarId, ConstArg>,
    const_id_to_name: &HashMap<ConstVarId, String>,
) -> Type {
    let recur = |t: &Type| {
        resolve_type_vars(
            t,
            substitutions,
            id_to_name,
            const_substitutions,
            const_id_to_name,
        )
    };
    match ty {
        Type::TypeVar(id) => {
            if let Some(resolved) = substitutions.get(id) {
                // A chain of variables bound to variables is followed in a
                // loop, so its length costs no depth: one function of 684
                // unannotated integer statements links a chain longer than
                // the limit, and it was taken for a cycle (B-2026-12-03-83).
                // A variable met twice is a cycle.
                let mut resolved = resolved;
                let mut seen: HashSet<TypeVarId> = HashSet::new();
                seen.insert(*id);
                while let Type::TypeVar(next) = resolved {
                    let Some(t) = substitutions.get(next) else {
                        break;
                    };
                    if !seen.insert(*next) {
                        return Type::Error;
                    }
                    resolved = t;
                }
                let depth = RESOLVE_DEPTH.with(|d| {
                    d.set(d.get() + 1);
                    d.get()
                });
                let out = if depth > RESOLVE_DEPTH_LIMIT {
                    Type::Error
                } else {
                    recur(resolved)
                };
                RESOLVE_DEPTH.with(|d| d.set(d.get() - 1));
                out
            } else if let Some(name) = id_to_name.get(id) {
                Type::TypeParam(name.clone())
            } else {
                ty.clone()
            }
        }
        Type::Tuple(es) => Type::Tuple(es.iter().map(&recur).collect()),
        Type::Array { element, size } => Type::Array {
            element: Box::new(recur(element)),
            size: resolve_const_arg(size, const_substitutions, const_id_to_name),
        },
        // Phase 11 Q1: resolve dims; a `?`-weak binding resolves to
        // `Dynamic` (design.md degradation rule); a bound splice var
        // expands its dim list inline.
        Type::Shape(dims) => {
            let mut out: Vec<DimArg> = Vec::new();
            for d in dims {
                match d {
                    DimArg::Const(c) => {
                        match resolve_const_arg(c, const_substitutions, const_id_to_name) {
                            ConstArg::DynamicDim => out.push(DimArg::Dynamic),
                            other => out.push(DimArg::Const(other)),
                        }
                    }
                    DimArg::Dynamic => out.push(DimArg::Dynamic),
                    DimArg::Splice(n) => out.push(DimArg::Splice(n.clone())),
                    DimArg::SpliceVar(id) => {
                        if let Some(bound) = substitutions.get(id) {
                            match recur(bound) {
                                Type::Shape(inner) => out.extend(inner),
                                // A splice var bound to a non-shape —
                                // malformed; keep the var for the
                                // assignability layer to surface.
                                _ => out.push(DimArg::SpliceVar(*id)),
                            }
                        } else if let Some(name) = id_to_name.get(id) {
                            out.push(DimArg::Splice(name.clone()));
                        } else {
                            out.push(DimArg::SpliceVar(*id));
                        }
                    }
                }
            }
            Type::Shape(out)
        }
        Type::Slice { element, mutable } => Type::Slice {
            element: Box::new(recur(element)),
            mutable: *mutable,
        },
        Type::Ref(inner) => Type::Ref(Box::new(recur(inner))),
        Type::MutRef(inner) => Type::MutRef(Box::new(recur(inner))),
        Type::Weak(inner) => Type::Weak(Box::new(recur(inner))),
        Type::Pointer { is_mut, inner } => Type::Pointer {
            is_mut: *is_mut,
            inner: Box::new(recur(inner)),
        },
        Type::Refinement { name, base } => Type::Refinement {
            name: name.clone(),
            base: Box::new(recur(base)),
        },
        Type::Named { name, args } => Type::Named {
            name: name.clone(),
            args: args.iter().map(&recur).collect(),
        },
        Type::Function {
            params,
            return_type,
            cross_task,
        } => Type::Function {
            cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
            params: params.iter().map(&recur).collect(),
            return_type: Box::new(recur(return_type)),
        },
        Type::OnceFunction {
            params,
            return_type,
            cross_task,
        } => Type::OnceFunction {
            cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
            params: params.iter().map(&recur).collect(),
            return_type: Box::new(recur(return_type)),
        },
        Type::Existential { .. } | Type::Dyn { .. } => map_existential(ty, recur),
        _ => ty.clone(),
    }
}

/// Const-arg analog of `resolve_type_vars` for the `Type::Array.size`
/// position. `ConstVar(id)` resolves via `const_substitutions`;
/// unresolved vars convert back to `ConstParam(name)` via
/// `const_id_to_name` so `check_unsolved_const_param` (slice 3b
/// sub-step h) detects them at the consuming context. `Literal` and
/// `ConstParam` pass through unchanged.
pub(super) fn resolve_const_arg(
    arg: &ConstArg,
    const_substitutions: &FxHashMap<ConstVarId, ConstArg>,
    const_id_to_name: &HashMap<ConstVarId, String>,
) -> ConstArg {
    match arg {
        ConstArg::ConstVar(id) => {
            if let Some(resolved) = const_substitutions.get(id) {
                resolve_const_arg(resolved, const_substitutions, const_id_to_name)
            } else if let Some(name) = const_id_to_name.get(id) {
                ConstArg::ConstParam(name.clone())
            } else {
                arg.clone()
            }
        }
        _ => arg.clone(),
    }
}

/// [`resolve_type_var_top`] of the variable `id`, repointing every variable
/// on the way at the chain's last one, as a union-find `find` compresses
/// its path. A function of a few thousand unannotated integer statements
/// links one chain through all of them, and walking it from each literal's
/// variable made the check quadratic (B-2026-12-03-83). The last variable
/// stands for the same type, so nothing a binding means changes.
pub(super) fn resolve_var_compressing(
    id: TypeVarId,
    substitutions: &mut FxHashMap<TypeVarId, Type>,
) -> Type {
    let mut path = Vec::new();
    let mut seen: HashSet<TypeVarId> = HashSet::new();
    let mut last = id;
    while let Some(Type::TypeVar(next)) = substitutions.get(&last) {
        if !seen.insert(last) {
            break;
        }
        path.push(last);
        last = *next;
    }
    // Every variable before the one that points at `last` jumps to it.
    if path.len() > 1 {
        for v in &path[..path.len() - 1] {
            substitutions.insert(*v, Type::TypeVar(last));
        }
    }
    match substitutions.get(&last) {
        Some(t) => resolve_type_var_top(t, substitutions),
        None => Type::TypeVar(last),
    }
}

/// Resolve only the top-level `Type::TypeVar(id)` chain — leaves
/// nested TypeVars in compound types untouched. Used by `unify_types`
/// to peel one level of indirection before structurally comparing.
/// Compress the substitution chain of every variable in `ty`
/// (B-2026-12-04-75): resolving a closure's type at each call otherwise
/// walks a literal-variable chain linked through every earlier call.
pub(super) fn compress_vars_in(ty: &Type, substitutions: &mut FxHashMap<TypeVarId, Type>) {
    match ty {
        Type::TypeVar(id) => {
            resolve_var_compressing(*id, substitutions);
        }
        Type::Tuple(es) => es.iter().for_each(|e| compress_vars_in(e, substitutions)),
        Type::Array { element, .. } => compress_vars_in(element, substitutions),
        Type::Slice { element, .. } => compress_vars_in(element, substitutions),
        Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => {
            compress_vars_in(inner, substitutions)
        }
        Type::Pointer { inner, .. } => compress_vars_in(inner, substitutions),
        Type::Refinement { base, .. } => compress_vars_in(base, substitutions),
        Type::Named { args, .. } => args.iter().for_each(|a| compress_vars_in(a, substitutions)),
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
            params
                .iter()
                .for_each(|p| compress_vars_in(p, substitutions));
            compress_vars_in(return_type, substitutions);
        }
        _ => {}
    }
}

pub(super) fn resolve_type_var_top(ty: &Type, substitutions: &FxHashMap<TypeVarId, Type>) -> Type {
    match ty {
        Type::TypeVar(_) => {
            // In a loop, as `resolve_type_vars` follows a chain: a long one
            // must not take a frame per link (B-2026-12-03-83). A cycle,
            // which `occurs_in` keeps out, ends at its first repeat.
            let mut at = ty;
            let mut seen: HashSet<TypeVarId> = HashSet::new();
            while let Type::TypeVar(id) = at {
                match substitutions.get(id) {
                    Some(t) if seen.insert(*id) => at = t,
                    _ => break,
                }
            }
            at.clone()
        }
        _ => ty.clone(),
    }
}

/// Structural unification with substitution side-effects. When either
/// side is an unresolved `TypeVar`, record the binding and return
/// success; otherwise recurse structurally on compound types
/// (tuple/named/function/array/slice/ref/etc) and fall through to
/// `types_compatible` for terminal cases. Symmetric: order of `a`/`b`
/// doesn't change the result, except that the chosen substitution
/// always points the unresolved TypeVar at its sibling. Returns false
/// if the structural shapes don't match (caller's `check_assignable`
/// pass surfaces the diagnostic; this function is silent so a single
/// shape mismatch at depth doesn't poison higher-level recovery).
pub(super) fn unify_types(
    a: &Type,
    b: &Type,
    substitutions: &mut FxHashMap<TypeVarId, Type>,
    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
) -> bool {
    // Never-as-bottom, order-independent metavar binding. A metavar
    // tentatively bound to `Never` (a diverging argument — `panic()` /
    // `todo()` / `unreachable()`) must yield to a concrete constraint from
    // a sibling argument *regardless of argument order*, and a `Never`
    // constraint must never demote a concrete binding. Inspect the RAW
    // top-level metavar here, BEFORE `resolve_type_var_top` collapses a
    // `Never`-bound var to `Never` and loses its id (the order bug:
    // `pick(panic(), 42)` bound `T = Never` from arg 0, then `42` met an
    // already-resolved `Never` and could not upgrade it). design.md § Type
    // Inference — `Never` is the bottom type, `LUB(Never, T) = T`. An
    // all-`Never` metavar stays bound to `Never` (the all-diverging case,
    // e.g. `pick(panic(), panic())`). See [`unify_type_var`].
    match (a, b) {
        (Type::TypeVar(id_a), Type::TypeVar(id_b)) if id_a == id_b => return true,
        (Type::TypeVar(id), other) | (other, Type::TypeVar(id)) => {
            return unify_type_var(*id, other, substitutions, const_substitutions);
        }
        _ => {}
    }
    let a = resolve_type_var_top(a, substitutions);
    let b = resolve_type_var_top(b, substitutions);
    match (&a, &b) {
        // Top-level metavars are intercepted by the raw pre-match above, so
        // these arms only fire for a var surfaced by resolving a non-var
        // input (defensive; normally unreachable).
        (Type::TypeVar(id_a), Type::TypeVar(id_b)) if id_a == id_b => true,
        (Type::TypeVar(id), _) => {
            if occurs_in(*id, &b, substitutions) {
                return false;
            }
            substitutions.insert(*id, b.clone());
            true
        }
        (_, Type::TypeVar(id)) => {
            if occurs_in(*id, &a, substitutions) {
                return false;
            }
            substitutions.insert(*id, a.clone());
            true
        }
        (Type::Error, _) | (_, Type::Error) => true,
        (Type::Tuple(as_), Type::Tuple(bs)) if as_.len() == bs.len() => as_
            .iter()
            .zip(bs.iter())
            .all(|(x, y)| unify_types(x, y, substitutions, const_substitutions)),
        (Type::Refinement { name: an, base: ab }, Type::Refinement { name: bn, base: bb })
            if an == bn =>
        {
            unify_types(ab, bb, substitutions, const_substitutions)
        }
        (Type::Named { name: an, args: aa }, Type::Named { name: bn, args: bb })
            if an == bn && aa.len() == bb.len() =>
        {
            aa.iter()
                .zip(bb.iter())
                .all(|(x, y)| unify_types(x, y, substitutions, const_substitutions))
        }
        // `Map[K, V]` against `Map[K, V, H]`: the one that names no hasher
        // has the default (B-2026-10-25-31).
        (Type::Named { name: an, args: aa }, Type::Named { name: bn, args: bb })
            if an == bn && super::types::hasher_padded(an, aa, bb).is_some() =>
        {
            let (aa, bb) = super::types::hasher_padded(an, aa, bb).unwrap();
            aa.iter()
                .zip(bb.iter())
                .all(|(x, y)| unify_types(x, y, substitutions, const_substitutions))
        }
        (
            Type::Dyn {
                trait_name: at,
                args: aa,
                assoc: ab,
                cross_task: ac,
                ..
            },
            Type::Dyn {
                trait_name: bt,
                args: ba,
                assoc: bb,
                cross_task: bc,
                ..
            },
        ) if at == bt && ac == bc && aa.len() == ba.len() && ab.len() == bb.len() => aa
            .iter()
            .zip(ba.iter())
            .chain(ab.iter().map(|(_, t)| t).zip(bb.iter().map(|(_, t)| t)))
            .all(|(x, y)| unify_types(x, y, substitutions, const_substitutions)),
        (Type::Ref(x), Type::Ref(y))
        | (Type::MutRef(x), Type::MutRef(y))
        | (Type::Weak(x), Type::Weak(y)) => unify_types(x, y, substitutions, const_substitutions),
        // Owned-to-mut-ref coercion at call boundaries (slice 8ag): when
        // the slot is `mut ref T` and the source is an owned `T`, bind
        // the inner type-param against the owned source so generic
        // resolution pins `T`. Mirrors the type-level coercion arm in
        // `is_subtype` / `types_compatible`; the `mut` call-site marker
        // is enforced separately by `check_call_site_marker`. The
        // `Ref`/`MutRef`/`Weak` exclusion preserves the identity arms
        // above (already handled by direct matches) and rejects the
        // loss-of-mutability cross.
        (Type::MutRef(x), y) if !matches!(y, Type::Ref(_) | Type::MutRef(_) | Type::Weak(_)) => {
            unify_types(x, y, substitutions, const_substitutions)
        }
        // Owned-to-ref coercion at call boundaries: a `ref T` slot called
        // with an owned `T` source (the ubiquitous borrow-of-owned form,
        // `fn f(v: ref Vec[U]); f(myvec)`) must bind the inner type-param
        // against the owned source so generic resolution pins `U`. The
        // `(Ref, Ref)` identity arm above already covers a borrowed source;
        // without THIS arm an owned arg falls through to `types_compatible`,
        // which checks assignability but binds no metavar — so `U` stayed
        // unsolved and two element-type instantiations of `f[U](v: ref
        // Vec[U])` collided into one codegen monomorph (B-2026-07-02-41).
        // Mirrors the `MutRef`-coercion arm directly above; the borrow-mode
        // legality itself is enforced separately at the assignability layer.
        (Type::Ref(x), y) if !matches!(y, Type::Ref(_) | Type::MutRef(_) | Type::Weak(_)) => {
            unify_types(x, y, substitutions, const_substitutions)
        }
        // Raw pointers — `*const T` / `*mut T` per design.md § Raw
        // pointers. Mutability is part of the shape; `*const T` does
        // *not* unify with `*mut T` (slot constness asymmetry — the
        // strict-provenance `as`-cast rejections at line 511 slice 1
        // already steer users to the dedicated `ptr.with_addr` /
        // `ptr.with_addr_mut` pair when they need to change constness).
        (
            Type::Pointer {
                is_mut: xm,
                inner: xi,
            },
            Type::Pointer {
                is_mut: ym,
                inner: yi,
            },
        ) if xm == ym => unify_types(xi, yi, substitutions, const_substitutions),
        (
            Type::Array {
                element: xe,
                size: xs,
            },
            Type::Array {
                element: ye,
                size: ys,
            },
        ) => {
            // Const generics slice 3b: route the size comparison
            // through `unify_const_args` so `ConstArg::ConstVar` can
            // bind during call-site inference.
            unify_const_args(xs, ys, const_substitutions)
                && unify_types(xe, ye, substitutions, const_substitutions)
        }
        // Phase 11 Q1: shape-vs-shape unification (dim binding, `?`
        // weak dims, `...S` splice splitting). design.md § Numerical
        // Types > Generic dims with relations / Dynamic-dim unification.
        (Type::Shape(xd), Type::Shape(yd)) => {
            unify_shapes(xd, yd, substitutions, const_substitutions)
        }
        (
            Type::Slice {
                element: xe,
                mutable: xm,
            },
            Type::Slice {
                element: ye,
                mutable: ym,
            },
        ) if xm == ym => unify_types(xe, ye, substitutions, const_substitutions),
        (
            Type::Function {
                params: xp,
                return_type: xr,
                ..
            },
            Type::Function {
                params: yp,
                return_type: yr,
                ..
            },
        ) if xp.len() == yp.len() => {
            xp.iter()
                .zip(yp.iter())
                .all(|(x, y)| unify_fn_param(x, y, substitutions, const_substitutions))
                && unify_types(xr, yr, substitutions, const_substitutions)
        }
        (
            Type::OnceFunction {
                params: xp,
                return_type: xr,
                ..
            },
            Type::OnceFunction {
                params: yp,
                return_type: yr,
                ..
            },
        ) if xp.len() == yp.len() => {
            xp.iter()
                .zip(yp.iter())
                .all(|(x, y)| unify_fn_param(x, y, substitutions, const_substitutions))
                && unify_types(xr, yr, substitutions, const_substitutions)
        }
        // `Fn → OnceFn` cross arm — propagates type-var substitutions
        // across the upward-subtyping path that `is_subtype` accepts.
        // Without this, a `Fn() -> i64` value passed where the slot is
        // `OnceFn() -> T` falls through to `types_compatible`, which
        // has no Fn↔OnceFn cross arm and returns false — but
        // `check_assignable`'s subtyping fallback then accepts the
        // value without ever binding `T = i64`, silently widening the
        // type when the slot's `T` was already pinned from the LHS
        // annotation. The symmetric pair mirrors the existing arms'
        // direction-agnostic structure; the subtyping invariant
        // (Fn-supplied to OnceFn-slot is OK, reverse is rejected) is
        // enforced by `is_subtype` at the assignability layer.
        (
            Type::OnceFunction {
                params: xp,
                return_type: xr,
                ..
            },
            Type::Function {
                params: yp,
                return_type: yr,
                ..
            },
        )
        | (
            Type::Function {
                params: xp,
                return_type: xr,
                ..
            },
            Type::OnceFunction {
                params: yp,
                return_type: yr,
                ..
            },
        ) if xp.len() == yp.len() => {
            xp.iter()
                .zip(yp.iter())
                .all(|(x, y)| unify_fn_param(x, y, substitutions, const_substitutions))
                && unify_types(xr, yr, substitutions, const_substitutions)
        }
        // Terminal / cross-shape cases handled by the existing
        // structural compatibility check (covers integer-coercion,
        // never, slice/vec coercions, etc).
        _ => types_compatible(&a, &b),
    }
}

/// One parameter of two function types. core-semantics.md §5.10 and §4.1:
/// a lent `Copy` value reads as the value, so a `ref ?V` parameter against
/// an `i64` one binds `?V = i64`; `check_assignable` then accepts the pair
/// (`copy_params_agree`). Scalars and tuples of them only, since nothing
/// here can see a user type's `Copy` impl (B-2026-10-20-13).
fn unify_fn_param(
    x: &Type,
    y: &Type,
    substitutions: &mut FxHashMap<TypeVarId, Type>,
    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
) -> bool {
    if unify_types(x, y, substitutions, const_substitutions) {
        return true;
    }
    fn scalar(t: &Type) -> bool {
        match t {
            Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char => true,
            Type::Tuple(ts) => !ts.is_empty() && ts.iter().all(scalar),
            _ => false,
        }
    }
    match (x, y) {
        (Type::Ref(inner), other) | (other, Type::Ref(inner)) if scalar(other) => {
            unify_types(inner, other, substitutions, const_substitutions)
        }
        // A function whose parameter borrows may fill a slot that hands the
        // value over (`|s: ref String|` for `OnceFn(own T) -> U`), as an impl
        // may take a parameter in a weaker mode than its trait (core-semantics
        // §4.7); `is_subtype` accepts the pair. Binding through the borrow
        // solves `T`, and so the slot's return (B-2026-10-29-44).
        (other, Type::Ref(inner))
            if !matches!(other, Type::Ref(_) | Type::MutRef(_) | Type::Weak(_)) =>
        {
            unify_types(inner, other, substitutions, const_substitutions)
        }
        _ => false,
    }
}

/// Bind a top-level metavar `id` against `other`, treating `Type::Never`
/// as the bottom type so inference is order-independent (design.md § Type
/// Inference). Rules, given the var's current binding:
///   * **unbound** → bind to `other` (including `Never`; an all-`Never`
///     metavar stays `Never` — `id(panic())` / `pick(panic(), panic())`).
///   * **bound to `Never`, `other` concrete** → *upgrade* to `other`. This
///     is the order-independence fix: a diverging argument no longer pins
///     the var below a concrete sibling (`pick(panic(), 42) : i64`).
///   * **`other` is `Never`** → keep the existing binding (a `Never`
///     constraint never demotes a concrete one — `pick(42, panic()) : i64`).
///   * **both concrete** → unify them structurally (an honest mismatch
///     still returns `false`).
///
/// `Error` is excluded from the upgrade so error-poisoning stays inert.
fn unify_type_var(
    id: TypeVarId,
    other: &Type,
    substitutions: &mut FxHashMap<TypeVarId, Type>,
    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
) -> bool {
    // Compress both chains first: repeated calls against one closure
    // link a literal-variable chain through every call, and resolving
    // it from the head each time is quadratic (B-2026-12-04-75).
    resolve_var_compressing(id, substitutions);
    if let Type::TypeVar(o) = other {
        resolve_var_compressing(*o, substitutions);
    }
    let other = resolve_type_var_top(other, substitutions);
    if other == Type::TypeVar(id) {
        return true;
    }
    match substitutions.get(&id).cloned() {
        // A literal variable stays the root of what it joins, so it can
        // still take its default, and takes only a number (B-2026-11-07-3).
        // `Never` (a diverging sibling) and `Error` decide nothing.
        None if literal_var_kind(id).is_some() => {
            let kind = literal_var_kind(id).unwrap_or(LiteralKind::Int);
            match &other {
                Type::Never | Type::Error => true,
                Type::TypeVar(o) => match literal_var_kind(*o) {
                    Some(k) if k != kind => false,
                    Some(_) => {
                        substitutions.insert(id, other);
                        true
                    }
                    None => {
                        substitutions.insert(*o, Type::TypeVar(id));
                        true
                    }
                },
                t if literal_takes(kind, t) => {
                    substitutions.insert(id, other);
                    true
                }
                _ => false,
            }
        }
        // A variable never takes a type that contains it: `?T = Option[?T]`
        // is an infinite type, which every later walk of it would follow
        // forever (FX1). It is a mismatch.
        None if occurs_in(id, &other, substitutions) => false,
        None => {
            substitutions.insert(id, other);
            true
        }
        Some(cur) => {
            let cur = resolve_type_var_top(&cur, substitutions);
            if cur == Type::Never && other != Type::Never && other != Type::Error {
                if occurs_in(id, &other, substitutions) {
                    return false;
                }
                substitutions.insert(id, other);
                true
            } else if other == Type::Never {
                true
            } else {
                unify_types(&cur, &other, substitutions, const_substitutions)
            }
        }
    }
}

/// Const-arg unification (const generics slice 3b — fork G1). Mirrors
/// `unify_types` with `(ConstVar, other)` bind-and-succeed semantics.
/// `Literal`/`Literal` requires equality; `ConstParam`/`ConstParam`
/// requires name equality (post-instantiation these should be rare —
/// the inference solver substitutes `ConstParam` → `ConstVar` at
/// signature minting). Returns false on incompatible shapes; the
/// caller surfaces the diagnostic.
/// Shape-vs-shape unification (Phase 11 Q1). Without a splice, the dim
/// lists must agree position-wise: `?` unifies with anything (weak),
/// dim params bind through `unify_const_args`. With exactly one `...S`
/// splice on a side, the other side's dims split into prefix / middle /
/// suffix around it — prefix and suffix unify position-wise and the
/// middle binds to the splice's metavar as a whole `Type::Shape`. Two
/// same-position splices unify their surroundings (the body-side
/// `[...S, N, M]` vs `[...S, M, N]` case). Lowering enforces "at most
/// one splice per literal", so the splits are unambiguous.
fn unify_shapes(
    x: &[DimArg],
    y: &[DimArg],
    substitutions: &mut FxHashMap<TypeVarId, Type>,
    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
) -> bool {
    fn splice_pos(dims: &[DimArg]) -> Option<usize> {
        dims.iter()
            .position(|d| matches!(d, DimArg::Splice(_) | DimArg::SpliceVar(_)))
    }
    fn unify_dim(
        a: &DimArg,
        b: &DimArg,
        const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
    ) -> bool {
        let to_const = |d: &DimArg| -> ConstArg {
            match d {
                DimArg::Const(c) => c.clone(),
                DimArg::Dynamic => ConstArg::DynamicDim,
                // Splices are handled by the caller's split; reaching
                // here means a malformed pairing — be permissive and
                // let the assignability layer report.
                DimArg::Splice(_) | DimArg::SpliceVar(_) => ConstArg::DynamicDim,
            }
        };
        unify_const_args(&to_const(a), &to_const(b), const_substitutions)
    }

    match (splice_pos(x), splice_pos(y)) {
        (None, None) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(a, b)| unify_dim(a, b, const_substitutions))
        }
        (Some(i), None) => unify_spliced(x, i, y, substitutions, const_substitutions),
        (None, Some(j)) => unify_spliced(y, j, x, substitutions, const_substitutions),
        (Some(i), Some(j)) => {
            // Both sides carry a splice: require structural agreement —
            // same prefix/suffix arity, splices unify with each other.
            if i != j || x.len() != y.len() {
                return false;
            }
            for (k, (a, b)) in x.iter().zip(y.iter()).enumerate() {
                if k == i {
                    match (a, b) {
                        (DimArg::Splice(na), DimArg::Splice(nb)) if na == nb => {}
                        (DimArg::SpliceVar(ia), DimArg::SpliceVar(ib)) if ia == ib => {}
                        (DimArg::SpliceVar(id), DimArg::Splice(n))
                        | (DimArg::Splice(n), DimArg::SpliceVar(id)) => {
                            if !unify_types(
                                &Type::TypeVar(*id),
                                &Type::Shape(vec![DimArg::Splice(n.clone())]),
                                substitutions,
                                const_substitutions,
                            ) {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                } else if !unify_dim(a, b, const_substitutions) {
                    return false;
                }
            }
            true
        }
    }
}

/// Helper for `unify_shapes`: `spliced` contains exactly one splice at
/// `pos`; `concrete` has none. Splits `concrete` around the splice and
/// binds the middle.
fn unify_spliced(
    spliced: &[DimArg],
    pos: usize,
    concrete: &[DimArg],
    substitutions: &mut FxHashMap<TypeVarId, Type>,
    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
) -> bool {
    let pre = &spliced[..pos];
    let post = &spliced[pos + 1..];
    if concrete.len() < pre.len() + post.len() {
        return false;
    }
    let mid_end = concrete.len() - post.len();
    let (c_pre, rest) = concrete.split_at(pre.len());
    let (c_mid, c_post) = rest.split_at(mid_end - pre.len());
    let pairwise = |xs: &[DimArg],
                    ys: &[DimArg],
                    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>|
     -> bool {
        xs.iter().zip(ys.iter()).all(|(a, b)| {
            let to_const = |d: &DimArg| match d {
                DimArg::Const(c) => c.clone(),
                _ => ConstArg::DynamicDim,
            };
            unify_const_args(&to_const(a), &to_const(b), const_substitutions)
        })
    };
    if !pairwise(pre, c_pre, const_substitutions) || !pairwise(post, c_post, const_substitutions) {
        return false;
    }
    match &spliced[pos] {
        DimArg::SpliceVar(id) => unify_types(
            &Type::TypeVar(*id),
            &Type::Shape(c_mid.to_vec()),
            substitutions,
            const_substitutions,
        ),
        // An un-instantiated `Splice(name)` (body-side checking) binds
        // nothing — accept iff the middle is exactly the same splice,
        // which the (Some, Some) arm already covers; a concrete middle
        // against a bare named splice is permissive here and reported
        // (if genuinely wrong) by the assignability layer.
        DimArg::Splice(_) => true,
        _ => unreachable!("unify_spliced called without a splice at pos"),
    }
}

pub(super) fn unify_const_args(
    a: &ConstArg,
    b: &ConstArg,
    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
) -> bool {
    // Phase 11 Q1: `DynamicDim` is a *weak* binding (the `?` dynamic
    // dim) — inspect raw top-level vars before chain resolution so a
    // concrete sibling constraint can upgrade a `?`-bound var without
    // losing its id (the same order-independence rule as
    // Never-as-bottom for type metavars).
    match (a, b) {
        (ConstArg::ConstVar(id_a), ConstArg::ConstVar(id_b)) if id_a == id_b => return true,
        (ConstArg::ConstVar(id), other) | (other, ConstArg::ConstVar(id)) => {
            return unify_const_var(*id, other, const_substitutions);
        }
        _ => {}
    }
    let a = resolve_const_var_top(a, const_substitutions);
    let b = resolve_const_var_top(b, const_substitutions);
    match (&a, &b) {
        (ConstArg::ConstVar(id_a), ConstArg::ConstVar(id_b)) if id_a == id_b => true,
        (ConstArg::ConstVar(id), _) => {
            const_substitutions.insert(*id, b.clone());
            true
        }
        (_, ConstArg::ConstVar(id)) => {
            const_substitutions.insert(*id, a.clone());
            true
        }
        // `?` unifies with any dim (design.md § Dynamic-dim
        // unification); degradation is handled at resolution.
        (ConstArg::DynamicDim, _) | (_, ConstArg::DynamicDim) => true,
        (ConstArg::Literal(x), ConstArg::Literal(y)) => x == y,
        (ConstArg::ConstParam(name_a), ConstArg::ConstParam(name_b)) => name_a == name_b,
        _ => false,
    }
}

/// Bind / upgrade a const metavariable against `other`, treating an
/// existing `DynamicDim` binding as weak: a concrete constraint
/// replaces it, a second `?` leaves it, and a concrete existing
/// binding is re-unified (never demoted). Mirrors `unify_type_var`'s
/// Never-as-bottom handling on the const substrate.
fn unify_const_var(
    id: ConstVarId,
    other: &ConstArg,
    const_substitutions: &mut FxHashMap<ConstVarId, ConstArg>,
) -> bool {
    let other_resolved = resolve_const_var_top(other, const_substitutions);
    match const_substitutions.get(&id).cloned() {
        None => {
            // Avoid binding a var to itself through an alias chain.
            if let ConstArg::ConstVar(other_id) = other_resolved {
                if other_id == id {
                    return true;
                }
            }
            const_substitutions.insert(id, other_resolved);
            true
        }
        Some(ConstArg::DynamicDim) => {
            if !matches!(other_resolved, ConstArg::DynamicDim) {
                const_substitutions.insert(id, other_resolved);
            }
            true
        }
        Some(bound) => unify_const_args(&bound, &other_resolved, const_substitutions),
    }
}

/// One-step resolution of `ConstArg::ConstVar(id)` against the
/// substitutions map. Mirrors `resolve_type_var_top` for the const-arg
/// metavariable substrate.
fn resolve_const_var_top(
    arg: &ConstArg,
    const_substitutions: &FxHashMap<ConstVarId, ConstArg>,
) -> ConstArg {
    match arg {
        ConstArg::ConstVar(id) => match const_substitutions.get(id) {
            Some(inner) => resolve_const_var_top(inner, const_substitutions),
            None => arg.clone(),
        },
        _ => arg.clone(),
    }
}

/// Walk `ty` for a `TypeParam(name)` whose name is **not** in
/// `in_scope`. Returns the first such name. Used by the unsolved-T
/// diagnostic (item 131 sub-step 2a) at synthesis-mode let bindings:
/// any TypeParam that didn't get pinned by arguments and doesn't
/// belong to an enclosing function/impl generic is unsolved at this
/// site.
/// Walk `ty` for a `ConstArg::ConstParam(name)` whose name isn't in
/// `in_scope`. Returns the first such name. Mirrors
/// `find_unbound_type_param` for the const-arg metavariable substrate
/// (const generics slice 3b — fork G2). Used by
/// `check_unsolved_const_param` at synthesis-mode let bindings: any
/// const param that wasn't pinned by arguments and doesn't belong to
/// an enclosing function/impl generic surfaces as unsolved.
pub(super) fn find_unbound_const_param<'a>(
    ty: &'a Type,
    in_scope: &HashSet<&str>,
) -> Option<&'a str> {
    fn check_arg<'a>(arg: &'a ConstArg, in_scope: &HashSet<&str>) -> Option<&'a str> {
        match arg {
            ConstArg::ConstParam(name) => {
                if in_scope.contains(name.as_str()) {
                    None
                } else {
                    Some(name.as_str())
                }
            }
            _ => None,
        }
    }
    match ty {
        Type::Array { element, size } => {
            check_arg(size, in_scope).or_else(|| find_unbound_const_param(element, in_scope))
        }
        Type::Tuple(elems) => elems
            .iter()
            .find_map(|e| find_unbound_const_param(e, in_scope)),
        Type::Slice { element, .. } => find_unbound_const_param(element, in_scope),
        Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => {
            find_unbound_const_param(inner, in_scope)
        }
        Type::Pointer { inner, .. } => find_unbound_const_param(inner, in_scope),
        Type::Named { args, .. } => args
            .iter()
            .find_map(|a| find_unbound_const_param(a, in_scope)),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => params
            .iter()
            .find_map(|p| find_unbound_const_param(p, in_scope))
            .or_else(|| find_unbound_const_param(return_type, in_scope)),
        _ => None,
    }
}

pub(super) fn find_unbound_type_param<'a>(
    ty: &'a Type,
    in_scope: &HashSet<&str>,
) -> Option<&'a str> {
    match ty {
        Type::TypeParam(name) => {
            if in_scope.contains(name.as_str()) {
                None
            } else {
                Some(name.as_str())
            }
        }
        Type::Tuple(elems) => elems
            .iter()
            .find_map(|e| find_unbound_type_param(e, in_scope)),
        Type::Array { element, .. } | Type::Slice { element, .. } => {
            find_unbound_type_param(element, in_scope)
        }
        Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => {
            find_unbound_type_param(inner, in_scope)
        }
        Type::Pointer { inner, .. } => find_unbound_type_param(inner, in_scope),
        Type::Named { args, .. } => args
            .iter()
            .find_map(|a| find_unbound_type_param(a, in_scope)),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => params
            .iter()
            .find_map(|p| find_unbound_type_param(p, in_scope))
            .or_else(|| find_unbound_type_param(return_type, in_scope)),
        Type::AssocProjection {
            param,
            args,
            receiver_args,
            ..
        } => {
            // Only a parameter's own name is one. A projection that a
            // refused bound left on a concrete receiver (`ref Vec[i64].Item`,
            // after `flatten` over collections) carries the receiver's
            // rendering as its `param`: reported, it was opened to `?T1.Item`,
            // which renders as a new name each time, and `karac check` never
            // returned (kata 1932, B-2026-12-02-222).
            if !in_scope.contains(param.as_str())
                && param.chars().all(|c| c.is_alphanumeric() || c == '_')
            {
                return Some(param.as_str());
            }
            // GAT slice 4: walk the projection's own type-args
            // (`F.Mapped[T]` → `T` may be unbound) so the call-site
            // generic-instantiation check sees nested params.
            // GAT slice 5: also walk receiver_args for the
            // post-substitution shape where the projection carries
            // the receiver's args (e.g., `Wrapper<T>.Mapped[i64]`
            // post-`substitute_type_params`).
            args.iter()
                .find_map(|a| find_unbound_type_param(a, in_scope))
                .or_else(|| {
                    receiver_args
                        .iter()
                        .find_map(|a| find_unbound_type_param(a, in_scope))
                })
        }
        _ => None,
    }
}
