//! Generic-bound and where-clause validation.
//!
//! Houses trait-name recognition (`is_known_trait`, `is_trait_alias`,
//! `report_trait_alias_use`), inline-bound validation, where-clause
//! validation, const-param type permittedness checks, and
//! default-parameter-value validation. Lives in a sibling
//! `impl<'a> super::TypeChecker<'a>` block.

use crate::ast::*;
use crate::token::Span;

use super::types::{type_display, IntSize, Type, VariantTypeInfo};
use super::{AssocEqKey, ConstEvalError, TypeErrorKind};
use std::collections::HashSet;

impl<'a> super::TypeChecker<'a> {
    /// Validate where clause constraints: type params exist, trait names are known.
    /// Returns true when `trait_name` is a trait the typechecker recognises:
    /// registered stdlib traits, derive-only builtins, and user-defined traits
    /// in the current program.
    fn is_known_trait(&self, trait_name: &str) -> bool {
        const DERIVE_ONLY_BUILTINS: &[&str] = &[
            "Hash",
            "Clone",
            "Copy",
            "PartialEq",
            "PartialOrd",
            "Debug",
            "Default",
            "Iterator",
            // design.md §15 `mem.zeroed` (FF4).
            "Pod",
        ];
        // `Numeric` and `GpuSafe` are built-in *marker* traits satisfied
        // structurally (not user-derivable, not impl-able). `Numeric` is
        // satisfied by the primitive numeric types and gates SIMD
        // `Vector[T, N]` elements / `fn f[T: Numeric]` bounds
        // (`type_supports_numeric`); `GpuSafe` is the named bound for generic
        // `#[gpu]` functions (design.md § GpuSafe trait), satisfied by the
        // FE-2 structural predicate (`is_gpu_safe_type`).
        if matches!(trait_name, "Numeric" | "GpuSafe") {
            return true;
        }
        // `CrossTask` is the one bound the compiler computes (design.md §
        // `CrossTask`): `T: CrossTask` holds unless `T` reaches a `shared`
        // handle or another task-local type, by `cross_task_safe`'s walk.
        if trait_name == "CrossTask" {
            return true;
        }
        // Function-trait bounds (`F: MutFn(own T) -> U`, design.md § 7):
        // the bound's signature is checked where a value of `F` is called
        // and where an argument is passed for it.
        if matches!(trait_name, "Fn" | "MutFn" | "OnceFn") {
            return true;
        }
        if self.env.traits.contains_key(trait_name)
            || self.env.trait_aliases.contains(trait_name)
            || DERIVE_ONLY_BUILTINS.contains(&trait_name)
            || self.program.items.iter().any(|item| match item {
                Item::TraitDef(t) => t.name == trait_name,
                Item::TraitAlias(t) => t.name == trait_name,
                _ => false,
            })
        {
            return true;
        }
        // B-2026-07-29-10: an ALIASED imported trait (`import doer.{Doer as D}`)
        // is bound locally as `D`, and none of the checks above know that name
        // — a plain `import doer.Doer` registers `Doer` in `env.traits`, but the
        // alias does not. `fn go[T: D]` therefore reported "unknown trait 'D'"
        // for a correct program.
        //
        // Reach the defining module through `type_origins`, the same route
        // B-2026-07-29-9 used for method lookup. Checking the origin module's
        // items directly (rather than re-running the name checks under the
        // canonical name) is what makes this work for a trait that lives only
        // in the module tree and was never registered in `env.traits`.
        self.find_imported_trait_def(trait_name).is_some()
    }

    /// True iff `trait_name` was declared as `trait NAME = bound1 + ...;`
    /// rather than a regular trait. v1 stubs use this to emit
    /// `E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET` at every use site (bound /
    /// where-clause / dyn). Bound substitution lands in P1.
    pub(super) fn is_trait_alias(&self, trait_name: &str) -> bool {
        self.env.trait_aliases.contains(trait_name)
            || self
                .program
                .items
                .iter()
                .any(|item| matches!(item, Item::TraitAlias(t) if t.name == trait_name))
    }

    /// Bound list of a declared trait alias for inclusion in the v1 stub
    /// diagnostic — copy-pasting the bound list back lets the user apply
    /// the workaround directly. Returns `None` when the name is not an
    /// alias or its declaration is not in the current program.
    pub(super) fn trait_alias_bound_list(&self, trait_name: &str) -> Option<String> {
        for item in &self.program.items {
            if let Item::TraitAlias(alias) = item {
                if alias.name == trait_name {
                    let parts: Vec<String> =
                        alias.bounds.iter().map(|b| b.path.join(".")).collect();
                    return Some(parts.join(" + "));
                }
            }
        }
        None
    }

    /// The function type a function-trait bound stands for: its signature,
    /// a `Function` for `Fn` / `MutFn` and a `OnceFunction` for `OnceFn`,
    /// lowered with `scope`'s type parameters.
    pub(super) fn fn_bound_type(
        &mut self,
        bound: &crate::ast::TraitBound,
        scope: &[String],
    ) -> Option<Type> {
        let kind = bound.path.last()?;
        if !matches!(kind.as_str(), "Fn" | "MutFn" | "OnceFn") {
            return None;
        }
        let t = self.lower_type_expr(bound.fn_sig.as_ref()?, scope);
        Some(self.resolve_assoc_projections(&t))
    }

    /// A function value passed for a parameter whose function-trait bound
    /// lends each argument (`map`'s `MutFn(own Self.Item)` over `iter()`,
    /// where the item is a `ref String`) must not take that argument by
    /// value: an owned parameter would move the value out of what it
    /// borrows (core semantics §3.7). A closure there is refused at the move
    /// in its body; a function item was only unified with the bound, so
    /// `w.iter().map(tag)` with `fn tag(s: own String)` passed check and
    /// failed the build's borrow check in the library's `IterMap.next`
    /// (B-2026-11-20-100).
    pub(super) fn report_owned_param_for_lent_slot(&mut self, sig: &Type, arg: &Type, span: Span) {
        let resolve = |t: &Type, subs| {
            super::inference::resolve_type_vars(
                t,
                subs,
                &Default::default(),
                &Default::default(),
                &Default::default(),
            )
        };
        let (Type::Function { params: lent, .. }, Type::Function { params: taken, .. }) = (
            resolve(sig, &self.env.substitutions),
            resolve(arg, &self.env.substitutions),
        ) else {
            return;
        };
        if lent.len() != taken.len() {
            return;
        }
        for (slot, param) in lent.iter().zip(&taken) {
            let (Type::Ref(inner) | Type::MutRef(inner)) = slot else {
                continue;
            };
            let undecided = |t: &Type| {
                matches!(
                    t,
                    Type::Ref(_)
                        | Type::MutRef(_)
                        | Type::TypeVar(_)
                        | Type::TypeParam(_)
                        | Type::Error
                )
            };
            if undecided(param) || undecided(inner) || self.is_copy_type_during_check(param) {
                continue;
            }
            self.type_error(
                format!(
                    "this function takes its parameter as '{}', but each call here lends a '{}': \
                     an owned parameter would move the value out of what it borrows \
                     (core-semantics.md §3.7). Pass a function that borrows it (a bare \
                     parameter), or hand over owned values (`.into_iter()` on the collection, \
                     or `.cloned()`)",
                    type_display(param),
                    type_display(slot)
                ),
                span,
                TypeErrorKind::TypeMismatch,
            );
            return;
        }
    }

