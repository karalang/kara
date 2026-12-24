//! Type-expression lowering: AST `TypeExpr` → internal `Type`.
//!
//! Houses the recursive `lower_type_expr*` walker, the path-type
//! resolver (`lower_path_type`), array / slice lowering with
//! const-arg threading, primitive-type name lookup, generic-param
//! name collection, parameter-bound gathering, associated-type
//! projection resolution, alias-chain resolution, and element-type
//! extraction. Lives in a sibling `impl<'a> super::TypeChecker<'a>`
//! block.

use crate::ast::*;
use std::collections::{HashMap, HashSet};

use super::const_eval::{const_value_to_array_size, const_value_type};
use super::inference::substitute_type_params;
use super::types::{
    is_numeric, type_display, ConstArg, DimArg, FloatSize, IntSize, SubstValue, Type, UIntSize,
};
use super::{FixIt, TypeErrorKind};
use crate::ast::narrow_literal_to_i64;
use crate::token::Span;

impl<'a> super::TypeChecker<'a> {
    // ── lower_type_expr ─────────────────────────────────────────

    pub(super) fn lower_type_expr(&mut self, ty: &TypeExpr, generic_scope: &[String]) -> Type {
        // Top-level entry: by default the type is in a sized-by-value
        // position. Slice 1b's `E_OPAQUE_TYPE_REQUIRES_INDIRECTION` check
        // flips `parent_is_ref` to `true` only when descending through
        // `TypeKind::Ref` / `TypeKind::MutRef` / `TypeKind::Pointer` (raw
        // pointers are sized regardless of pointee, just like references —
        // the slice-1b carry-forward closed once `*const T` surface landed),
        // so opaque-foreign-type names are accepted at `ref Foo` /
        // `mut ref Foo` / `*const Foo` / `*mut Foo` and rejected everywhere
        // else (fn params/return, struct fields, enum payloads, let
        // bindings, generic args, tuples, arrays, etc.).
        self.lower_type_expr_inner(ty, generic_scope, false)
    }