    /// The function type of the in-scope type parameter `param`'s
    /// function-trait bound, for calling a value of type `param`.
    pub(super) fn enclosing_fn_bound(&mut self, param: &str) -> Option<Type> {
        let bound = self
            .enclosing_bounds
            .get(param)?
            .iter()
            .find(|b| b.fn_sig.is_some())?
            .clone();
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        self.fn_bound_type(&bound, &scope)
    }

    /// The type a call's argument for the callee's type parameter `param`
    /// is checked against when `param` has a function-trait bound in
    /// `where_clause`: the bound's signature over the call's metavariables,
    /// so a closure argument gets its parameter types from it.
    pub(super) fn call_fn_bound_expectation(
        &mut self,
        param: &str,
        where_clause: Option<&WhereClause>,
        name_to_id: &std::collections::HashMap<String, super::types::TypeVarId>,
        formal_generic_params: Option<&[String]>,
    ) -> Option<Type> {
        let bound = where_clause?.constraints.iter().find_map(|c| match c {
            WhereConstraint::TypeBound {
                type_name, bounds, ..
            } if type_name == param => bounds.iter().find(|b| b.fn_sig.is_some()).cloned(),
            _ => None,
        })?;
        if !matches!(
            bound.path.last().map(String::as_str),
            Some("Fn" | "MutFn" | "OnceFn")
        ) {
            return None;
        }
        // Projections on the callee's parameters (`I.Item`) stay unresolved
        // here: they resolve once the substitution has solved `I`.
        // A parameter that only the bound mentions (`U` in `F: MutFn(T) -> U`
        // when `U` is in no parameter or return type) has no metavariable of
        // the call's. It stays a type parameter, the shape an unsolved
        // metavariable resolves to, and the closure's own type fixes `F`.
        let mut scope: Vec<String> = name_to_id.keys().cloned().collect();
        for p in formal_generic_params.unwrap_or(&[]) {
            if !name_to_id.contains_key(p) {
                scope.push(p.clone());
            }
        }
        let mut t = self.lower_type_expr(bound.fn_sig.as_ref()?, &scope);
        if let Some(receiver_subs) = &self.call_bound_receiver_subs {
            t = super::inference::substitute_type_params(&t, receiver_subs);
        }
        t = self.normalize_enclosing_assoc_eqs(&t);
        let subs: std::collections::HashMap<String, super::types::SubstValue> = name_to_id
            .iter()
            .map(|(n, id)| {
                // A parameter the arguments already solved is substituted
                // with its solution, so a projection on it (`I.Item`)
                // resolves; an unsolved one stays its metavariable.
                let solved = super::inference::resolve_type_vars(
                    &Type::TypeVar(*id),
                    &self.env.substitutions,
                    &Default::default(),
                    &self.env.const_substitutions,
                    &Default::default(),
                );
                (n.clone(), super::types::SubstValue::Type(solved))
            })
            .collect();
        let t = super::inference::substitute_type_params(&t, &subs);
        let t = self.resolve_assoc_projections(&t);
        Some(self.normalize_enclosing_assoc_eqs(&t))
    }

    /// The traits among `bounds` and their supertraits that declare the
    /// associated type `assoc`, each once: the traits a projection `T.assoc`
    /// can name (design.md § Associated types, "A projection names one
    /// trait's type"; B-2026-10-27-18).
    pub(super) fn assoc_declaring_traits<'b>(
        &self,
        bounds: impl IntoIterator<Item = &'b str>,
        assoc: &str,
    ) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut stack: Vec<String> = bounds.into_iter().map(str::to_string).collect();
        while let Some(t) = stack.pop() {
            if !seen.insert(t.clone()) {
                continue;
            }
            let Some(info) = self.env.traits.get(t.as_str()) else {
                continue;
            };
            if info.assoc_types.iter().any(|a| a == assoc) {
                if !out.contains(&t) {
                    out.push(t);
                }
                continue;
            }
            stack.extend(info.supertraits.iter().cloned());
        }
        out.sort();
        out
    }

    /// The one trait among `param`'s in-scope bounds that declares `assoc`.
    pub(super) fn enclosing_assoc_trait(&self, param: &str, assoc: &str) -> Option<String> {
        let bounds = self.enclosing_bounds.get(param)?;
        let traits = self.assoc_declaring_traits(
            bounds
                .iter()
                .filter(|b| b.fn_sig.is_none())
                .filter_map(|b| b.path.last().map(String::as_str)),
            assoc,
        );
        let [t] = traits.as_slice() else {
            return None;
        };
        Some(t.clone())
    }

    /// The trait a written `param.assoc` names: the one among `param`'s
    /// in-scope bounds that declares `assoc`. When several do, the
    /// projection is ambiguous, an error where it is written
    /// (`E_AMBIGUOUS_ASSOC_TYPE`, design.md § Associated types).
    pub(super) fn written_assoc_trait(
        &mut self,
        param: &str,
        assoc: &str,
        span: Span,
    ) -> Option<String> {
        let bounds = self.enclosing_bounds.get(param)?;
        let traits = self.assoc_declaring_traits(
            bounds
                .iter()
                .filter(|b| b.fn_sig.is_none())
                .filter_map(|b| b.path.last().map(String::as_str)),
            assoc,
        );
        match traits.as_slice() {
            [t] => Some(t.clone()),
            [] => None,
            _ => {
                self.report_ambiguous_assoc(param, assoc, &traits, span);
                None
            }
        }
    }

    /// `E_AMBIGUOUS_ASSOC_TYPE` for `param.assoc`, which each of `traits`
    /// declares; once per written span.
    pub(super) fn report_ambiguous_assoc(
        &mut self,
        param: &str,
        assoc: &str,
        traits: &[String],
        span: Span,
    ) {
        if !self
            .ambiguous_assoc_reported
            .insert(crate::resolver::SpanKey::from_span(&span))
        {
            return;
        }
        let names: Vec<String> = traits.iter().map(|t| format!("`{t}`")).collect();
        let (last, rest) = names.split_last().expect("two or more");
        let fixes: Vec<String> = traits
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{t}[{assoc} = A{i}]"))
            .collect();
        self.type_error(
            format!(
                "error[E_AMBIGUOUS_ASSOC_TYPE]: `{param}.{assoc}` is ambiguous: {} and {last} on \
                 '{param}' each declare `{assoc}`, and a projection names one trait's type \
                 (design.md § Associated types). Fix each on its bound instead, `{}`; when the \
                 type must stay open, name it with a type parameter: `{param}: {}` with `{}` \
                 among the generic parameters",
                rest.join(", "),
                fixes[0],
                fixes.join(" + "),
                (0..traits.len())
                    .map(|i| format!("A{i}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            span,
            TypeErrorKind::TypeMismatch,
        );
    }

    /// `param.Trait.assoc` written as a type: there is no qualified spelling
    /// of a projection (design.md §9 Associated types, B-2026-11-24-22).
    /// Once per written span.
    pub(super) fn report_qualified_assoc(
        &mut self,
        param: &str,
        trait_name: &str,
        assoc: &str,
        span: Span,
    ) {
        if !self
            .ambiguous_assoc_reported
            .insert(crate::resolver::SpanKey::from_span(&span))
        {
            return;
        }
        let open = if param == "Self" {
            String::new()
        } else {
            format!(
                ", or keep it open with a type parameter: `{param}: {trait_name}[{assoc} = A]` \
                 with `A` among the generic parameters, and write `A` here"
            )
        };
        self.type_error(
            format!(
                "`{param}.{trait_name}.{assoc}` is not a type: there is no qualified spelling of \
                 an associated type (design.md § Associated types). Write `{param}.{assoc}` when \
                 one bound on `{param}` declares `{assoc}`; when several do, fix it on the bound \
                 that means it, `{trait_name}[{assoc} = ..]`{open}"
            ),
            span,
            TypeErrorKind::TypeMismatch,
        );
    }

    /// The item a `for` over `ty` binds when `ty` is (a borrow of) a type
    /// parameter whose bounds say `P: Iterable[Item = T]`: that `T`.
    pub(super) fn iterable_param_item(&mut self, ty: &Type) -> Option<Type> {
        let mut base = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = base {
            base = inner;
        }
        let param = self.type_param_name(base)?.clone();
        let te = self
            .enclosing_assoc_eqs
            .get(&(param, "Item".to_string(), Some("Iterable".to_string())))?
            .clone();
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        Some(self.lower_type_expr(&te, &scope))
    }

    /// The item of an owned parameter bounded by `Iterator[Item = T]`
    /// (`it: own I`): `for x in it` yields `T` (design.md § `Iterator` and
    /// `Iterable`, B-2026-11-13-18). A borrowed one is
    /// [`Self::borrowed_iterator_for`]'s.
    ///
    /// With no `Item = T` written (`I: Iterator`), the loop binds `I.Item`,
    /// the projection the parameter's own `next()` returns: before
    /// B-2026-11-19-15 the loop bound the iterator's own type `I`, so
    /// `t + x` under `where I.Item: Add[Output = I.Item]` was refused with
    /// "expected 'I.Item', found 'I'".
    pub(super) fn iterator_param_item(&mut self, ty: &Type) -> Option<Type> {
        let param = self.type_param_name(ty)?.clone();
        let key = (
            param.clone(),
            "Item".to_string(),
            Some("Iterator".to_string()),
        );
        let Some(te) = self.enclosing_assoc_eqs.get(&key).cloned() else {
            let bounds = self.enclosing_bounds.get(&param)?;
            let traits = self.assoc_declaring_traits(
                bounds
                    .iter()
                    .filter(|b| b.fn_sig.is_none())
                    .filter_map(|b| b.path.last().map(String::as_str)),
                "Item",
            );
            if traits.len() != 1 || traits[0] != "Iterator" {
                return None;
            }
            return Some(Type::AssocProjection {
                param,
                assoc: "Item".to_string(),
                args: Vec::new(),
                receiver_args: Vec::new(),
                trait_name: Some("Iterator".to_string()),
            });
        };
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        Some(self.lower_type_expr(&te, &scope))
    }

    /// design.md § Type aliases: "When the aliased type already requires the
    /// bound (`type SortedKeyMap[T: Ord] = SortedMap[T, i32]`, where
    /// `SortedMap` already needs `K: Ord`), the bound is redundant but
    /// accepted, with `warning[redundant_alias_bound]`" (B-2026-11-04-60; the
    /// lint was specified and never emitted). A parameter passed straight
    /// into a slot that requires the trait is the one case read here: an
    /// ordered collection's key, or a user type's bounded parameter.
    pub(super) fn check_redundant_alias_bounds(&mut self, alias: &crate::ast::TypeAliasDef) {
        let Some(params) = &alias.generic_params else {
            return;
        };
        let TypeKind::Path(path) = &alias.ty.kind else {
            return;
        };
        let Some(head) = path.segments.last() else {
            return;
        };
        let Some(args) = &path.generic_args else {
            return;
        };
        let required_at = |this: &Self, i: usize| -> Vec<String> {
            // `Map` / `Set` keys need `Eq + Hash` too, but the spec's own
            // showcase of an enforced bound is `type Counts[T: Eq + Hash] =
            // Map[T, i64]`, whose bound buys the alias-level E0262 at the use
            // site; the spec's redundant example is the ordered map's `Ord`.
            let keyed: &[&str] = match head.as_str() {
                "SortedMap" | "SortedSet" if i == 0 => &["Ord"],
                _ => &[],
            };
            if !keyed.is_empty() {
                return keyed.iter().map(|t| t.to_string()).collect();
            }
            let declared = this.program.items.iter().find_map(|it| match it {
                Item::StructDef(d) if &d.name == head => d.generic_params.as_ref(),
                Item::EnumDef(d) if &d.name == head => d.generic_params.as_ref(),
                _ => None,
            });
            declared
                .and_then(|g| g.params.get(i))
                .map(|p| {
                    p.bounds
                        .iter()
                        .filter_map(|b| b.path.last().cloned())
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut found: Vec<(String, String)> = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            let GenericArg::Type(te) = arg else {
                continue;
            };
            let TypeKind::Path(p) = &te.kind else {
                continue;
            };
            if p.segments.len() != 1 || p.generic_args.is_some() {
                continue;
            }
            let Some(param) = params.params.iter().find(|gp| gp.name == p.segments[0]) else {
                continue;
            };
            let required = required_at(self, i);
            for b in &param.bounds {
                if let Some(t) = b.path.last() {
                    if required.contains(t) {
                        found.push((param.name.clone(), t.clone()));
                    }
                }
            }
        }
        if found.is_empty() {
            return;
        }
        let underlying = crate::formatter::render_type_expr(&alias.ty);
        for (param, t) in found {
            self.type_lint_warning(
                format!(
                    "bound '{param}: {t}' on alias '{}' is implied by the underlying type \
                     '{underlying}'; consider removing",
                    alias.name
                ),
                alias.span,
                TypeErrorKind::RedundantAliasBound,
                "redundant_alias_bound",
            );
        }
    }

    /// B-2026-11-04-17 — a `for` over a borrow of a type parameter bounded by
    /// `Iterator` (`it: I`, `it: mut ref I`, `it: impl Iterator[..]`), or of
    /// a concrete non-`Copy` iterator type. The
    /// loop consumes an `Iterator` (design.md § `Iterator` and `Iterable`),
    /// and a borrow cannot be consumed, so this is refused naming the way
    /// out: `.by_ref()` from a `mut ref`, `own` for a read-only borrow, whose
    /// iterator could not be advanced. `Some(Type::Error)` when refused.
    pub(super) fn borrowed_iterator_for(&mut self, iterable: &Expr, ty: &Type) -> Option<Type> {
        let (inner, mutable) = match ty {
            Type::Ref(inner) => (inner.as_ref(), false),
            Type::MutRef(inner) => (inner.as_ref(), true),
            _ => return None,
        };
        let param = self.type_param_name(inner).cloned();
        match &param {
            Some(param) => {
                let bounds = self.enclosing_bounds.get(param)?;
                let is = |t: &str| bounds.iter().any(|b| b.path.last().is_some_and(|n| n == t));
                if !is("Iterator") || is("Iterable") {
                    return None;
                }
            }
            // A concrete iterator (`it: VecIntoIter[i64]`, a user type with
            // `impl Iterator`) reached MIR as "a `for` loop over a collection
            // is not lowered yet". A `Copy` one is consumed by copying it.
            None => {
                let Type::Named { name, args } = inner else {
                    return None;
                };
                if !self.env.has_impl("Iterator", name, args)
                    || self.env.has_impl("Iterable", name, args)
                    || Self::for_iterable_is_core_collection(inner)
                    || self.is_copy_type_during_check(inner)
                {
                    return None;
                }
            }
        }
        // `it: impl Iterator[..]` desugars to a synthetic parameter; name it
        // as written.
        let inner_shown = if param
            .as_deref()
            .is_some_and(|p| p.starts_with("T_impl_arg_"))
        {
            "impl Iterator[..]".to_string()
        } else {
            type_display(inner)
        };
        let shown = format!("{}{inner_shown}", if mutable { "mut ref " } else { "ref " });
        let name = match &iterable.kind {
            ExprKind::Identifier(n) => format!("`{n}`"),
            _ => "the iterator".to_string(),
        };
        let end = Span {
            line: iterable.span.line,
            column: iterable.span.column + iterable.span.length,
            offset: iterable.span.offset + iterable.span.length,
            length: 0,
        };
        let simple = matches!(
            iterable.kind,
            ExprKind::Identifier(_) | ExprKind::FieldAccess { .. }
        );
        if mutable {
            let message = format!(
                "{name} is '{shown}', a borrowed iterator, and a `for` loop consumes an \
                 `Iterator` (design.md § `Iterator` and `Iterable`); loop over \
                 `{}.by_ref()`, which advances it in place and leaves it usable",
                match &iterable.kind {
                    ExprKind::Identifier(n) => n.as_str(),
                    _ => "it",
                },
            );
            if simple {
                let fix = super::FixIt {
                    span: end,
                    replacement: ".by_ref()".to_string(),
                };
                self.type_error_with_fix_it(
                    message,
                    iterable.span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                    fix,
                );
            } else {
                self.type_error(
                    message,
                    iterable.span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                );
            }
        } else {
            let own_at = match &iterable.kind {
                ExprKind::Identifier(n) => self.current_fn_d5_params.get(n).copied(),
                _ => None,
            };
            let take = match &iterable.kind {
                ExprKind::Identifier(n) if own_at.is_some() => {
                    format!("take the parameter by value, `{n}: own {inner_shown}`")
                }
                _ => "take it by value (`own`)".to_string(),
            };
            let message = format!(
                "{name} is '{shown}', a borrowed iterator, and a `for` loop consumes an \
                 `Iterator` (design.md § `Iterator` and `Iterable`): a read-only borrow \
                 cannot be advanced; {take}, or `mut ref` and loop over `.by_ref()`"
            );
            match own_at {
                Some(at) => self.type_error_with_fix_it(
                    message,
                    iterable.span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                    super::FixIt {
                        span: at,
                        replacement: "own ".to_string(),
                    },
                ),
                None => self.type_error(
                    message,
                    iterable.span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                ),
            }
        }
        Some(Type::Error)
    }

    /// `t` with each projection the enclosing function's bounds fix
    /// (`I.Item` under `I: Iterator[Item = i64]`) replaced by its type, so a
    /// closure handed to a method reached through `I` takes an `i64`
    /// (B-2026-10-21-60).
    pub(super) fn normalize_enclosing_assoc_eqs(&mut self, t: &Type) -> Type {
        if self.enclosing_assoc_eqs.is_empty() {
            return t.clone();
        }
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        let eqs: Vec<(AssocEqKey, TypeExpr)> = self
            .enclosing_assoc_eqs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut out = t.clone();
        for ((param, assoc, of), te) in eqs {
            let bound = self.lower_assoc_eq(&te, &scope);
            out = super::types::substitute_assoc_bindings_of(
                &out,
                &param,
                of.as_deref(),
                &[(assoc, bound)],
            );
        }
        out
    }

    /// A bound's equation (`J: Iterator[Item = Self.Item]`) lowered, with
    /// `Self.Item` in an impl's method (a trait
    /// default copied into `impl Iterator for IterRev[I]`, whose `Item` is
    /// `I.Item`): the impl's own binding, so `J: Iterator[Item = Self.Item]`
    /// makes `J.Item` the same type the body's `self.next()` gives
    /// (B-2026-11-10-26).
    pub(super) fn lower_assoc_eq(&mut self, te: &crate::ast::TypeExpr, scope: &[String]) -> Type {
        let bound = self.lower_type_expr(te, scope);
        self.resolve_self_projections(&bound)
    }

    fn resolve_self_projections(&self, t: &Type) -> Type {
        let Some(Type::Named { name, args }) = self.current_self_type.clone() else {
            return t.clone();
        };
        let recur = |a: &Type| self.resolve_self_projections(a);
        match t {
            Type::AssocProjection {
                param,
                assoc,
                args: gat_args,
                ..
            } if param == "Self" => {
                let projected = Type::AssocProjection {
                    param: name.clone(),
                    assoc: assoc.clone(),
                    args: gat_args.iter().map(recur).collect(),
                    receiver_args: args.clone(),
                    trait_name: None,
                };
                match self.resolve_assoc_projections(&projected) {
                    Type::AssocProjection { param: p, .. } if p == name => t.clone(),
                    resolved => resolved,
                }
            }
            Type::Named { name: n, args: a } => Type::Named {
                name: n.clone(),
                args: a.iter().map(recur).collect(),
            },
            Type::Tuple(ts) => Type::Tuple(ts.iter().map(recur).collect()),
            Type::Ref(i) => Type::Ref(Box::new(recur(i))),
            Type::MutRef(i) => Type::MutRef(Box::new(recur(i))),
            other => other.clone(),
        }
    }

    /// The trait-alias diagnostic at a use site. The declaration is
    /// refused already (`refuse_deferred_item`, B-2026-11-16-298), so a
    /// use is reported only for an alias that declaration did not refuse.
    fn report_trait_alias_use(&mut self, trait_name: &str, span: &Span) {
        if self.refused_deferred.contains(trait_name) {
            return;
        }
        let bound_list = self
            .trait_alias_bound_list(trait_name)
            .unwrap_or_else(|| "<bounds>".to_string());
        self.type_error(
            format!(
                "trait alias '{trait_name}' is not available: trait aliases are deferred \
                 (deferred.md § Trait Aliases) and not in 0.8; write the bound list \
                 instead: `{bound_list}`"
            ),
            *span,
            TypeErrorKind::DeferredTraitAlias,
        );
    }

    /// Validate a trait's supertrait bounds (`trait Loud: Greeter`).
    /// Supertraits were never checked, so a mistyped name was silently
    /// accepted and the constraint simply vanished. A close name gets a
    /// rename fix, like the other unknown-name diagnostics.
    pub(super) fn validate_supertraits(
        &mut self,
        name: &str,
        supertraits: &[crate::ast::TraitBound],
    ) {
        for bound in supertraits {
            let trait_name = bound.path.last().cloned().unwrap_or_default();
            if self.is_trait_alias(&trait_name) {
                self.report_trait_alias_use(&trait_name, &bound.span);
            } else if !self.is_known_trait(&trait_name) {
                let mut candidates: Vec<String> = self.env.traits.keys().cloned().collect();
                candidates.extend(self.program.items.iter().filter_map(|item| match item {
                    Item::TraitDef(td) => Some(td.name.clone()),
                    Item::MarkerTrait(td) => Some(td.name.clone()),
                    _ => None,
                }));
                candidates.sort();
                candidates.dedup();
                let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
                let near = crate::edit_distance::suggest_similar(&trait_name, &refs);
                match near {
                    Some(near)
                        if bound.path.len() == 1 && bound.span.length == trait_name.len() =>
                    {
                        self.type_error_with_fix_it(
                            format!(
                                "unknown trait '{trait_name}' in supertrait bound on trait \
                                 '{}'; did you mean '{near}'?",
                                name
                            ),
                            bound.span,
                            TypeErrorKind::TypeMismatch,
                            super::FixIt {
                                span: bound.span,
                                replacement: near,
                            },
                        );
                    }
                    _ => {
                        self.type_error(
                            format!(
                                "unknown trait '{trait_name}' in supertrait bound on trait '{}'",
                                name
                            ),
                            bound.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
            }
        }
    }

    /// A where clause naming a type parameter the item does not
    /// declare: a name within did-you-mean distance of a declared
    /// parameter is that parameter mistyped, so the diagnostic
    /// names the candidate, help only (the constraint span covers
    /// the whole constraint, so raw token width is unproven). A far name — the usual
    /// single-letter `U` for `T` included — keeps the bare error.
    fn unknown_where_param_error(&mut self, type_name: &str, span: Span, generic_scope: &[String]) {
        let names: Vec<&str> = generic_scope.iter().map(String::as_str).collect();
        let message = format!(
            "where clause references unknown type parameter '{}'",
            type_name
        );
        // Help only: constraint span covers the whole constraint, so
        // raw `r#Name` token width cannot be proven.
        match crate::edit_distance::suggest_similar(type_name, &names) {
            Some(c) => self.type_error(
                format!("{message}; did you mean '{c}'?"),
                span,
                TypeErrorKind::TypeMismatch,
            ),
            None => self.type_error(message, span, TypeErrorKind::TypeMismatch),
        }
    }

    /// Validate inline bounds on generic parameters (e.g. `fn sort[T: Ord]`).
    /// An unknown trait in a bound: a name within did-you-mean
    /// distance of a known trait is that trait mistyped, so the
    /// diagnostic names the candidate and carries a rename fix
    /// (single-segment paths only). A far name keeps the bare error.
    fn unknown_trait_error(&mut self, message: String, bound: &TraitBound, trait_name: &str) {
        let mut known: Vec<String> = self.env.traits.keys().cloned().collect();
        known.extend(
            [
                "Hash",
                "Clone",
                "Copy",
                "PartialEq",
                "PartialOrd",
                "Debug",
                "Default",
                "Iterator",
                "Pod",
                "Numeric",
                "GpuSafe",
                "CrossTask",
                "Fn",
                "MutFn",
                "OnceFn",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        known.extend(self.program.items.iter().filter_map(|item| match item {
            Item::TraitDef(t) => Some(t.name.clone()),
            Item::MarkerTrait(t) => Some(t.name.clone()),
            _ => None,
        }));
        known.sort();
        known.dedup();
        let names: Vec<&str> = known.iter().map(String::as_str).collect();
        match crate::edit_distance::suggest_similar(trait_name, &names) {
            Some(c) if bound.path.len() == 1 && bound.span.length == trait_name.len() => self
                .type_error_with_fix_it(
                    format!("{message}; did you mean '{c}'?"),
                    bound.span,
                    TypeErrorKind::TypeMismatch,
                    super::FixIt {
                        span: Span {
                            length: trait_name.len(),
                            ..bound.span
                        },
                        replacement: c.to_string(),
                    },
                ),
            Some(c) => self.type_error(
                format!("{message}; did you mean '{c}'?"),
                bound.span,
                TypeErrorKind::TypeMismatch,
            ),
            None => self.type_error(message, bound.span, TypeErrorKind::TypeMismatch),
        }
    }

    /// Emits an error when a bound names an unknown trait.
    fn validate_inline_generic_bounds(&mut self, generics: &Option<GenericParams>) {
        let Some(ref gp) = generics else { return };
        let params: Vec<_> = gp.params.clone();
        for param in &params {
            for bound in &param.bounds {
                let trait_name = bound.path.last().cloned().unwrap_or_default();
                // Phase 11 Q1: `N: Dim` is a kind annotation, not a trait
                // bound — recognized structurally (like the `Effect`
                // marker on effect params) and excluded from trait
                // discharge. The param is Dim-kinded; dims bind through
                // the const-arg machinery at call sites.
                if bound.path.len() == 1 && trait_name == "Dim" && bound.generic_args.is_none() {
                    continue;
                }
                if self.is_trait_alias(&trait_name) {
                    self.report_trait_alias_use(&trait_name, &bound.span);
                } else if !self.is_known_trait(&trait_name) {
                    self.unknown_trait_error(
                        format!(
                            "unknown trait '{}' in inline bound on type parameter '{}'",
                            trait_name, param.name
                        ),
                        bound,
                        &trait_name,
                    );
                }
            }
        }
    }

    /// Verify each `const N: T` generic parameter's declared type `T` is in
    /// the spec-allowed set (see `design.md § Type Inference > Const generic
    /// parameters`): integers `i8`/`i16`/`i32`/`i64`, `bool`, `char`, or a
    /// fieldless enum. Rejected: `usize` and other unsigned widths, float
    /// widths, `String`, fielded enums, refinement types, distinct types.
    fn validate_const_param_types(
        &mut self,
        generics: &Option<GenericParams>,
        generic_scope: &[String],
    ) {
        let Some(ref gp) = generics else { return };
        let params: Vec<_> = gp.params.clone();
        for param in &params {
            if !param.is_const {
                continue;
            }
            let Some(ref ty_expr) = param.const_type else {
                continue;
            };
            let lowered = self.lower_type_expr(ty_expr, generic_scope);
            if !self.is_permitted_const_param_type(&lowered) {
                self.type_error(
                    format!(
                        "type '{}' is not permitted as a const generic parameter type; \
                         allowed types are i8, i16, i32, i64, i128, bool, char, and fieldless enums \
                         (see design.md § Type Inference > Const generic parameters)",
                        type_display(&lowered)
                    ),
                    ty_expr.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }

    fn is_permitted_const_param_type(&self, ty: &Type) -> bool {
        match ty {
            Type::Int(_) => true,
            Type::Bool => true,
            Type::Char => true,
            Type::Named { name, args } if args.is_empty() => {
                // Fieldless enum: every variant is `Unit`.
                self.env
                    .enums
                    .get(name)
                    .map(|info| {
                        info.variants
                            .iter()
                            .all(|(_, kind)| matches!(kind, VariantTypeInfo::Unit))
                    })
                    .unwrap_or(false)
            }
            _ => false,
        }
    }

    fn validate_where_clause(&mut self, where_clause: &WhereClause, generic_scope: &[String]) {
        // One equality per associated type (design.md § Associated types):
        // a second, `where I.Item = i64, I.Item = String`, is refused here
        // rather than at the first call it makes unsatisfiable
        // (B-2026-11-20-118).
        // The key carries the trait the bound named, so
        // `T: Add[Output = T] + Mul[Output = i64]` fixes two different
        // associated types that share a name.
        let mut equated: Vec<(&str, Option<&str>, &str)> = Vec::new();
        for constraint in &where_clause.constraints {
            let WhereConstraint::AssocTypeEq {
                type_name,
                assoc_name,
                span,
                trait_name,
                ..
            } = constraint
            else {
                continue;
            };
            let key = (
                type_name.as_str(),
                trait_name.as_deref(),
                assoc_name.as_str(),
            );
            if equated.contains(&key) {
                self.type_error(
                    format!(
                        "a second equality constraint on `{type_name}.{assoc_name}`: a `where` \
                         clause may hold one equality constraint per associated type \
                         (design.md § Associated types); keep one"
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            } else {
                equated.push(key);
            }
        }
        for constraint in &where_clause.constraints {
            match constraint {
                WhereConstraint::TypeBound {
                    type_name,
                    bounds,
                    span,
                } => {
                    // Verify the type parameter exists in generic scope
                    if !generic_scope.contains(type_name) {
                        self.unknown_where_param_error(type_name, *span, generic_scope);
                    }
                    // Verify each bound trait is a known trait or built-in
                    for bound in bounds {
                        let trait_name = bound.path.last().cloned().unwrap_or_default();
                        if self.is_trait_alias(&trait_name) {
                            self.report_trait_alias_use(&trait_name, &bound.span);
                        } else if !self.is_known_trait(&trait_name) {
                            self.unknown_trait_error(
                                format!("unknown trait '{}' in where clause", trait_name),
                                bound,
                                &trait_name,
                            );
                        }
                    }
                }
                WhereConstraint::AssocTypeEq {
                    type_name,
                    span,
                    ty,
                    ..
                } => {
                    // Verify the type parameter exists
                    if !generic_scope.contains(type_name) {
                        self.unknown_where_param_error(type_name, *span, generic_scope);
                    }
                    // Resolve the associated type expression
                    self.lower_type_expr(ty, generic_scope);
                }
                WhereConstraint::ProjectionBound {
                    projection, bounds, ..
                } => {
                    // GAT slice 8a — declaration-site validation. Lower the
                    // projection type-expr (which also verifies the receiver
                    // type-param is in scope via the standard lowering
                    // diagnostics) and check each bound trait is known.
                    // The actual discharge (substituting solutions in for
                    // the receiver and proving the resolved type satisfies
                    // the bounds) runs at call sites in
                    // `discharge_projection_bounds`.
                    self.lower_type_expr(projection, generic_scope);
                    for bound in bounds {
                        let trait_name = bound.path.last().cloned().unwrap_or_default();
                        if self.is_trait_alias(&trait_name) {
                            self.report_trait_alias_use(&trait_name, &bound.span);
                        } else if !self.is_known_trait(&trait_name) {
                            self.unknown_trait_error(
                                format!(
                                    "unknown trait '{}' in where clause projection bound",
                                    trait_name
                                ),
                                bound,
                                &trait_name,
                            );
                        }
                    }
                }
                WhereConstraint::ConstPredicate { .. } => {
                    // TODO(const generics slice 3): bound-discharge engine.
                    // Slice 2 builds `eval_const_expr` (above); slice 3
                    // wires it into per-call-site predicate evaluation
                    // here, emitting `const constraint violated` with the
                    // concrete const-arg values when the predicate is
                    // `false`. Slice 2 intentionally does not evaluate the
                    // predicate at the declaration site — evaluation
                    // requires the const-args bound in scope, which only
                    // exist at call sites.
                }
            }
        }
    }

    /// Validate both inline bounds and a where clause together — the merged
    /// bound set for a single declaration. Both inline and where-clause bounds
    /// apply simultaneously; they may coexist on the same type parameter.
    pub(super) fn validate_all_bounds(
        &mut self,
        generics: &Option<GenericParams>,
        where_clause: &Option<WhereClause>,
        generic_scope: &[String],
    ) {
        self.validate_inline_generic_bounds(generics);
        self.validate_const_param_types(generics, generic_scope);
        if let Some(ref wc) = where_clause {
            self.validate_where_clause(wc, generic_scope);
            self.check_where_assoc_eqs_name_one_trait(generics, wc);
        }
    }

    /// A written `where T.Name = X` names the one bound on `T` that declares
    /// `Name`; with several, it is ambiguous (design.md § Associated types,
    /// B-2026-10-27-18).
    fn check_where_assoc_eqs_name_one_trait(
        &mut self,
        generics: &Option<GenericParams>,
        wc: &WhereClause,
    ) {
        let bounds = Self::collect_param_bounds(generics, &Some(wc.clone()));
        for c in &wc.constraints {
            let WhereConstraint::AssocTypeEq {
                type_name,
                assoc_name,
                span,
                trait_name: None,
                ..
            } = c
            else {
                continue;
            };
            let traits = self.assoc_declaring_traits(
                bounds
                    .get(type_name)
                    .into_iter()
                    .flatten()
                    .filter(|b| b.fn_sig.is_none())
                    .filter_map(|b| b.path.last().map(String::as_str)),
                assoc_name,
            );
            if traits.len() > 1 {
                self.report_ambiguous_assoc(type_name, assoc_name, &traits, *span);
            }
        }
    }

    /// GAT slice 7 — structural proof that an impl's GAT binding RHS
    /// satisfies a bound declared on the GAT (e.g., `type Mapped[U]: Clone`).
    /// The check runs once at impl-site registration and must hold for
    /// arbitrary instantiations of the GAT's own parameters.
    ///
    /// Three proof paths:
    ///
    /// 1. **`TypeParam(name)` RHS** — the binding is bare (`type Mapped = T`).
    ///    Proof discharges via the impl's `enclosing_bounds[T]` carrying the
    ///    bound trait (or one whose supertrait closure reaches it).
    ///
    /// 2. **Concrete-head RHS** (`Vec[U]`, `i64`, `Doubler`, etc.) — proof
    ///    routes through `type_satisfies_bound`, which consults built-in
    ///    `type_supports_*` for derive-recognised traits and the impl table
    ///    (with `impl_args_match`'s "stored-empty matches any" rule) for
    ///    everything else. A generic-on-name impl like
    ///    `impl[T] Clone for Vec[T]` discharges `Vec[U]: Clone` for any U.
    ///
    /// 3. **Anything else** (function types, raw pointers, type variables)
    ///    cannot satisfy a nominal trait bound today and conservatively
    ///    returns `false` — the diagnostic at the call site surfaces the
    ///    mismatch.
    ///
    /// Conservative-by-design: types we can't prove satisfy the bound get
    /// rejected at impl-site. The user can address by providing an explicit
    /// impl, an explicit bound on the impl param, or a different RHS choice.
    pub(super) fn gat_rhs_satisfies_bound(&self, rhs: &Type, bound_trait: &str) -> bool {
        if let Type::TypeParam(name) = rhs {
            if let Some(bounds) = self.enclosing_bounds.get(name) {
                return bounds.iter().any(|tb| {
                    let trait_name = tb.path.last().cloned().unwrap_or_default();
                    if trait_name == bound_trait {
                        return true;
                    }
                    self.env
                        .supertrait_closure_traits(&trait_name)
                        .iter()
                        .any(|st| st == bound_trait)
                });
            }
            return false;
        }
        self.type_satisfies_bound(rhs, bound_trait)
    }

    /// Is this callee a variant constructor (`Option.Some`, `MyEnum.V`, or a
    /// bare `Some`)? Used by the default-parameter shape check
    /// (B-2026-08-17-20) to admit `Option[i64] = Option.Some(42)`.
    fn default_value_callee_is_variant_ctor(callee: &Expr) -> bool {
        match &callee.kind {
            ExprKind::Path { segments, .. } => segments.len() == 2,
            // A bare `Some(x)` / `Ok(x)` — the prelude constructors, which
            // parse as plain identifiers.
            ExprKind::Identifier(n) => {
                matches!(n.as_str(), "Some" | "Ok" | "Err")
            }
            _ => false,
        }
    }

    /// Does this bare name denote a UNIT enum variant (`None`, or a user
    /// enum's unit variant imported unqualified)? B-2026-08-17-20.
    fn default_value_names_unit_variant(&self, name: &str) -> bool {
        if name == "None" {
            return true;
        }
        self.env.enums.values().any(|info| {
            info.variants
                .iter()
                .any(|(v, kind)| v == name && matches!(kind, VariantTypeInfo::Unit))
        })
    }

    /// Does this bare name denote a module-level binding (`let LIMIT: i64 =
    /// 7;` at file scope)? design.md lists "references to other module-level
    /// bindings" among the allowed default forms, but the const evaluator
    /// searches `Item::ConstDecl` only, so a `ModuleBinding` reported "is not
    /// a known const". B-2026-08-17-20.
    fn default_value_names_module_binding(&self, name: &str) -> bool {
        self.program.items.iter().any(|item| {
            matches!(item, crate::ast::Item::ModuleBinding(b) if b.name == name && !b.is_mut)
        })
    }

    /// Does this bare name denote a top-level function item, whose value is
    /// a constant (design.md §7 Named and default parameters)?
    fn default_value_names_function(&self, name: &str) -> bool {
        self.program
            .items
            .iter()
            .any(|item| matches!(item, crate::ast::Item::Function(f) if f.name == name))
    }

    /// Verify `expr` is a valid constant for a default-parameter
    /// position. Composite literals (tuple, array, struct) and variant
    /// constructors recurse argument-wise; string literals, unit variants
    /// and module-binding references are accepted outright; anything else
    /// routes through `eval_const_expr`. The composite recursion uses an
    /// i64 placeholder for sub-element target types — sub-element
    /// arithmetic overflow still surfaces (against i64's range) even
    /// when the actual surface type is narrower.
    fn validate_default_value_is_const(&mut self, expr: &Expr, target_ty: &Type) {
        match &expr.kind {
            ExprKind::Tuple(elems) | ExprKind::ArrayLiteral(elems) => {
                for e in elems {
                    self.validate_default_value_is_const(e, &Type::Int(IntSize::I64));
                }
            }
            // B-2026-08-17-20 — four of the forms design.md § Default
            // Parameter Values explicitly lists were rejected, including the
            // spec's own quoted example. They are admitted here, in the SHAPE
            // check, rather than in `eval_const_expr`: a default is evaluated
            // PER CALL, so it needs no single folded `ConstValue`, and the
            // evaluator declines several of these precisely because it has no
            // representation for them. Widening the evaluator instead would
            // change what a module-level `const` may hold, which is a
            // different question with different rules.
            //
            // A STRING LITERAL — the spec's own `"localhost"`. The module-scope
            // rule that forbids `String` does not transfer: a default is a
            // fresh per-call allocation, which is exactly what the example
            // asks for.
            ExprKind::StringLit(_) => {}
            // A STRUCT LITERAL built from constant expressions. The tuple
            // sibling was already accepted by the arm above, so only the
            // struct spelling was refused — nothing distinguishes them here.
            // A spread (`..base`) is not a literal shape and falls through to
            // the evaluator's rejection.
            ExprKind::StructLiteral {
                fields,
                spread: None,
                ..
            } => {
                for f in fields {
                    self.validate_default_value_is_const(&f.value, &Type::Int(IntSize::I64));
                }
            }
            // A VARIANT CONSTRUCTOR with constant arguments — `Option.Some(42)`,
            // and any user enum's tuple variant. The unit form (`Direction.North`)
            // already resolved through the evaluator's `Path` arm.
            ExprKind::Call { callee, args }
                if Self::default_value_callee_is_variant_ctor(callee)
                    && !args.iter().any(|a| a.mut_marker) =>
            {
                for a in args {
                    self.validate_default_value_is_const(&a.value, &Type::Int(IntSize::I64));
                }
            }
            // A BARE `None` / `Some`-less unit variant, and a reference to
            // another MODULE-LEVEL BINDING. Both reach the evaluator as a
            // plain identifier, where it searches `Item::ConstDecl` alone and
            // reports "is not a known const" — `None` because it is a variant
            // rather than a const, and `let LIMIT: i64 = 7;` because a module
            // binding is an `Item::ModuleBinding`. The spec lists both.
            ExprKind::Identifier(name)
                if self.default_value_names_unit_variant(name)
                    || self.default_value_names_module_binding(name) => {}
            // A FUNCTION NAME: design.md §7 Named and default parameters,
            // "A function name is one; a closure literal is not"
            // (B-2026-11-04-68). The closure literal still reaches the
            // evaluator's refusal below.
            ExprKind::Identifier(name) if self.default_value_names_function(name) => {}
            _ => {
                if let Err(err) = self.eval_const_expr(expr, target_ty) {
                    match err {
                        ConstEvalError::NonConstShape(span) => self.type_error(
                            "default parameter value must be a constant expression \
                             (no function calls, closures, or runtime-only values)"
                                .to_string(),
                            span,
                            TypeErrorKind::TypeMismatch,
                        ),
                        other => self.emit_const_eval_error(other),
                    }
                }
            }
        }
    }

    /// Validate default parameter values: trailing-only, type-compatible.
    pub(super) fn validate_default_params(&mut self, params: &[Param], generic_scope: &[String]) {
        // Collect all sibling parameter names for the "no cross-param reference" check.
        let sibling_names: Vec<String> = params
            .iter()
            .flat_map(|p| p.pattern.binding_names())
            .collect();

        let mut seen_default = false;
        for (k, param) in params.iter().enumerate() {
            // Once per signature, at the first such parameter.
            //
            // design.md § Named and default parameters: only a named
            // parameter (after the `;`) takes a default. Reported by `karac
            // check` and `karac fix`; the legacy `build` and `run` still
            // accept a positional default while sources migrate.
            if param.default_value.is_some()
                && !param.is_named
                && !seen_default
                && self.cli_lint_overrides.strict_core
            {
                // The repair is the `;`: it replaces the `, ` between this
                // parameter and the one before it, or opens the list. After
                // a receiver, whose span the AST does not keep, it is
                // inserted, and `karac fix` absorbs the comma before it.
                let fix_span = match k.checked_sub(1).map(|j| &params[j]) {
                    Some(prev) if prev.span.offset + prev.span.length <= param.span.offset => {
                        let end = prev.span.offset + prev.span.length;
                        Span {
                            line: prev.span.line,
                            column: prev.span.column + prev.span.length,
                            offset: end,
                            length: param.span.offset - end,
                        }
                    }
                    _ => Span {
                        length: 0,
                        ..param.span
                    },
                };
                self.type_error_with_fix_it(
                    format!(
                        "only a named parameter can have a default; write `;` before \
                         `{}` to make it and the parameters after it named",
                        param.name().unwrap_or("_")
                    ),
                    param.span,
                    TypeErrorKind::TypeMismatch,
                    super::FixIt {
                        span: fix_span,
                        replacement: "; ".to_string(),
                    },
                );
            }
            if let Some(ref default_expr) = param.default_value {
                seen_default = true;
                // Type-check the default value against the parameter type
                let param_ty = self.lower_type_expr(&param.ty, generic_scope);
                let default_ty = self.infer_expr(default_expr);
                self.check_assignable(&param_ty, &default_ty, default_expr.span);
                // Verify the default is a constant expression. Route
                // through the const-expression evaluator (slice 2) for
                // leaf expressions; recurse on tuple / array-literal
                // shapes (which the evaluator rejects as `NonConstShape`
                // because it has no single-`ConstValue` representation
                // for composites — but default-param validation is a
                // shape check, not a value resolution).
                // Verify the default does not reference sibling parameters.
                // That error says what is wrong, so the generic "not a known
                // const" one is not added for the same name (B-2026-11-16-309).
                let own_names: Vec<String> = param.pattern.binding_names();
                let names_sibling = sibling_names.iter().any(|sibling| {
                    !own_names.contains(sibling)
                        && Self::expr_references_name(default_expr, sibling)
                });
                if !names_sibling {
                    self.validate_default_value_is_const(default_expr, &param_ty);
                }
                for sibling in &sibling_names {
                    if !own_names.contains(sibling)
                        && Self::expr_references_name(default_expr, sibling)
                    {
                        self.type_error(
                            format!(
                                "default parameter value must not reference \
                                 another parameter ('{}')",
                                sibling
                            ),
                            default_expr.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
            } else if seen_default && !param.is_named {
                // Non-defaulted param after a defaulted one
                self.type_error(
                    "non-defaulted parameter cannot follow a defaulted parameter".to_string(),
                    param.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }
}