    pub(super) fn lower_type_expr_inner(
        &mut self,
        ty: &TypeExpr,
        generic_scope: &[String],
        parent_is_ref: bool,
    ) -> Type {
        match &ty.kind {
            TypeKind::Path(path) => {
                if let [name] = path.segments.as_slice() {
                    if (name == "usize" || name == "isize")
                        && path.generic_args.is_none()
                        && ty.span.offset < self.program.library_start.unwrap_or(usize::MAX)
                    {
                        self.written_pointer_ints.insert(ty.span.offset, ty.span);
                    }
                }
                // A trait in a type position is written `dyn Trait`
                // (design.md § `dyn Trait`): a bare trait name is an error,
                // with the `dyn` as its machine fix.
                if let [name] = path.segments.as_slice() {
                    if self.env.traits.contains_key(name)
                        && !generic_scope.iter().any(|g| g == name)
                        && !self.env.structs.contains_key(name)
                        && !self.env.enums.contains_key(name)
                        && !self.env.type_aliases.contains_key(name)
                    {
                        // A signature's types are lowered more than once.
                        if self.errors.iter().any(|e| {
                            e.span == ty.span && e.message.starts_with("error[E_BARE_TRAIT_TYPE]")
                        }) {
                            return Type::Error;
                        }
                        self.type_error_with_fix_it(
                            format!(
                                "error[E_BARE_TRAIT_TYPE]: `{name}` is a trait, not a type; a \
                                 value of any type that implements it is written `dyn {name}` \
                                 (design.md § `dyn Trait`), and a parameter can also take \
                                 `impl {name}` or a generic `[T: {name}]`"
                            ),
                            ty.span,
                            TypeErrorKind::TypeMismatch,
                            FixIt {
                                span: Span {
                                    length: 0,
                                    ..ty.span
                                },
                                replacement: "dyn ".to_string(),
                            },
                        );
                        return Type::Error;
                    }
                }
                let lowered = self.lower_path_type(path, generic_scope);
                // Slice 1b: opaque foreign types declared via `unsafe extern
                // "ABI" { type Foo; }` have no known size and cannot appear
                // by value. `parent_is_ref` is `true` only when the
                // immediate parent is `Ref` / `MutRef` / `Pointer`, so
                // `Vec[Foo]` (Foo by-value inside Vec) and `ref Vec[Foo]`
                // (Foo still by-value inside Vec) both correctly emit;
                // `ref Foo`, `mut ref Foo`, `*const Foo`, and `*mut Foo`
                // do not. The lowered type is returned unchanged so
                // downstream phases see the user's intent for recovery
                // purposes.
                if !parent_is_ref {
                    if let Type::Named { name, .. } = &lowered {
                        if self.env.opaque_foreign_types.contains(name) {
                            self.type_error(
                                format!(
                                    "error[E_OPAQUE_TYPE_REQUIRES_INDIRECTION]: opaque \
                                     foreign type '{name}' has no known size and cannot \
                                     appear by value here; wrap it in `ref {name}` / \
                                     `mut ref {name}` (or `*const {name}` / `*mut {name}` \
                                     in FFI signatures) to use it through indirection"
                                ),
                                ty.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                lowered
            }
            TypeKind::Tuple(types) => Type::Tuple(
                types
                    .iter()
                    .map(|t| self.lower_type_expr_inner(t, generic_scope, false))
                    .collect(),
            ),
            TypeKind::Array { element, .. } => {
                Type::Array {
                    element: Box::new(self.lower_type_expr_inner(element, generic_scope, false)),
                    size: ConstArg::Literal(0), // const eval deferred
                }
            }
            // Raw pointers are sized regardless of their pointee, exactly
            // like references — `*const Foo` for opaque foreign `Foo` is the
            // canonical C opaque-handle FFI shape and must not fire
            // `E_OPAQUE_TYPE_REQUIRES_INDIRECTION` (phase-5 slice-1b
            // carry-forward, closed once `*const T` parser surface landed).
            TypeKind::Pointer { is_mut, inner } => Type::Pointer {
                is_mut: *is_mut,
                inner: Box::new(self.lower_type_expr_inner(inner, generic_scope, true)),
            },
            TypeKind::FnType {
                params,
                return_type,
                is_once,
                ..
            } => {
                let param_types: Vec<Type> = params
                    .iter()
                    .map(|t| self.lower_type_expr_inner(t, generic_scope, false))
                    .collect();
                let ret = return_type
                    .as_ref()
                    .map(|t| self.lower_type_expr_inner(t, generic_scope, false))
                    .unwrap_or(Type::Unit);
                let cross_task = super::types::CrossTaskMark(
                    crate::prelude::marks_cross_task_fn(
                        self.program,
                        &crate::resolver::SpanKey::from_span(&ty.span),
                    ),
                    false,
                );
                if *is_once {
                    Type::OnceFunction {
                        params: param_types,
                        return_type: Box::new(ret),
                        cross_task,
                    }
                } else {
                    Type::Function {
                        params: param_types,
                        return_type: Box::new(ret),
                        cross_task,
                    }
                }
            }
            // STAGE 1 (B-2026-08-01-33 mechanism 3): `frozen T` lowers to the
            // SAME semantic type as `T` — there is deliberately no
            // `Type::Frozen`. Keeping the mode out of the semantic type is what
            // makes this increment inert: no downstream pass can act on it, so
            // none can act on it WRONGLY before the escape checker exists.
            // `parent_is_ref` is passed through rather than forced to `true`
            // (as the `Ref` arm below does) so an opaque foreign type under a
            // bare `frozen` is still rejected — fail-closed while the mode
            // carries no guarantees yet.
            TypeKind::Frozen(inner) => {
                self.lower_type_expr_inner(inner, generic_scope, parent_is_ref)
            }
            TypeKind::Ref(inner) => Type::Ref(Box::new(self.lower_type_expr_inner(
                inner,
                generic_scope,
                true,
            ))),
            TypeKind::MutRef(inner) => Type::MutRef(Box::new(self.lower_type_expr_inner(
                inner,
                generic_scope,
                true,
            ))),
            TypeKind::MutSlice(element) => Type::Slice {
                element: Box::new(self.lower_type_expr_inner(element, generic_scope, false)),
                mutable: true,
            },
            TypeKind::Weak(inner) => Type::Weak(Box::new(self.lower_type_expr_inner(
                inner,
                generic_scope,
                false,
            ))),
            // `impl Trait` slice 3: return-position / RPITIT / TAIT-RHS
            // lower to `Type::Existential` carrying the named trait bound
            // and a `SpanKey` origin that identifies the declaration site
            // (so two `impl Iterator` declarations on different fns stay
            // distinct even with structurally identical bounds).
            // Argument-position was already eliminated by the slice-2
            // resolver desugar, so any `TypeKind::ImplTrait` reaching this
            // site is in a return / TAIT / non-arg position. Caller-side
            // opacity, body-return checking, and trait-surface method
            // dispatch are handled at `check_assignable` /
            // `is_subtype_with_projections` / `type_satisfies_bound` and
            // the receiver-dispatch path. See phase-5-diagnostics.md line
            // 397 for the slice 3 entry.
            TypeKind::ImplTrait {
                trait_path,
                args,
                assoc_bindings,
                ..
            } => {
                let trait_args: Vec<Type> = args
                    .iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(t) => {
                            Some(self.lower_type_expr_inner(t, generic_scope, false))
                        }
                        // Const-args on trait paths aren't part of slice 3
                        // — the parser accepts them but `Type::Existential`
                        // has no representation for const arguments today.
                        GenericArg::Const(_) => None,
                        // Shape args on trait paths have no meaning until
                        // the Dim/Shape kind system lands (Phase 11 Q1).
                        GenericArg::Shape(_) => None,
                    })
                    .collect();
                // Inline associated-type bindings ride the existential —
                // there is no named parameter to hang a where-constraint on
                // (B-2026-08-22-4). Argument-position `impl Trait` never
                // reaches here: the slice-2 desugar already turned it into a
                // named parameter and hoisted its bindings onto the where
                // clause, which is why only the return / TAIT positions need
                // this field at all.
                let trait_name = trait_path.segments.join(".");
                let lowered_bindings: Vec<(String, Type)> = assoc_bindings
                    .iter()
                    .map(|b| {
                        (
                            b.name.clone(),
                            self.lower_type_expr_inner(&b.ty, generic_scope, false),
                        )
                    })
                    .collect();
                // A binding that names no associated type of the trait binds
                // nothing: the projection it was meant to answer keeps a
                // different name, so it stays unresolved and the caller gets
                // the pre-binding "cannot infer" error pointing at their own
                // correct code. Reject it here, where the typo is.
                let siblings: Vec<String> = assoc_bindings.iter().map(|b| b.name.clone()).collect();
                for b in assoc_bindings {
                    self.check_trait_declares_assoc_type(&trait_name, &b.name, b.span, &siblings);
                }
                Type::Existential {
                    trait_name,
                    trait_args,
                    assoc_bindings: lowered_bindings,
                    origin: crate::resolver::SpanKey::from_span(&ty.span),
                    // Slice 6: the TAIT marker is set later by
                    // `env_add_type_alias` when this lowering happens
                    // inside a `type X = impl Trait;` declaration.
                    // Return-position / RPITIT existentials from slice
                    // 3 stay `None` — their alias-less origin is the
                    // distinguishing signal for slice 6's TAIT-aware
                    // diagnostics.
                    tait_alias: None,
                    scope: generic_scope
                        .iter()
                        .map(|n| (n.clone(), Type::TypeParam(n.clone())))
                        .collect(),
                }
            }
            // `dyn Trait` (design.md § `dyn Trait`): `lower_dyn_type`. A
            // trait with a method returning `impl Trait` (RPITIT) has no
            // fixed table slot for it, so it is no `dyn` type.
            TypeKind::Dyn {
                trait_path,
                args,
                assoc_bindings,
                effects,
                cross_task,
                ..
            } => {
                let trait_name = trait_path.segments.join(".");
                if let Some(offending) = Self::trait_first_rpitit_method(self.program, &trait_name)
                {
                    for a in args {
                        if let GenericArg::Type(t) = a {
                            let _ = self.lower_type_expr_inner(t, generic_scope, false);
                        }
                    }
                    self.type_error(
                        format!(
                            "error[E_RPITIT_INCOMPATIBLE_WITH_DYN]: cannot use \
                             `dyn {trait_name}` because method `{offending}` returns \
                             `impl Trait` — return-position `impl Trait` in trait \
                             methods (RPITIT) has no fixed vtable slot, so `dyn`-dispatched \
                             callers cannot synthesize a thunk; route through a generic \
                             parameter `[T: {trait_name}]` instead"
                        ),
                        ty.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                self.lower_dyn_type(
                    trait_path,
                    args,
                    assoc_bindings,
                    effects.as_ref(),
                    *cross_task,
                    ty.span,
                    generic_scope,
                )
            }
            TypeKind::Unit => Type::Unit,
            TypeKind::Error => Type::Error,
        }
    }

    /// `impl Trait` slice 5 — return `Some(method_name)` for the first
    /// method of `trait_name` whose return type is `TypeKind::ImplTrait`,
    /// i.e. the trait declares an RPITIT method. Walks the AST trait
    /// declaration directly (the typed env doesn't carry per-method
    /// return-shape information in a queryable form). Returns `None`
    /// when the trait is not defined in the current program (e.g.,
    /// baked stdlib trait), when no methods return `impl Trait`, or
    /// when the name resolves to a non-trait item — slice 5's check
    /// fires only on positively-identified RPITIT traits; the generic
    /// `E_DYN_TRAIT_NOT_IMPLEMENTED_YET` stub covers the rest.
    /// Emit a diagnostic when `trait_name` is defined in this program and does
    /// NOT declare an associated type called `assoc`.
    ///
    /// Silent when the trait is not found in `program.items` — a baked stdlib
    /// trait has no AST here, and failing closed would reject every correct
    /// binding on one. Same fail-open rule as `trait_first_rpitit_method`.
    pub(super) fn check_trait_declares_assoc_type(
        &mut self,
        trait_name: &str,
        assoc: &str,
        span: Span,
        siblings: &[String],
    ) {
        let Some(t) = self.program.items.iter().find_map(|item| match item {
            Item::TraitDef(t) if t.name == trait_name => Some(t),
            _ => None,
        }) else {
            return;
        };
        if !self
            .assoc_binding_typos_reported
            .insert((span.offset, span.length))
        {
            return;
        }
        let mut declared: Vec<&str> = Vec::new();
        for ti in &t.items {
            if let TraitItem::AssocType(a) = ti {
                if a.name == assoc {
                    return;
                }
                declared.push(&a.name);
            }
        }
        // A supertrait's associated type is the subtrait's too:
        // `impl DoubleEndedIterator[Item = char]` binds `Iterator`'s `Item`
        // (B-2026-12-03-41). A supertrait with no AST here fails open, as
        // the trait itself does above.
        let mut seen: Vec<&str> = vec![trait_name];
        let mut stack: Vec<&str> = t
            .supertraits
            .iter()
            .filter_map(|b| b.path.last().map(String::as_str))
            .collect();
        while let Some(name) = stack.pop() {
            if seen.contains(&name) {
                continue;
            }
            seen.push(name);
            let Some(st) = self.program.items.iter().find_map(|item| match item {
                Item::TraitDef(t) if t.name == name => Some(t),
                _ => None,
            }) else {
                return;
            };
            for ti in &st.items {
                if let TraitItem::AssocType(a) = ti {
                    if a.name == assoc {
                        return;
                    }
                }
            }
            stack.extend(
                st.supertraits
                    .iter()
                    .filter_map(|b| b.path.last().map(String::as_str)),
            );
        }
        let known = if declared.is_empty() {
            format!("trait `{trait_name}` declares no associated types")
        } else {
            format!("`{trait_name}` declares: {}", declared.join(", "))
        };
        let message = format!(
            "error[E_UNKNOWN_ASSOC_TYPE_BINDING]: `{assoc}` is not an associated \
             type of trait `{trait_name}`, so the binding `{assoc} = ...` \
             constrains nothing — {known}"
        );
        // A binding name within did-you-mean distance of a declared
        // associated type is that type mistyped, and the fix renames
        // it (the binding span starts at the name).
        // No machine edit when the candidate is already bound or
        // another sibling typo claims it: that duplicates the
        // equality constraint.
        let claimed = |c: &str| {
            siblings.iter().any(|n| n == c)
                || siblings.iter().filter(|n| n.as_str() == assoc).count() > 1
                || siblings.iter().filter(|n| n.as_str() != assoc).any(|n| {
                    crate::edit_distance::suggest_similar(n, &declared).as_deref() == Some(c)
                })
        };
        match crate::edit_distance::suggest_similar(assoc, &declared) {
            Some(c) if claimed(&c) => self.type_error(
                format!("{message}; did you mean `{c}`?"),
                span,
                TypeErrorKind::TypeMismatch,
            ),
            Some(c) => self.type_error_with_fix_it(
                format!("{message}; did you mean `{c}`?"),
                span,
                TypeErrorKind::TypeMismatch,
                super::FixIt {
                    span: Span {
                        length: assoc.len(),
                        ..span
                    },
                    replacement: c.to_string(),
                },
            ),
            None => self.type_error(message, span, TypeErrorKind::TypeMismatch),
        }
    }

    fn trait_first_rpitit_method(
        program: &crate::ast::Program,
        trait_name: &str,
    ) -> Option<String> {
        for item in &program.items {
            if let Item::TraitDef(t) = item {
                if t.name != trait_name {
                    continue;
                }
                for trait_item in &t.items {
                    if let TraitItem::Method(method) = trait_item {
                        if let Some(ref ret) = method.return_type {
                            if matches!(ret.kind, TypeKind::ImplTrait { .. }) {
                                return Some(method.name.clone());
                            }
                        }
                    }
                }
                return None;
            }
        }
        None
    }

    /// Const generics slice 3d: deferred-F regression-pin diagnostic.
    /// `Type::Named.args` is `Vec<Type>` — there's no representation
    /// for a const-arg on a user-defined struct / enum. When a
    /// `GenericArg::Const` payload arrives at a `Type::Named` lowering
    /// site, emit a focused "const-args on user-defined types are not
    /// yet supported" diagnostic and drop the const-arg. The
    /// surrounding type name (when known) flows into the message so
    /// users see which call site triggered the rejection. `Array[T, N]`
    /// const-args don't reach here — they're special-cased in
    /// `lower_array_type` before `lower_generic_args` is invoked.
    pub(super) fn lower_generic_args_named(
        &mut self,
        generic_args: &Option<Vec<GenericArg>>,
        generic_scope: &[String],
        type_name: Option<&str>,
    ) -> Vec<Type> {
        generic_args
            .as_ref()
            .map(|ga| {
                ga.iter()
                    .enumerate()
                    .filter_map(|(arg_idx, arg)| match arg {
                        // A `const` parameter's argument is a value, carried
                        // as a `const_arg_type` (B-2026-11-13-80).
                        _ if type_name
                            .and_then(|n| self.env.const_param_positions.get(n))
                            .and_then(|positions| positions.get(arg_idx))
                            .copied()
                            .unwrap_or(false) =>
                        {
                            Some(match self.lower_user_const_arg(arg, generic_scope) {
                                Some(c) => super::types::const_arg_type(c),
                                None => Type::Error,
                            })
                        }
                        GenericArg::Type(t) => Some(self.lower_type_expr(t, generic_scope)),
                        GenericArg::Const(expr) => {
                            let target = type_name.unwrap_or("this type");
                            self.type_error(
                                format!(
                                    "`{target}` takes a type here, not a value: its \
                                     generic parameter {} is not `const`",
                                    arg_idx + 1
                                ),
                                expr.span,
                                TypeErrorKind::TypeMismatch,
                            );
                            None
                        }
                        // Shape literal arg — legal iff the target type
                        // declares a shape-variadic (`...S`) param at this
                        // position (Phase 11 Q1; design.md § Numerical
                        // Types > Shape kind).
                        GenericArg::Shape(lit) => {
                            let accepts_shape = type_name
                                .and_then(|n| self.env.shape_param_positions.get(n))
                                .and_then(|positions| positions.get(arg_idx))
                                .copied()
                                .unwrap_or(false);
                            if accepts_shape {
                                Some(self.lower_shape_literal(lit, generic_scope))
                            } else {
                                let target = type_name.unwrap_or("this type");
                                self.type_error(
                                    format!(
                                        "shape literal argument on '{}' does not match a \
                                         shape-kinded generic parameter at this position — \
                                         declare the parameter as `...S` (shape-variadic) \
                                         to accept a shape literal here",
                                        target
                                    ),
                                    lit.span,
                                    TypeErrorKind::TypeMismatch,
                                );
                                None
                            }
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `args` written for the struct or enum `name`, with each omitted
    /// trailing argument its parameter's default (design.md § Default
    /// generic arguments): `P[i64]` of `struct P[A, B = Vec[A]]` is
    /// `P[i64, Vec[i64]]`. A default may name the parameters before it. A
    /// write with no arguments is left alone: it is the form a type's
    /// arguments are inferred from (`P.new()`), and a write that omits an
    /// argument with no default keeps its arity for the check that reports
    /// it.
    /// `Peekable[StrChars]`, the one-argument form Rust's `Peekable<Chars>`
    /// becomes: the library's `Peekable[I, T]` also names its item, so the
    /// write is refused with the item filled in as its fix, and lowered with
    /// it so its uses check (B-2026-11-10-35, kata 1106).
    fn complete_peekable_args(
        &mut self,
        name: &str,
        args: Vec<Type>,
        path: &PathExpr,
    ) -> Vec<Type> {
        if name != "Peekable"
            || args.len() != 1
            || self
                .env
                .structs
                .get(name)
                .is_none_or(|s| s.generic_params.len() != 2)
        {
            return args;
        }
        let Some(item) = self.library_iter_item_type(&args[0]) else {
            // Lowered before the iterator's `Item` can be read (a signature
            // collected early): its projection, which resolves later.
            let mut args = args;
            if let Type::Named { name, args: inner } = &args[0] {
                let projection = Type::AssocProjection {
                    param: name.clone(),
                    assoc: "Item".to_string(),
                    args: Vec::new(),
                    receiver_args: inner.clone(),
                    trait_name: None,
                };
                args.push(projection);
            }
            return args;
        };
        let written = format!(
            "Peekable[{}, {}]",
            type_display(&args[0]),
            type_display(&item)
        );
        if self
            .peekable_arity_reported
            .insert(crate::resolver::SpanKey::from_span(&path.span))
        {
            self.type_error_with_fix_it(
                format!(
                    "`Peekable` takes two type arguments, the iterator and its item: write \
                     `{written}`"
                ),
                path.span,
                TypeErrorKind::WrongNumberOfArgs,
                FixIt {
                    span: path.span,
                    replacement: written,
                },
            );
        }
        let mut args = args;
        args.push(item);
        args
    }

    pub(super) fn fill_default_generic_args(&mut self, name: &str, args: Vec<Type>) -> Vec<Type> {
        let Some(params) = self.env.generic_defaults.get(name).cloned() else {
            return args;
        };
        if args.is_empty()
            || args.len() >= params.len()
            || params[args.len()..].iter().any(|(_, d)| d.is_none())
        {
            return args;
        }
        self.push_default_generic_args(&params, args)
    }

    /// `name` written as a type with no arguments: when every parameter has
    /// a default, each takes it, so `Holder` of `struct Holder[T = i64]` is
    /// `Holder[i64]` (design.md § Default generic arguments,
    /// B-2026-11-13-78). Otherwise as [`Self::fill_default_generic_args`].
    /// Only a type annotation comes here: a path an expression calls through
    /// (`Holder.new()`) still infers its arguments.
    pub(super) fn fill_written_generic_args(&mut self, name: &str, args: Vec<Type>) -> Vec<Type> {
        if args.is_empty() {
            if let Some(params) = self.env.generic_defaults.get(name).cloned() {
                if !params.is_empty() && params.iter().all(|(_, d)| d.is_some()) {
                    return self.push_default_generic_args(&params, args);
                }
            }
        }
        self.fill_default_generic_args(name, args)
    }

    /// `args` followed by the defaults of the parameters after them.
    fn push_default_generic_args(
        &mut self,
        params: &[(String, Option<crate::ast::TypeExpr>)],
        mut args: Vec<Type>,
    ) -> Vec<Type> {
        for i in args.len()..params.len() {
            let scope: Vec<String> = params[..i].iter().map(|(n, _)| n.clone()).collect();
            let subs: HashMap<String, SubstValue> = scope
                .iter()
                .cloned()
                .zip(args.iter().cloned().map(SubstValue::Type))
                .collect();
            let default = params[i].1.as_ref().expect("checked above");
            let lowered = self.lower_type_expr(default, &scope);
            args.push(substitute_type_params(&lowered, &subs));
        }
        args
    }

    /// The two hasher SELECTORS a `Map` / `Set` may name in its trailing type
    /// argument (`runtime/stdlib/hash.kara`). design.md § `Hash` and `Hasher`
    /// spells both.
    pub(crate) const HASHER_SELECTORS: [&'static str; 2] =
        ["SipHash13BuildHasher", "FxBuildHasher"];

    /// True when `ty` names one of [`Self::HASHER_SELECTORS`].
    pub(crate) fn is_hasher_selector(ty: &Type) -> bool {
        matches!(ty, Type::Named { name, args }
            if args.is_empty() && Self::HASHER_SELECTORS.contains(&name.as_str()))
    }

    /// True when `ty` is anything that may legally sit in a container's hasher
    /// slot — one of the two builtin selectors, or a user type that
    /// `impl BuildHasher for` (B-2026-08-22-6).
    ///
    /// Only reachable for an argument the PARSER left in place, which today
    /// means the ordered-container arm below: a `Map` / `Set` hasher is already
    /// gone by the time lowering runs, and is validated against the same impl
    /// table by [`Self::check_recorded_container_hasher`].
    pub(crate) fn is_hasher_argument(&self, ty: &Type) -> bool {
        if Self::is_hasher_selector(ty) {
            return true;
        }
        matches!(ty, Type::Named { name, args }
            if args.is_empty() && self.env.has_impl("BuildHasher", name, &[]))
    }

    /// Report a `Map[K, V, H]` / `Set[T, H]` whose trailing argument names a
    /// type that does not `impl BuildHasher` (B-2026-08-22-6).
    ///
    /// WHY THE CHECK IS HERE AND NOT IN THE PARSER. The parser has no impl
    /// table, so it strips ANY bare trailing path and records the name (see
    /// `Parser::take_container_hasher_arg`); `Map[K, V, i64]`, `Map[K, V,
    /// Fxbuildhasher]` and a legitimate `Map[K, V, MyBuildHasher]` all arrive
    /// here indistinguishable. This is the first phase that can tell them
    /// apart, and it reads the impl table both backends will later dispatch
    /// through, so an accepted spelling is one they can both actually run.
    ///
    /// Keyed off `path.span`, which is the same span the parser recorded under
    /// — `PathExpr::span` covers the whole `Map[…]` write and is built once, in
    /// `parse_path_type`, before the argument is removed.
    fn check_recorded_container_hasher(
        &mut self,
        name: &str,
        path: &PathExpr,
        generic_scope: &[String],
    ) {
        let key = crate::resolver::SpanKey::from_span(&path.span);
        if let Some(crate::hasher_kind::HasherKind::User(h)) =
            self.program.container_hashers.get(&key)
        {
            // A generic parameter in the hasher's place: what it may be is
            // the parameter's own business.
            if generic_scope.contains(h) {
                return;
            }
        }
        self.check_container_hasher_at(name, path.span);
    }

    /// The hasher the parser took off the `Map` / `Set` written at `span`,
    /// as the type's last argument, or `None` when it named none or the
    /// default (B-2026-10-25-31).
    pub(super) fn recorded_hasher(
        &self,
        span: crate::token::Span,
        generic_scope: &[String],
    ) -> Option<Type> {
        use crate::hasher_kind::HasherKind;
        let key = crate::resolver::SpanKey::from_span(&span);
        let named = |name: &str| Type::Named {
            name: name.to_string(),
            args: Vec::new(),
        };
        match self.program.container_hashers.get(&key)? {
            HasherKind::SipHash13 => None,
            HasherKind::Fx => Some(named("FxBuildHasher")),
            HasherKind::User(h) if generic_scope.contains(h) => Some(Type::TypeParam(h.clone())),
            HasherKind::User(h) => Some(named(h)),
        }
    }

    /// [`Self::check_recorded_container_hasher`] of the container written at
    /// `span`: a type path, or the receiver of `Map[K, V, H].new()`
    /// (B-2026-10-25-31).
    pub(super) fn check_container_hasher_at(&mut self, name: &str, span: crate::token::Span) {
        if name != "Map" && name != "Set" {
            return;
        }
        let key = crate::resolver::SpanKey::from_span(&span);
        let Some(crate::hasher_kind::HasherKind::User(builder)) =
            self.program.container_hashers.get(&key).cloned()
        else {
            return;
        };
        if !self.checked_container_hashers.insert(key) {
            return;
        }
        if !self.env.has_impl("BuildHasher", &builder, &[]) {
            self.type_error(
                format!(
                    "the last type argument of '{name}' is the hasher, and '{builder}' cannot \
                     be one: it does not implement 'BuildHasher'. Use 'SipHash13BuildHasher' \
                     (the default: SipHash-1-3, keyed per process) or 'FxBuildHasher' (unkeyed \
                     and floodable, but stable across runs), or write \
                     `impl BuildHasher for {builder} {{ type Hasher = …; \
                     fn build(ref self) -> … }}`"
                ),
                span,
                TypeErrorKind::TypeMismatch,
            );
            return;
        }

        // The slot names a TYPE, not a value, so there is nowhere for a
        // stateful builder's fields to come from: both backends construct the
        // builder themselves before calling `build()`, and neither has a
        // constructor argument to pass. A field-carrying builder would
        // therefore be read as whatever its default construction happened to
        // be, which is exactly the silent-wrong-answer this rejects. A seed
        // belongs inside `build()`, where it can be read from wherever it
        // actually lives.
        if let Some(info) = self.env.structs.get(&builder) {
            if !info.fields.is_empty() {
                let field = info.fields[0].0.clone();
                self.type_error(
                    format!(
                        "'{builder}' cannot be a hasher for '{name}': a 'BuildHasher' named in a \
                         container's type must be a struct with NO fields, but '{builder}' has \
                         '{field}'. The container names a TYPE, so there is no value to carry \
                         per-table configuration — construct the state inside \
                         `{builder}.build()` instead"
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        // The `type Hasher: Hasher` bound is NOT checked here any more
        // (B-2026-08-22-28). It used to be, because the general
        // associated-type-bound machinery could not discharge a bound declared
        // on a stdlib-BAKED trait — it looked the decl up in `program.items`,
        // which holds only the user program. That is fixed, so `impl
        // BuildHasher for B { type Hasher = <not a Hasher> }` is now rejected
        // at the IMPL, where the mistake is, and keeping this copy produced
        // two errors for one mistake (measured). The two checks above stay:
        // neither "does not implement BuildHasher" nor "a builder named in a
        // container's type must be field-less" is an associated-type bound, so
        // the general mechanism does not cover them.
    }

    /// Validate and STRIP the trailing hasher argument of `Map[K, V, H]` /
    /// `Set[T, H]` (B-2026-08-21-6).
    ///
    /// Stripping rather than carrying `H` in the `Type` is the whole trick.
    /// `Map.new()` mints `Map[?K, ?V]`, hundreds of sites index `args[0]` /
    /// `args[1]`, and `Map[String, i64]` must stay the SAME type as
    /// `Map[String, i64, SipHash13BuildHasher]` — naming the default cannot
    /// change what a value is assignable to. A third `Type` argument would
    /// have to be threaded through unification, substitution, display and
    /// every one of those sites to buy nothing, because the hasher is not part
    /// of the value's shape: it decides which hash function the CONSTRUCTOR
    /// installs, and both backends read that off the syntactic `TypeExpr` at
    /// the construction site. So the choice never needs to survive inference.
    ///
    /// The arity check here is new. Before it, `Map[String, i64, i64]` type
    /// checked silently — extra arguments were dropped on the floor — which
    /// would have made this feature indistinguishable from a no-op for anyone
    /// who mistyped the hasher name.
    ///
    /// Since B-2026-08-22-6 the parser strips a bare trailing path from a `Map`
    /// / `Set` whatever it names, so the `args.len() == base + 1` arms below are
    /// reachable only for an argument that is NOT a bare path — a parameterized
    /// `Map[K, V, Vec[u8]]`, a tuple, a function type. The plain-name cases
    /// (including `Map[K, V, i64]` and every misspelling) are reported by
    /// [`Self::check_recorded_container_hasher`], called first from here so the
    /// two halves cannot both fire on one write.
    fn take_hasher_type_arg(
        &mut self,
        name: &str,
        args: Vec<Type>,
        path: &PathExpr,
        generic_scope: &[String],
    ) -> Vec<Type> {
        self.check_recorded_container_hasher(name, path, generic_scope);
        let base = match name {
            "Map" => 2,
            "Set" => 1,
            // Ordered containers compare, they do not hash. Naming a hasher on
            // one is a misunderstanding worth reporting rather than ignoring.
            "SortedMap" | "SortedSet" => {
                let base = if name == "SortedMap" { 2 } else { 1 };
                if args.len() == base + 1 && self.is_hasher_argument(&args[base]) {
                    self.type_error(
                        format!(
                            "'{name}' is an ordered container and does not hash its keys, so \
                             it takes no hasher argument; drop it, or use \
                             '{}' if you want a hash container",
                            if name == "SortedMap" { "Map" } else { "Set" }
                        ),
                        path.span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    let mut args = args;
                    args.truncate(base);
                    return args;
                }
                return args;
            }
            _ => return args,
        };

        // Zero args is the inference-driven form (`Map.new()` before the slots
        // are solved) and `base` args is the ordinary spelling. A hasher the
        // parser took off the write goes back on as the last argument: the
        // hasher is part of the type (collections.md § Hashing,
        // B-2026-10-25-31), and a type that names none, or names the
        // default, keeps `base` arguments.
        if args.len() <= base {
            let mut args = args;
            if args.len() == base {
                args.extend(self.recorded_hasher(path.span, generic_scope));
            }
            return args;
        }

        let mut args = args;
        if args.len() > base + 1 {
            self.type_error(
                format!(
                    "'{name}' takes {base} type argument{} plus an optional hasher, but {} \
                     were supplied",
                    if base == 1 { "" } else { "s" },
                    args.len()
                ),
                path.span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            args.truncate(base);
            return args;
        }

        if !self.is_hasher_argument(&args[base]) {
            self.type_error(
                format!(
                    "the last type argument of '{name}' is the hasher and must be \
                     'SipHash13BuildHasher' (the default: SipHash-1-3, keyed per process), \
                     'FxBuildHasher' (unkeyed and floodable, but stable across runs), or a \
                     type that implements 'BuildHasher'; found '{}'",
                    type_display(&args[base])
                ),
                path.span,
                TypeErrorKind::TypeMismatch,
            );
        }
        args.truncate(base);
        args
    }

    pub(super) fn lower_path_type(&mut self, path: &PathExpr, generic_scope: &[String]) -> Type {
        if path.segments.len() == 1 {
            let name = &path.segments[0];
            // Built-in `Array[T, N]` — fixed-size array with const-generic size
            if name == "Array" {
                if let Some(ty) = self.lower_array_type(&path.generic_args, generic_scope) {
                    return ty;
                }
                // `Array[T]` with no length: Rust's `&[T]`, a list of any
                // length, is a `Slice[T]` here (kata 2764, B-2026-11-20-143).
                if let Some([GenericArg::Type(element)]) = path.generic_args.as_deref() {
                    let element = crate::formatter::render_type_expr(element);
                    if self
                        .array_arity_reported
                        .insert(crate::resolver::SpanKey::from_span(&path.span))
                    {
                        self.type_error_with_fix_it(
                            format!(
                                "`Array` takes an element type and a length, `Array[{element}, N]`; \
                                 a list of any length is borrowed as `Slice[{element}]`"
                            ),
                            path.span,
                            TypeErrorKind::WrongNumberOfArgs,
                            FixIt {
                                span: path.span,
                                replacement: format!("Slice[{element}]"),
                            },
                        );
                    }
                    if let Some(ty) = self.lower_slice_type(&path.generic_args, generic_scope) {
                        return ty;
                    }
                }
            }
            // Built-in `Vector[T: Numeric, const N: i64]` — portable-SIMD lane
            // vector (design.md § Portable SIMD). Mirrors `Array` lowering but
            // produces `Type::Vector` and enforces N > 0 + numeric element T.
            if name == "Vector" {
                if let Some(ty) =
                    self.lower_vector_type(&path.generic_args, generic_scope, &path.span)
                {
                    return ty;
                }
            }
            // Built-in `Slice[T]` — borrowed view into contiguous memory
            if name == "Slice" {
                if let Some(ty) = self.lower_slice_type(&path.generic_args, generic_scope) {
                    return ty;
                }
            }
            // Check primitives
            if let Some(prim) = self.primitive_type(name) {
                return prim;
            }
            // Check generic scope
            if generic_scope.contains(name) {
                return Type::TypeParam(name.clone());
            }
            // Check type aliases — resolve transitively so that
            // `type AdminId = UserId; type UserId = i64;` sees `AdminId`
            // as `i64` regardless of source order.
            if self.env.type_aliases.contains_key(name) {
                // A `#[deprecated]` alias warns where it is named, as a
                // struct or enum does (design.md § `#[deprecated]`,
                // B-2026-11-18-26).
                self.check_deprecated_use_at(&path.span, name);
                let mut visited: HashSet<String> = HashSet::new();
                let body = self.resolve_alias_deep(name.clone(), &mut visited);
                // Generic alias (`type Pair[T] = Vec[T]`): substitute the
                // use-site args into the body, arity-check, and enforce each
                // parameter's declared bounds. Without the substitution the
                // body's `TypeParam`s would leak unsubstituted and silently
                // unify with anything. Non-generic aliases have no
                // `type_alias_params` entry and fall straight through to the
                // transparent body.
                if let Some(params) = self.env.type_alias_params.get(name).cloned() {
                    return self.instantiate_alias(name, &params, body, path, generic_scope);
                }
                return body;
            }
            // Named type (struct/enum/import)
            let mut args =
                self.lower_generic_args_named(&path.generic_args, generic_scope, Some(name));
            args = self.fill_written_generic_args(name, args);
            // `Map[K, V, H]` / `Set[T, H]` — validate the trailing hasher
            // selector and STRIP it, so every downstream consumer keeps seeing
            // the two-ary `Map` / one-ary `Set` it always has (B-2026-08-21-6).
            args = self.take_hasher_type_arg(name, args, path, generic_scope);
            args = self.complete_peekable_args(name, args, path);
            self.check_table_key_at(name, &args, path.span);
            self.check_adt_bounds_at(name, &args, path.span);
            // Intercept stdlib Rc[T] / Arc[T] wrappers — sub-item 2 of the
            // Type::Shared/Rc/Arc representation work. Single-arg form
            // only; zero/multi-arg keeps flowing through Type::Named so
            // the existing arity diagnostics still fire from there.
            if name == "Rc" && args.len() == 1 {
                return Type::Rc(Box::new(args.into_iter().next().unwrap()));
            }
            if name == "Arc" && args.len() == 1 {
                return Type::Arc(Box::new(args.into_iter().next().unwrap()));
            }
            // Intercept shared / par structs — bare struct name `S` lowers to
            // Type::Shared(S) when `S` was declared as `shared struct S` or
            // `sync struct S` (both are reference-semantics handle types; see
            // the construction-site twin in `fields.rs` and design.md § Part 5b).
            // Plain structs continue through Type::Named, and so does a
            // generic shared struct, which needs its arguments
            // (B-2026-10-19-58).
            if let Some(info) = self.env.structs.get(name) {
                if (info.is_shared || info.is_par) && info.generic_params.is_empty() {
                    return Type::Shared(name.clone());
                }
            }
            // `#[deprecated]` slice 4 — emit deprecation warning when
            // a type-position reference resolves to a deprecated
            // struct / enum / trait. Lowering happens AFTER the
            // enclosing item's `lint_override_stack` frame is pushed
            // (the typechecker walks signatures inside `check_function`
            // / `check_impl_block` after pushing), so the cascade
            // honours `#[allow(deprecated)]` on the enclosing scope.
            if self.env.structs.contains_key(name)
                || self.env.enums.contains_key(name)
                || self.env.traits.contains_key(name)
            {
                self.check_deprecated_use_at(&path.span, name);
                self.check_unstable_use_at(&path.span, name);
            }
            Type::Named {
                name: name.clone(),
                args,
            }
        } else {
            // Two-segment path where the first segment is a type parameter:
            // `I.Item` — an associated type projection. Exactly two segments
            // required; deeper paths (`A.B.C`) are module paths, not projections.
            // Generic-associated-type form `F.Mapped[i64]` (GAT slice 4): the
            // path's `generic_args` attach to the GAT name (the parser writes
            // them on the path as a whole; for a 2-segment path that's the
            // assoc-type segment by convention). Lower them as the
            // projection's `args` so the type system retains the
            // instantiation through substitution and resolution.
            // `Self.Item` is a projection too, in a trait's own signatures
            // as much as in its impls: `Self` is never a module.
            if path.segments.len() == 2
                && (generic_scope.contains(&path.segments[0]) || path.segments[0] == "Self")
            {
                let assoc = path.segments[1].clone();
                let args =
                    self.lower_generic_args_named(&path.generic_args, generic_scope, Some(&assoc));
                // GAT slice 5: `receiver_args` is empty at lowering time —
                // the source-level `F.Mapped[i64]` shape has the receiver
                // as a bare type param. `substitute_type_params` populates
                // `receiver_args` once `F` is solved to a concrete generic
                // receiver like `Wrapper[String]`.
                let trait_name = if path.segments[0] == "Self" {
                    None
                } else {
                    self.written_assoc_trait(&path.segments[0], &assoc, path.span)
                };
                return Type::AssocProjection {
                    param: path.segments[0].clone(),
                    assoc,
                    args,
                    receiver_args: vec![],
                    trait_name,
                };
            }
            // `T.Add.Output` reads as a projection qualified by its trait,
            // which Kāra does not have: the bound fixes the type instead
            // (design.md §9 Associated types, B-2026-11-24-22). A type
            // parameter is never a module, so the path cannot mean one.
            if path.segments.len() == 3
                && (generic_scope.contains(&path.segments[0]) || path.segments[0] == "Self")
            {
                self.report_qualified_assoc(
                    &path.segments[0],
                    &path.segments[1],
                    &path.segments[2],
                    path.span,
                );
                return Type::Error;
            }
            // Multi-segment module path — use last segment as type name
            let name = path.segments.last().unwrap().clone();
            let args =
                self.lower_generic_args_named(&path.generic_args, generic_scope, Some(&name));
            let args = self.fill_written_generic_args(&name, args);
            Type::Named { name, args }
        }
    }

    /// Lower `Array[T, N]` to `Type::Array { element, size }`.
    /// N must be a positive integer literal (const-eval of arithmetic expressions deferred).
    /// Lower a parsed shape literal to `Type::Shape` (Phase 11 Q1).
    /// Dims: a non-negative integer literal lowers to
    /// `DimArg::Const(Literal)`; an identifier naming a generic param in
    /// scope lowers to `DimArg::Const(ConstParam)` (the param is
    /// Dim-kinded by usage — same discovery idiom as `Array[T, N]` const
    /// params); any other const expression routes through the
    /// const-expression evaluator. Arithmetic over shape params
    /// (`[A + B]`) is deferred to v1.5 (design.md § Shape-param
    /// arithmetic) and gets a focused diagnostic. `?` lowers to
    /// `DimArg::Dynamic`; `...S` lowers to `DimArg::Splice` (at most one
    /// splice per literal — the unifier needs an unambiguous split).
    pub(super) fn lower_shape_literal(
        &mut self,
        lit: &crate::ast::ShapeLit,
        generic_scope: &[String],
    ) -> Type {
        fn mentions_scope_param(expr: &Expr, scope: &[String]) -> bool {
            match &expr.kind {
                ExprKind::Identifier(n) => scope.contains(n),
                ExprKind::Binary { left, right, .. } => {
                    mentions_scope_param(left, scope) || mentions_scope_param(right, scope)
                }
                ExprKind::Unary { operand, .. } => mentions_scope_param(operand, scope),
                _ => false,
            }
        }
        let mut dims = Vec::new();
        let mut seen_splice = false;
        for dim in &lit.dims {
            match dim {
                crate::ast::ShapeDim::Const(expr) => match &expr.kind {
                    ExprKind::Integer(n, _) if *n >= 0 => {
                        dims.push(DimArg::Const(ConstArg::Literal(narrow_literal_to_i64(*n))));
                    }
                    ExprKind::Integer(n, _) => {
                        self.type_error(
                            format!("shape dim must be non-negative; got {}", n),
                            expr.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        dims.push(DimArg::Dynamic);
                    }
                    // A shape dim naming a generic param — in the passed scope
                    // (the signature path's `gp`) OR an enclosing generic (a
                    // BODY annotation `let p: Tensor[f32, [D]]` inside
                    // `fn f[D](...)`, whose `generic_scope` is empty; the fn's
                    // `D` is recovered from `enclosing_bounds`). Lowered to a
                    // symbolic `ConstParam` dim rather than const-evaluated —
                    // without the enclosing-generic arm a body-annotation `D`
                    // errored "'D' is not a known const" (B-2026-07-13-5 leg B).
                    ExprKind::Identifier(name)
                        if generic_scope.contains(name) || self.is_enclosing_generic(name) =>
                    {
                        dims.push(DimArg::Const(ConstArg::ConstParam(name.clone())));
                    }
                    _ if mentions_scope_param(expr, generic_scope) => {
                        self.type_error(
                            "shape-param arithmetic (`[A + B]`, `[N * 2]`) is not in 0.8: \
                             it requires the type-level const-evaluator (design.md \
                             § Shape-param arithmetic)"
                                .to_string(),
                            expr.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        dims.push(DimArg::Dynamic);
                    }
                    _ => match self.eval_const_expr(expr, &Type::UInt(UIntSize::Usize)) {
                        Ok(cv) => match const_value_to_array_size(&cv) {
                            Some(n) => dims.push(DimArg::Const(ConstArg::Literal(n as i64))),
                            None => {
                                self.type_error(
                                    "shape dim const-expression must evaluate to a \
                                     non-negative integer"
                                        .to_string(),
                                    expr.span,
                                    TypeErrorKind::TypeMismatch,
                                );
                                dims.push(DimArg::Dynamic);
                            }
                        },
                        Err(e) => {
                            self.emit_const_eval_error(e);
                            dims.push(DimArg::Dynamic);
                        }
                    },
                },
                crate::ast::ShapeDim::Dynamic { .. } => dims.push(DimArg::Dynamic),
                crate::ast::ShapeDim::Splice { name, span } => {
                    if !generic_scope.contains(name) {
                        self.type_error(
                            format!(
                                "unknown shape-variadic parameter '...{}' — declare it in \
                                 the generic-param list (`[T, ...{}]`)",
                                name, name
                            ),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                    } else if seen_splice {
                        self.type_error(
                            "a shape literal may contain at most one `...S` splice — two \
                             variadic splices have no unambiguous dim split"
                                .to_string(),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                    } else {
                        seen_splice = true;
                        dims.push(DimArg::Splice(name.clone()));
                    }
                }
            }
        }
        Type::Shape(dims)
    }

    fn lower_array_type(
        &mut self,
        generic_args: &Option<Vec<GenericArg>>,
        generic_scope: &[String],
    ) -> Option<Type> {
        let args = generic_args.as_ref()?;
        if args.len() != 2 {
            return None;
        }
        let element_ty = match &args[0] {
            GenericArg::Type(t) => self.lower_type_expr(t, generic_scope),
            GenericArg::Const(_) => return None,
            GenericArg::Shape(_) => return None,
        };
        let mut synthesized = None;
        let expr = self.const_arg_expr(&args[1], &mut synthesized)?;
        let size: ConstArg = match &expr.kind {
            ExprKind::Integer(n, _) if *n >= 0 => ConstArg::Literal(narrow_literal_to_i64(*n)),
            // Const generics slice 3 (fork G4): an `Identifier` whose
            // name is a const-generic param in scope flows through
            // as `ConstArg::ConstParam(name)` — the inference solver
            // will substitute when the function is monomorphized.
            ExprKind::Identifier(name) if generic_scope.contains(name) => {
                ConstArg::ConstParam(name.clone())
            }
            // Other shapes (non-literal, non-const-param) route through
            // slice 2's const-expression evaluator: a top-level `const`, or
            // arithmetic over them. A successful evaluation to a
            // non-negative integer becomes a `Literal`; anything else is
            // reported at the argument, and the type is `Error` so the
            // annotation does not also fail every use (B-2026-11-13-22).
            _ => match self.eval_const_expr(expr, &Type::UInt(UIntSize::Usize)) {
                Ok(cv) => match const_value_to_array_size(&cv) {
                    Some(n) => ConstArg::Literal(n as i64),
                    None => {
                        self.type_error(
                            format!(
                                "Array size const-arg must evaluate to a \
                                 non-negative integer; got {}",
                                type_display(&const_value_type(&cv))
                            ),
                            expr.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return Some(Type::Error);
                    }
                },
                Err(e) => {
                    self.report_const_arg_error(e, true);
                    return Some(Type::Error);
                }
            },
        };
        Some(Type::Array {
            element: Box::new(element_ty),
            size,
        })
    }

    /// Lower `Vector[T, N]` to `Type::Vector { element, lanes }`.
    ///
    /// Two structural constraints beyond `Array`'s, both enforced here until
    /// the first-class `Numeric` trait + const-arg evaluator gate land (see
    /// phase-7 line 289 sub-slices):
    ///   - `N` must be a *positive* (`> 0`) lane count — a zero-lane SIMD
    ///     vector has no native representation. (`Array` permits `N == 0`.)
    ///   - `T` must be a primitive numeric type (`i8`…`i128`, `u8`…`u128`,
    ///     `f32`/`f64`). `usize` is excluded per design.md § Portable SIMD
    ///     ("`usize` is not a permitted element type"). A non-numeric `T`
    ///     emits a focused diagnostic. 128-bit lanes ARE permitted again
    ///     (B-2026-08-19-8 stage 5) and classify as `UnsupportedElement` —
    ///     no target has a 128-bit-lane ALU, so `Vector[i128, N]` compiles to
    ///     the scalar fallback, which is design.md § Portable SIMD's own
    ///     worked example.
    pub(super) fn lower_vector_type(
        &mut self,
        generic_args: &Option<Vec<GenericArg>>,
        generic_scope: &[String],
        span: &Span,
    ) -> Option<Type> {
        let args = generic_args.as_ref()?;
        if args.len() != 2 {
            return None;
        }
        let element_ty = match &args[0] {
            GenericArg::Type(t) => self.lower_type_expr(t, generic_scope),
            GenericArg::Const(_) => return None,
            GenericArg::Shape(_) => return None,
        };
        // Element-type constraint: the element must satisfy the built-in
        // `Numeric` trait. A type-param `T` in scope is permitted — the bound
        // is re-checked at monomorphization once the const-arg is concrete.
        if !matches!(element_ty, Type::TypeParam(_))
            && !self.type_satisfies_bound(&element_ty, "Numeric")
        {
            self.type_error(
                format!(
                    "Vector element type must be a primitive numeric type \
                     (i8..i128, u8..u128, f32, f64); got {}",
                    type_display(&element_ty)
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return None;
        }
        // Reuse Array's const-arg parsing shape, then reject N <= 0.
        let mut synthesized = None;
        let expr = self.const_arg_expr(&args[1], &mut synthesized)?;
        let lanes: ConstArg = match &expr.kind {
            ExprKind::Integer(n, _) => {
                if *n <= 0 {
                    self.type_error(
                        format!("Vector lane count must be positive (N > 0); got {}", n),
                        expr.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return None;
                }
                ConstArg::Literal(narrow_literal_to_i64(*n))
            }
            ExprKind::Identifier(name) if generic_scope.contains(name) => {
                ConstArg::ConstParam(name.clone())
            }
            _ => match self.eval_const_expr(expr, &Type::UInt(UIntSize::Usize)) {
                Ok(cv) => match const_value_to_array_size(&cv) {
                    Some(0) | None => {
                        self.type_error(
                            "Vector lane count must evaluate to a positive integer (N > 0)"
                                .to_string(),
                            expr.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return None;
                    }
                    Some(n) => ConstArg::Literal(n as i64),
                },
                Err(e) => {
                    self.report_const_arg_error(e, true);
                    return Some(Type::Error);
                }
            },
        };
        Some(Type::Vector {
            element: Box::new(element_ty),
            lanes,
        })
    }

    /// Walk a type alias chain until reaching a non-alias type. Guards
    /// against cycles (`type A = B; type B = A;`) by tracking visited
    /// names and returning `Type::Error` on re-entry — a later diagnostic
    /// pass can surface the cycle; the important invariant here is
    /// termination.
    fn resolve_alias_deep(&self, name: String, visited: &mut HashSet<String>) -> Type {
        if !visited.insert(name.clone()) {
            return Type::Error;
        }
        let Some(ty) = self.env.type_aliases.get(&name) else {
            return Type::Named {
                name,
                args: Vec::new(),
            };
        };
        if let Type::Named {
            name: inner,
            args: _,
        } = ty
        {
            // `type Result[T] = Result[T, E]` names the outer `Result`.
            if *inner != name && self.env.type_aliases.contains_key(inner) {
                return self.resolve_alias_deep(inner.clone(), visited);
            }
        }
        ty.clone()
    }

    /// Instantiate a generic type alias at a use site: substitute the
    /// supplied generic args into the already-resolved `body`, arity-check
    /// the argument count against the alias's declared parameters, and
    /// enforce each parameter's trait bounds against the corresponding
    /// argument (design.md § Type Aliases / v60 item 50).
    ///
    /// Bounds on an argument that is itself a generic type parameter in
    /// scope are deferred — they re-check at monomorphization once the
    /// parameter is concrete, mirroring `lower_vector_type`'s `Numeric`
    /// rule. Substitution is what makes `Pair[i64]` actually carry `i64`:
    /// without it the body keeps `TypeParam("T")`, which unifies with
    /// anything and silently swallows real type errors.
    fn instantiate_alias(
        &mut self,
        alias_name: &str,
        params: &GenericParams,
        body: Type,
        path: &PathExpr,
        generic_scope: &[String],
    ) -> Type {
        let supplied =
            self.lower_generic_args_named(&path.generic_args, generic_scope, Some(alias_name));
        let expected = params.params.len();
        if supplied.len() != expected {
            self.type_error(
                format!(
                    "type alias '{}' expects {} type argument{}, but {} {} supplied",
                    alias_name,
                    expected,
                    if expected == 1 { "" } else { "s" },
                    supplied.len(),
                    if supplied.len() == 1 { "was" } else { "were" },
                ),
                path.span,
                TypeErrorKind::TypeMismatch,
            );
        }
        let mut subs: HashMap<String, SubstValue> = HashMap::new();
        for (i, (param, arg)) in params.params.iter().zip(supplied.iter()).enumerate() {
            // The argument that fails a bound is where the error points,
            // as design.md's example does (`Counts[f64]` at `f64`,
            // B-2026-12-02-258); the whole path when it has no span.
            let arg_span = match path.generic_args.as_ref().and_then(|a| a.get(i)) {
                Some(GenericArg::Type(t)) => t.span,
                Some(GenericArg::Const(e)) => e.span,
                Some(GenericArg::Shape(l)) => l.span,
                None => path.span,
            };
            if !matches!(arg, Type::TypeParam(_)) {
                // design.md § Type aliases: one error naming the parameter's
                // whole bound, `'f64' does not satisfy 'T: Eq + Hash' required
                // by alias 'Counts'` (B-2026-11-04-60; it was one per bound).
                let traits: Vec<&String> =
                    param.bounds.iter().filter_map(|b| b.path.last()).collect();
                if traits.iter().any(|t| !self.type_satisfies_bound(arg, t)) {
                    self.type_error(
                        format!(
                            "'{}' does not satisfy '{}: {}' required by alias '{}'",
                            type_display(arg),
                            param.name,
                            traits
                                .iter()
                                .map(|t| t.as_str())
                                .collect::<Vec<_>>()
                                .join(" + "),
                            alias_name,
                        ),
                        arg_span,
                        TypeErrorKind::TypeAliasBoundNotSatisfied,
                    );
                }
            }
            // B-2026-11-19-9: an argument that is the enclosing item's own
            // parameter needs the bound declared on it, as a bounded
            // struct's argument does (adt_bounds.rs); the bound is part of
            // the alias's interface, checked at every use (design.md § Type
            // aliases).
            if let Type::TypeParam(p) = arg {
                if self.enclosing_bounds.contains_key(p)
                    && path.span.offset < self.program.library_start.unwrap_or(usize::MAX)
                    && !self.current_fn_stdlib_origin
                {
                    let missing: Vec<&str> = param
                        .bounds
                        .iter()
                        .filter_map(|b| b.path.last())
                        .filter(|t| !self.type_param_satisfies_bound(p, t))
                        .map(String::as_str)
                        .collect();
                    if !missing.is_empty()
                        && self
                            .checked_adt_writes
                            .insert(crate::resolver::SpanKey::from_span(&path.span))
                    {
                        let missing = missing.join(" + ");
                        let message = format!(
                            "alias '{alias_name}' requires its parameter '{}' to implement \
                             '{missing}', but the type parameter '{p}' given for it is not \
                             bounded by '{missing}': declare `{p}: {missing}` where `{p}` is \
                             declared",
                            param.name
                        );
                        let fix =
                            self.param_bound_edit(path.span.offset, p, &missing)
                                .map(|edit| {
                                    let at = self
                                        .param_decl_span(path.span.offset, p)
                                        .unwrap_or(path.span);
                                    super::FixIt {
                                        span: Span {
                                            offset: edit.offset,
                                            length: edit.length,
                                            line: at.line,
                                            column: at.column,
                                        },
                                        replacement: edit.replacement,
                                    }
                                });
                        match fix {
                            Some(f) => self.type_error_with_fix_it(
                                message,
                                path.span,
                                TypeErrorKind::TypeAliasBoundNotSatisfied,
                                f,
                            ),
                            None => self.type_error(
                                message,
                                path.span,
                                TypeErrorKind::TypeAliasBoundNotSatisfied,
                            ),
                        }
                    }
                }
            }
            subs.insert(param.name.clone(), SubstValue::Type(arg.clone()));
        }
        substitute_type_params(&body, &subs)
    }

    /// Lower `Slice[T]` to `Type::Slice { element, mutable: false }`.
    /// The `mut Slice[T]` form is produced by the parser when it sees the
    /// `mut` modifier; path-type lowering always yields the read-only form.
    fn lower_slice_type(
        &mut self,
        generic_args: &Option<Vec<GenericArg>>,
        generic_scope: &[String],
    ) -> Option<Type> {
        let args = generic_args.as_ref()?;
        if args.len() != 1 {
            return None;
        }
        let element_ty = match &args[0] {
            GenericArg::Type(t) => self.lower_type_expr(t, generic_scope),
            GenericArg::Const(_) => return None,
            GenericArg::Shape(_) => return None,
        };
        Some(Type::Slice {
            element: Box::new(element_ty),
            mutable: false,
        })
    }

    pub(super) fn primitive_type(&self, name: &str) -> Option<Type> {
        match name {
            "i8" => Some(Type::Int(IntSize::I8)),
            "i16" => Some(Type::Int(IntSize::I16)),
            "i32" => Some(Type::Int(IntSize::I32)),
            "i64" => Some(Type::Int(IntSize::I64)),
            "i128" => Some(Type::Int(IntSize::I128)),
            "u8" => Some(Type::UInt(UIntSize::U8)),
            "u16" => Some(Type::UInt(UIntSize::U16)),
            "u32" => Some(Type::UInt(UIntSize::U32)),
            "u64" => Some(Type::UInt(UIntSize::U64)),
            "u128" => Some(Type::UInt(UIntSize::U128)),
            "usize" => Some(Type::UInt(UIntSize::Usize)),
            "isize" => Some(Type::Int(IntSize::Isize)),
            "f16" => Some(Type::Float(FloatSize::F16)),
            "bf16" => Some(Type::Float(FloatSize::BF16)),
            "f32" => Some(Type::Float(FloatSize::F32)),
            "f64" => Some(Type::Float(FloatSize::F64)),
            "bool" => Some(Type::Bool),
            "char" => Some(Type::Char),
            // The bottom type, of a function that never returns
            // (`std.process.exit`, design.md § Never).
            "Never" => Some(Type::Never),
            "String" => Some(Type::Str),
            // `Str` is the spec's name for the string view, `StringSlice`
            // (docs/library/strings.md; core-semantics §5.2).
            "Str" => Some(Type::Named {
                name: "StringSlice".to_string(),
                args: vec![],
            }),
            // F32/F64/F16/Bf16 are stdlib total-order wrappers (NaN sorts last, implements Eq/Ord/Hash)
            "F32" => Some(Type::Named {
                name: "F32".to_string(),
                args: vec![],
            }),
            "F64" => Some(Type::Named {
                name: "F64".to_string(),
                args: vec![],
            }),
            "F16" => Some(Type::Named {
                name: "F16".to_string(),
                args: vec![],
            }),
            "Bf16" => Some(Type::Named {
                name: "Bf16".to_string(),
                args: vec![],
            }),
            _ => None,
        }
    }

    /// True when `name` is a generic param of the function/impl body currently
    /// being checked. `enclosing_bounds` is pre-populated with every generic
    /// param name (bounded or not — see `collect_param_bounds`), so its keys
    /// are the "names in scope" set. Used to recognize a shape-dim identifier
    /// (`Tensor[f32, [D]]`) as a bound shape param in a BODY annotation, where
    /// the passed `generic_scope` is empty (the signature path threads the full
    /// `gp` list instead). Kept to SHAPE-dim resolution only — body type-param
    /// spelling stays the bare `Named{"T"}` form downstream code relies on.
    /// The expression a const-generic length argument (`Array[T, n]`,
    /// `Vector[T, n]`) stands for. The parser routes a lone name to
    /// `GenericArg::Type`, since it cannot tell a type parameter from a
    /// const; such a name is rebuilt here as an identifier in `slot`, so a
    /// top-level `const` evaluates and anything else reaches the
    /// const-argument report (B-2026-11-13-22). `None` for a type that is
    /// not a lone name, or a shape argument.
    fn const_arg_expr<'e>(
        &self,
        arg: &'e GenericArg,
        slot: &'e mut Option<Expr>,
    ) -> Option<&'e Expr> {
        match arg {
            GenericArg::Const(expr) => Some(expr),
            GenericArg::Type(te) => {
                let TypeKind::Path(p) = &te.kind else {
                    return None;
                };
                if p.segments.len() != 1 || p.generic_args.is_some() || p.effect_args.is_some() {
                    return None;
                }
                Some(slot.insert(Expr {
                    kind: ExprKind::Identifier(p.segments[0].clone()),
                    span: te.span,
                    id: crate::ids::NodeId::DUMMY,
                }))
            }
            GenericArg::Shape(_) => None,
        }
    }

    /// The value of a struct's or enum's `const` generic argument: a literal,
    /// a `const` parameter in scope (`Buf[N]` in an `impl[const N: i64]`), or
    /// a constant expression (`Buf[SIZE]`, `Buf[2 + 1]`). `None` once the
    /// argument is reported (B-2026-11-13-80).
    fn lower_user_const_arg(
        &mut self,
        arg: &GenericArg,
        generic_scope: &[String],
    ) -> Option<ConstArg> {
        let mut synthesized = None;
        let Some(expr) = self.const_arg_expr(arg, &mut synthesized) else {
            let span = match arg {
                GenericArg::Type(t) => t.span,
                GenericArg::Const(e) => e.span,
                GenericArg::Shape(l) => l.span,
            };
            self.type_error(
                "a `const` generic parameter takes a compile-time constant value here, \
                 not a type"
                    .to_string(),
                span,
                TypeErrorKind::TypeMismatch,
            );
            return None;
        };
        match &expr.kind {
            ExprKind::Integer(n, _) => Some(ConstArg::Literal(narrow_literal_to_i64(*n))),
            ExprKind::Identifier(name) if generic_scope.contains(name) => {
                Some(ConstArg::ConstParam(name.clone()))
            }
            _ => match self.eval_const_expr(expr, &Type::Int(IntSize::I64)) {
                Ok(cv) => match super::const_eval::const_value_to_i64(&cv) {
                    Some(n) => Some(ConstArg::Literal(n)),
                    None => {
                        self.type_error(
                            format!(
                                "a `const` generic argument must be an integer; got {}",
                                type_display(&const_value_type(&cv))
                            ),
                            expr.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        None
                    }
                },
                Err(e) => {
                    self.report_const_arg_error(e, false);
                    None
                }
            },
        }
    }

    /// Reports a const-generic argument that does not evaluate. A name the
    /// evaluator does not know is reported with design.md § Const generic
    /// parameters' wording, saying whether it is a run-time value (a local
    /// or parameter) or names nothing constant; other evaluation errors keep
    /// their own text (B-2026-11-13-22).
    fn report_const_arg_error(&mut self, e: super::const_eval::ConstEvalError, length: bool) {
        let super::const_eval::ConstEvalError::UndefinedConst { name, span } = e else {
            self.emit_const_eval_error(e);
            return;
        };
        const WHAT: &str = "const generic argument must be a compile-time constant expression";
        let run_time = self.local_scope.lookup(&name).is_some();
        let message = if run_time {
            let hint = if length {
                " (a length known only at run time needs a `Vec`)"
            } else {
                ""
            };
            format!("{WHAT}: `{name}` is a run-time value{hint}")
        } else {
            format!("{WHAT}: `{name}` is not a `const` or a const generic parameter in scope")
        };
        // A signature is lowered before its body's scope exists and again
        // inside it: one report per argument, naming a parameter as the
        // run-time value it is once the second pass can tell.
        if let Some(prior) = self
            .errors
            .iter_mut()
            .find(|e| e.span == span && e.message.starts_with(WHAT))
        {
            if run_time {
                prior.message = message;
            }
            return;
        }
        self.type_error(message, span, TypeErrorKind::TypeMismatch);
    }

    pub(super) fn is_enclosing_generic(&self, name: &str) -> bool {
        self.enclosing_bounds.contains_key(name)
    }

    pub(super) fn generic_param_names(generics: &Option<GenericParams>) -> Vec<String> {
        generics
            .as_ref()
            .map(|g| g.params.iter().map(|p| p.name.clone()).collect())
            .unwrap_or_default()
    }

    /// The positions of `generics`' `const` parameters, when it has one.
    pub(super) fn const_param_positions(generics: &Option<GenericParams>) -> Option<Vec<bool>> {
        let g = generics.as_ref()?;
        if g.params.iter().any(|p| p.is_const) {
            Some(g.params.iter().map(|p| p.is_const).collect())
        } else {
            None
        }
    }

    /// Positional shape-kinded flags for a generic-param list — `Some`
    /// only when at least one param is declared `...S` (Phase 11 Q1).
    /// Keeps `TypeEnv::shape_param_positions` sparse.
    pub(super) fn shape_param_positions(generics: &Option<GenericParams>) -> Option<Vec<bool>> {
        let g = generics.as_ref()?;
        if g.params.iter().any(|p| p.is_variadic_shape) {
            Some(g.params.iter().map(|p| p.is_variadic_shape).collect())
        } else {
            None
        }
    }

    /// Collect inline + where-clause trait bounds keyed by the generic param's
    /// textual name. Mirrors the resolver's per-symbol `generic_param_bounds`
    /// map but is name-keyed so callers can look up bounds for a
    /// `Type::TypeParam(name)` directly. Pure AST walk — no symbol-table
    /// lookup needed.
    pub(super) fn collect_param_bounds(
        generics: &Option<GenericParams>,
        where_clause: &Option<WhereClause>,
    ) -> HashMap<String, Vec<crate::ast::TraitBound>> {
        let mut map: HashMap<String, Vec<crate::ast::TraitBound>> = HashMap::new();
        // Pre-populate with every generic param name (empty bound vec
        // when none were declared). Callers rely on `enclosing_bounds`
        // doubling as the "names in scope" set — sub-step 2a's
        // unsolved-T diagnostic uses `keys()` to skip type params that
        // belong to an enclosing function/impl. Pre-2a callers used
        // `.get(name)?` and short-circuited on absence; with always-
        // present entries they get `Some(vec![])` and proceed to find
        // no matching trait-bound candidates — same final outcome.
        if let Some(ref gp) = generics {
            for param in &gp.params {
                let entry = map.entry(param.name.clone()).or_default();
                entry.extend(param.bounds.iter().cloned());
            }
        }
        if let Some(ref wc) = where_clause {
            for c in &wc.constraints {
                if let WhereConstraint::TypeBound {
                    type_name, bounds, ..
                } = c
                {
                    map.entry(type_name.clone())
                        .or_default()
                        .extend(bounds.iter().cloned());
                }
            }
        }
        map
    }

    /// The bounds the traits bounding each enclosing parameter declare on
    /// their non-generic associated types (`type Hasher: Hasher;`), keyed
    /// by `(P, Assoc)` as [`Self::collect_proj_bounds`] keys a where
    /// clause's; a supertrait's declarations count.
    pub(super) fn declared_proj_bounds(
        &self,
    ) -> Vec<((String, String), Vec<crate::ast::TraitBound>)> {
        let mut out = Vec::new();
        for (param, bounds) in &self.enclosing_bounds {
            let mut seen = std::collections::HashSet::new();
            for b in bounds {
                let Some(name) = b.path.last() else { continue };
                for t in self.env.supertrait_closure_traits(name) {
                    if !seen.insert(t.clone()) {
                        continue;
                    }
                    let Some(info) = self.env.traits.get(&t) else {
                        continue;
                    };
                    for d in &info.assoc_type_decls {
                        if d.generic_params.is_none() && !d.bounds.is_empty() {
                            out.push(((param.clone(), d.name.clone()), d.bounds.clone()));
                        }
                    }
                }
            }
        }
        out
    }

    /// The `where P.Assoc: Trait` bounds of a where clause, keyed by
    /// `(P, Assoc)`; see `enclosing_proj_bounds`.
    pub(super) fn collect_proj_bounds(
        where_clause: &Option<WhereClause>,
    ) -> Vec<((String, String), Vec<crate::ast::TraitBound>)> {
        let Some(wc) = where_clause else {
            return Vec::new();
        };
        wc.constraints
            .iter()
            .filter_map(|c| match c {
                WhereConstraint::ProjectionBound {
                    projection, bounds, ..
                } => match &projection.kind {
                    TypeKind::Path(p) if p.segments.len() == 2 && p.generic_args.is_none() => {
                        Some((
                            (p.segments[0].clone(), p.segments[1].clone()),
                            bounds.clone(),
                        ))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// The `where P.Assoc = T` equalities of a where clause, keyed by
    /// `(P, Assoc, Trait)`; see `enclosing_assoc_eqs`. One written in the
    /// `where` clause names the one bound on `P` that declares `Assoc`.
    pub(super) fn collect_assoc_eqs(
        &self,
        where_clause: &Option<WhereClause>,
    ) -> Vec<(super::AssocEqKey, crate::ast::TypeExpr)> {
        let Some(wc) = where_clause else {
            return Vec::new();
        };
        wc.constraints
            .iter()
            .filter_map(|c| match c {
                WhereConstraint::AssocTypeEq {
                    type_name,
                    assoc_name,
                    ty,
                    trait_name,
                    ..
                } => {
                    let of = trait_name
                        .clone()
                        .or_else(|| self.declaring_bound_trait(wc, type_name, assoc_name))
                        .or_else(|| self.enclosing_assoc_trait(type_name, assoc_name));
                    Some(((type_name.clone(), assoc_name.clone(), of), ty.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// `assoc` of the impl of `tr` for the type named `name` with
    /// `receiver_args`, its own generic parameters bound to them: the one
    /// impl whose written target matches the receiver. `None` when there is
    /// no such impl, more than one, or the impl does not bind `assoc` itself.
    fn trait_impl_assoc(
        &self,
        name: &str,
        tr: &str,
        assoc: &str,
        receiver_args: &[Type],
    ) -> Option<Type> {
        let mut found = self.env.impls.iter().enumerate().filter_map(|(i, imp)| {
            if imp.target_type != name || imp.trait_name.as_deref() != Some(tr) {
                return None;
            }
            if !imp.target_args.is_empty()
                && !super::types::impl_args_match(&imp.target_args, receiver_args)
            {
                return None;
            }
            let t = self
                .env
                .impl_own_assoc_types
                .get(&i)?
                .iter()
                .find(|(a, _)| a == assoc)
                .map(|(_, t)| t.clone())?;
            let subs: HashMap<String, SubstValue> = imp
                .target_generic_args
                .iter()
                .zip(receiver_args)
                .filter_map(|(w, r)| match w {
                    Type::TypeParam(p) => Some((p.clone(), SubstValue::Type(r.clone()))),
                    _ => None,
                })
                .collect();
            Some(substitute_type_params(&t, &subs))
        });
        let t = found.next()?;
        found.next().is_none().then_some(t)
    }

    /// Walk `ty` and resolve any `AssocProjection { param, assoc, args,
    /// receiver_args }` nodes whose `param` (after substitution it holds
    /// the concrete receiver's bare type name) has an entry in
    /// `impl_assoc_types`. This is called after `substitute_type_params`
    /// so that `T.Item` first gets its `T` replaced by the concrete
    /// receiver (base name in `param`, args in `receiver_args`), then
    /// gets resolved to the actual associated type.
    ///
    /// GAT slice 5 — two-sided substitution: when the lookup hits, the
    /// resolver builds a substitution map from BOTH
    /// (a) the struct's `generic_params` zipped with the projection's
    ///     `receiver_args` — substituting impl-side TypeParams in the
    ///     template (e.g., the `T` in `Pair[T, U]` for an impl
    ///     `impl[T] Functor for Wrapper[T] { type Mapped[U] = Pair[T, U] }`),
    /// AND
    /// (b) the entry's `gat_params` zipped with the projection's own `args` —
    ///     substituting GAT-side TypeParams (the `U` in the same example).
    /// The substitution runs once on the template, yielding the concrete
    /// resolved type. If no entry is found, the projection is reconstructed
    /// with the args/receiver_args recursively resolved so the consumer
    /// sees a well-formed projection node.
    pub(super) fn resolve_assoc_projections(&self, ty: &Type) -> Type {
        fn nested_borrow(ty: &Type) -> bool {
            match ty {
                Type::Ref(inner) | Type::MutRef(inner) => {
                    matches!(**inner, Type::Ref(_) | Type::MutRef(_)) || nested_borrow(inner)
                }
                Type::Tuple(elems) => elems.iter().any(nested_borrow),
                Type::Named { args, .. } => args.iter().any(nested_borrow),
                Type::Array { element, .. } | Type::Slice { element, .. } => nested_borrow(element),
                Type::Weak(inner) | Type::Pointer { inner, .. } => nested_borrow(inner),
                Type::Function {
                    params,
                    return_type,
                    ..
                }
                | Type::OnceFunction {
                    params,
                    return_type,
                    ..
                } => params.iter().any(nested_borrow) || nested_borrow(return_type),
                _ => false,
            }
        }
        if !super::exprs::type_contains_assoc_projection(ty) && !nested_borrow(ty) {
            return ty.clone();
        }
        match ty {
            Type::AssocProjection {
                param,
                assoc,
                args,
                receiver_args,
                trait_name,
            } => {
                let resolved_args: Vec<Type> = args
                    .iter()
                    .map(|a| self.resolve_assoc_projections(a))
                    .collect();
                let resolved_recv_args: Vec<Type> = receiver_args
                    .iter()
                    .map(|a| self.resolve_assoc_projections(a))
                    .collect();
                // A projection that names its trait reads that trait's impl
                // (B-2026-10-27-18): `V`'s `Add` and `Mul` impls each bind
                // an `Output`, which the type-keyed table holds one of.
                if let Some(t) = trait_name
                    .as_deref()
                    .and_then(|tr| self.trait_impl_assoc(param, tr, assoc, &resolved_recv_args))
                {
                    return self.resolve_assoc_projections(&t);
                }
                if let Some(entry) = self
                    .env
                    .impl_assoc_types
                    .get(&(param.clone(), assoc.clone()))
                {
                    // Build the two-sided substitution map. Impl-side
                    // params come from the struct's `generic_params`
                    // paired with the projection's `receiver_args` —
                    // mirroring the `element_type_of` substitution
                    // pattern. GAT-side params come from the entry's
                    // own `gat_params` list paired with the
                    // projection's `args`. If the lengths don't match
                    // (arity mismatch — should be caught upstream as
                    // an error), zip truncates silently and the rest
                    // of the template is left with unsolved TypeParams,
                    // which downstream typechecking will surface.
                    let mut subs: HashMap<String, SubstValue> = HashMap::new();
                    if let Some(info) = self.env.structs.get(param) {
                        for (p, a) in info.generic_params.iter().zip(resolved_recv_args.iter()) {
                            subs.insert(p.clone(), SubstValue::Type(a.clone()));
                        }
                    }
                    for (p, a) in entry.gat_params.iter().zip(resolved_args.iter()) {
                        subs.insert(p.clone(), SubstValue::Type(a.clone()));
                    }
                    let substituted = substitute_type_params(&entry.ty, &subs);
                    // Recursively resolve in case the substituted type
                    // contains further projections (e.g., when the
                    // template's RHS itself references an assoc type).
                    self.resolve_assoc_projections(&substituted)
                } else if let Some(t) = self
                    .primitive_type(param)
                    .filter(|t| assoc == "Output" && (is_numeric(t) || *t == Type::Bool))
                {
                    // B-2026-10-15-76 — a number's (or `bool`'s) operator
                    // impls all have `Output = Self` (design.md § Operator
                    // traits, "Mixed numeric types"), and it implements no
                    // other trait with an `Output`, so `T.Output` at `i64`
                    // is `i64`.
                    t
                } else {
                    Type::AssocProjection {
                        param: param.clone(),
                        assoc: assoc.clone(),
                        args: resolved_args,
                        receiver_args: resolved_recv_args,
                        trait_name: trait_name.clone(),
                    }
                }
            }
            Type::Tuple(elems) => Type::Tuple(
                elems
                    .iter()
                    .map(|e| self.resolve_assoc_projections(e))
                    .collect(),
            ),
            Type::Array { element, size } => Type::Array {
                element: Box::new(self.resolve_assoc_projections(element)),
                size: size.clone(),
            },
            Type::Slice { element, mutable } => Type::Slice {
                element: Box::new(self.resolve_assoc_projections(element)),
                mutable: *mutable,
            },
            Type::Ref(inner) => super::inference::ref_of(self.resolve_assoc_projections(inner)),
            Type::MutRef(inner) => {
                super::inference::mut_ref_of(self.resolve_assoc_projections(inner))
            }
            Type::Weak(inner) => Type::Weak(Box::new(self.resolve_assoc_projections(inner))),
            Type::Pointer { is_mut, inner } => Type::Pointer {
                is_mut: *is_mut,
                inner: Box::new(self.resolve_assoc_projections(inner)),
            },
            Type::Named { name, args } => Type::Named {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|a| self.resolve_assoc_projections(a))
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
                    .map(|p| self.resolve_assoc_projections(p))
                    .collect(),
                return_type: Box::new(self.resolve_assoc_projections(return_type)),
            },
            Type::OnceFunction {
                params,
                return_type,
                cross_task,
            } => Type::OnceFunction {
                cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
                params: params
                    .iter()
                    .map(|p| self.resolve_assoc_projections(p))
                    .collect(),
                return_type: Box::new(self.resolve_assoc_projections(return_type)),
            },
            _ => ty.clone(),
        }
    }

    /// Return the element type produced when iterating over `ty`.
    ///
    /// For built-in collection types this consults `impl_assoc_types` keyed by
    /// `(type_name, "Item")`, then substitutes any `TypeParam` placeholders
    /// using the struct's declared `generic_params` paired with the concrete
    /// type arguments from `ty`. Falls back to `ty` itself for unknown types
    /// so the rest of the type checker can proceed without a hard error.
    /// False only for a `for` iterable that cannot iterate: a scalar, a
    /// tuple, a function, or a named type with no `Item` and no `Iterator`
    /// or `IntoIterator` impl. Anything not yet known (an inference variable,
    /// a type parameter, a projection, an `impl Trait`) may still iterate.
    pub(super) fn for_iterable_may_iterate(&self, ty: &Type) -> bool {
        let mut base = ty;
        loop {
            match base {
                Type::Ref(inner) | Type::MutRef(inner) => base = inner,
                Type::Refinement { base: inner, .. } => base = inner,
                _ => break,
            }
        }
        match base {
            Type::Int(_)
            | Type::UInt(_)
            | Type::Float(_)
            | Type::Bool
            | Type::Char
            | Type::Unit
            | Type::Tuple(_)
            | Type::Function { .. }
            | Type::OnceFunction { .. } => false,
            Type::Named { name, args } => {
                name == "StringSlice"
                    || self.type_param_name(base).is_some()
                    || self
                        .env
                        .impl_assoc_types
                        .contains_key(&(name.clone(), "Item".to_string()))
                    || self.env.has_impl("Iterator", name, args)
                    || self.env.has_impl("IntoIterator", name, args)
            }
            _ => true,
        }
    }

    /// A named type that implements `IntoIterator` and not `Iterator`: a
    /// value `for` cannot take (B-2026-10-20-32).
    pub(super) fn only_into_iterator(&self, ty: &Type) -> bool {
        match ty {
            // A collection is `IntoIterator` and borrowed by `for`.
            Type::Named { name, .. }
                if matches!(
                    name.as_str(),
                    "Vec" | "VecDeque" | "Set" | "SortedSet" | "Map" | "SortedMap"
                ) =>
            {
                false
            }
            // A type that is `Iterable` too is borrowed through it, as a
            // collection is (design.md § `Iterator` and `Iterable`,
            // B-2026-11-08-76).
            Type::Named { name, args } => {
                self.env.has_impl("IntoIterator", name, args)
                    && !self.env.has_impl("Iterator", name, args)
                    && !self.env.has_impl("Iterable", name, args)
            }
            _ => false,
        }
    }

    /// The item a `for` over `ty` binds when `ty` (or the type a borrow of
    /// it names) has an `Iterable` impl and is not an `Iterator`: the impl's
    /// `Item`, as written, whatever the borrow (design.md § `Iterator` and
    /// `Iterable`, B-2026-10-27-11).
    pub(super) fn iterable_item(&self, ty: &Type) -> Option<Type> {
        let mut base = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = base {
            base = inner;
        }
        let Type::Named { name, args } = base else {
            return None;
        };
        if self.env.has_impl("Iterator", name, args) {
            return None;
        }
        // A library collection's `for` is typed by its own path, which
        // copies a `Copy` element out (`for x in v` over `Vec[i64]` binds an
        // `i64`); its `Iterable` impl is there for a generic bound
        // (B-2026-10-27-28).
        if Self::for_iterable_is_core_collection(base) || name == "VecDeque" {
            return None;
        }
        let (i, _) = self.env.impls.iter().enumerate().find(|(_, imp)| {
            imp.trait_name.as_deref() == Some("Iterable") && &imp.target_type == name
        })?;
        let item = self
            .env
            .impl_own_assoc_types
            .get(&i)?
            .iter()
            .find(|(n, _)| n == "Item")?
            .1
            .clone();
        let generic_params: &[String] = self
            .env
            .structs
            .get(name)
            .map(|s| s.generic_params.as_slice())
            .unwrap_or(&[]);
        let subs: HashMap<String, SubstValue> = generic_params
            .iter()
            .zip(args.iter())
            .map(|(p, a)| (p.clone(), SubstValue::Type(a.clone())))
            .collect();
        Some(self.resolve_assoc_projections(&substitute_type_params(&item, &subs)))
    }

    pub(super) fn element_type_of(&self, ty: &Type) -> Type {
        // Strings iterate as `char` BY VALUE — a `char` is a Copy scalar decoded
        // from the UTF-8 storage, not a borrow into it — so `for c in s` and
        // `for c in (ref/mut ref String)` all bind `c: char`, never `String` /
        // `ref String`. Peel any borrow first so the borrowed forms don't fall to
        // the `Ref`/`MutRef` arms below (which would re-wrap to `ref char`).
        // Without this, `String`/`Str` fell through to the `_ => ty.clone()` tail
        // and `for c in s` mistyped `c` as the whole `String` — a typechecker/
        // codegen MISMATCH, since `compile_for_string_chars` already binds the
        // codepoint as `char` (warning under `karac run`, hard error under
        // `karac build` the moment `c` is used as a char). B-2026-06-18-2.
        {
            let mut base = ty;
            while let Type::Ref(inner) | Type::MutRef(inner) = base {
                base = inner;
            }
            // The view is also spelled as the named `StringSlice`.
            if matches!(base, Type::Str)
                || matches!(base, Type::Named { name, args } if name == "StringSlice" && args.is_empty())
            {
                return Type::Char;
            }
        }
        match ty {
            // Borrowed collections (`for w in (ref Vec[T])` / `mut ref`):
            // iterating a borrow yields *borrowed* elements (design.md's
            // iteration table: `Vec[T].iter()` Item is `ref T`). Recurse to
            // the collection's element type, then re-wrap in the same borrow
            // form so the loop variable is `ref T` / `mut ref T`, not owned
            // `T`. Two failures this prevents:
            //   * Mistyping: without unwrapping, `for w in words` over a
            //     `ref Vec[String]` param binds `w` to the whole
            //     `ref Vec<String>`, so element-as-String uses (`map.get(w)`,
            //     `w.clone()`) fail (warning under `karac run`, hard error
            //     under `karac build`).
            //   * Unsoundness: unwrapping to owned `T` would let `out.push(w)`
            //     move an element *out of a borrowed collection*. Keeping the
            //     borrow form rejects the move (and forces an explicit
            //     `.clone()`), matching the move-out-of-borrow rule.
            Type::Ref(inner) => {
                let elem = self.element_type_of(inner);
                // A borrowed Copy *scalar* element (`for x in (ref Vec[i64])`,
                // and the inner loop of a nested `ref Vec[Vec[i64]]`) binds BY
                // VALUE as the bare scalar, NOT `ref i64`. Copying a scalar out
                // of a shared borrow is not a move, so it is sound, it keeps the
                // element usable in arithmetic (`total + x`), and it matches
                // both `Slice[i64]` iteration (yields `i64`) and the `Str` →
                // `char` peel above. Without this the inner element was `ref
                // i64`, which arithmetic does not auto-deref — `total + x`
                // warned under `karac run` but HARD-errored under `karac build`,
                // a run/build divergence. Aggregates (`ref Vec[i64]`, `ref
                // String`, structs) keep the borrow form so the move-out-of-
                // borrow rejection above still fires. The `mut ref` arm below
                // unwraps scalars the SAME way (B-2026-06-30-6): bare `for` is
                // read-only shared iteration regardless of the collection's own
                // borrow form (design.md line 2739 — `for x in c` desugars to
                // `c.iter()`), so a `mut ref Vec[i64]` element is a by-value
                // `i64` too, never `mut ref i64`. B-2026-06-30-4.
                if is_borrow_copy_scalar(&elem) {
                    elem
                } else {
                    Type::Ref(Box::new(elem))
                }
            }
            Type::MutRef(inner) => {
                // Bare `for` over a `mut ref` collection is STILL shared /
                // read-only iteration: design.md § Iteration (line 2739) —
                // `for x in collection` desugars to `collection.iter()`, which
                // borrows and yields `ref T`, REGARDLESS of the collection's own
                // borrow form (line 2758 reaffirms: "bare `for` calls `.iter()`
                // (which borrows)"). Mutable iteration is the explicit
                // `.iter_mut()` path (`for x in xs.iter_mut()` → `mut ref T`),
                // not bare `for`. So a `mut ref` collection's bare-`for` element
                // is treated exactly like the shared `Type::Ref` arm above: a
                // Copy scalar binds BY VALUE (`for x in (mut ref Vec[i64])` →
                // `x: i64`), keeping it usable in arithmetic. Without this the
                // element was `mut ref i64`, which arithmetic does not auto-
                // deref: `x * 2` warned under `karac run` but HARD-errored under
                // `karac build` — a run/build divergence (the mutable-borrow
                // sibling of B-2026-06-30-4). Binding by value also keeps the
                // loop var's type HONEST: it is a read-only shared element, so a
                // `x = x * 2` write is a plain local reassignment that does NOT
                // reach the collection (bare `for` never mutates — use
                // `xs[i] = ...` over `0..xs.len()`, or the future `.iter_mut()`),
                // and is consistent across run / check / build. Aggregates
                // (`mut ref Vec`, `mut ref String`, structs) keep the borrow
                // form so the move-out-of-borrow rejection is preserved.
                // B-2026-06-30-6.
                let elem = self.element_type_of(inner);
                if is_borrow_copy_scalar(&elem) {
                    elem
                } else {
                    Type::MutRef(Box::new(elem))
                }
            }
            // A refinement type (`type NonEmpty[T] = Vec[T] where
            // self.len() > 0`) is iterated as its BASE. The nominal wrapper
            // exists to gate *construction* (design.md § Refinement Types),
            // not to hide the base's read operations — a refinement declares
            // no `Item` binding of its own, and one over a non-collection
            // base still has no `Item`, so projecting is never wrong here.
            // Without this arm the wrapper fell to the `_ => ty.clone()`
            // tail and `for r in rows` bound `r` to the whole `NonEmpty`,
            // so `r.price` failed with `no field 'price' on type
            // 'NonEmpty'` (B-2026-07-29-26). The borrowed forms reach this
            // arm through the `Ref` / `MutRef` recursion above, so their
            // element keeps the borrow wrapper as usual.
            Type::Refinement { base, .. } => self.element_type_of(base),
            // Primitive borrowed views — element type is the inner type.
            Type::Array { element, .. } | Type::Slice { element, .. } => *element.clone(),
            Type::Named { name, args } => {
                // Look up the "Item" associated type for this collection.
                let Some(entry) = self
                    .env
                    .impl_assoc_types
                    .get(&(name.clone(), "Item".to_string()))
                else {
                    return ty.clone();
                };
                // Build substitution from generic_params → concrete args.
                // Range types store the bound type at args[0] under param "T".
                let generic_params: &[String] = self
                    .env
                    .structs
                    .get(name)
                    .map(|s| s.generic_params.as_slice())
                    .unwrap_or(&[]);
                let subs: HashMap<String, SubstValue> = generic_params
                    .iter()
                    .zip(args.iter())
                    .map(|(p, a)| (p.clone(), SubstValue::Type(a.clone())))
                    .collect();
                // An adaptor's item names its inner iterator's
                // (`type Item = (A.Item, B.Item)` on `Zip[A, B]`), which the
                // substitution leaves as `Counter.Item`: resolve it.
                self.resolve_assoc_projections(&substitute_type_params(&entry.ty, &subs))
            }
            // An `impl Iterator[Item = T]` yields its inline `Item`
            // (B-2026-10-20-32), as a `dyn Iterator[Item = T]` does.
            Type::Existential {
                trait_name,
                assoc_bindings,
                ..
            }
            | Type::Dyn {
                trait_name,
                assoc: assoc_bindings,
                ..
            } if self
                .env
                .supertrait_closure_traits(trait_name)
                .iter()
                .any(|t| t == "Iterator") =>
            {
                assoc_bindings
                    .iter()
                    .find(|(n, _)| n == "Item")
                    .map(|(_, t)| t.clone())
                    .unwrap_or_else(|| ty.clone())
            }
            _ => ty.clone(),
        }
    }
}

/// True for the Copy scalar primitives that bind BY VALUE when iterated out of
/// a borrowed collection — shared `for x in (ref Vec[T])` (B-2026-06-30-4) or
/// mutable `for x in (mut ref Vec[T])` (B-2026-06-30-6). Bare `for` borrows via
/// `.iter()` in both cases (design.md line 2739), so copying a scalar out is
/// not a move: yielding the bare `T` (rather than `ref T` / `mut ref T`) is
/// sound and keeps the loop variable usable in arithmetic — matching `Slice[T]`
/// iteration and the `Str` → `char` peel in `element_type_of`. Aggregates
/// (`Vec`/`String`/struct/enum) are deliberately excluded so their borrow form
/// is preserved and moving an element out of a borrowed collection stays
/// rejected. `Str` is absent because borrowed `String` iteration is already
/// peeled to `char` before the borrow arms run.
fn is_borrow_copy_scalar(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char
    )
}
