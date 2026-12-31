//! Type / path / pattern / effect / trait-bound resolution.
//!
//! Houses the inner-resolution helpers called from every per-item
//! resolver to chase references inside type expressions, patterns,
//! and effect lists:
//!
//! - `resolve_type_expr` — recursive descent over a `TypeExpr`
//!   (`Path`, `Ref`, `MutRef`, function types, tuples, etc.)
//! - `resolve_path_expr` — single path-expression resolution
//! - `resolve_trait_bound` — trait-bound path resolution
//! - `define_generic_params` — push generic-param TypeParam/ConstParam
//!   symbols + record their bounds
//! - `resolve_where_clause` — `where T: Bound + Bound2` traversal
//! - `resolve_pattern` — read-only walk that resolves variant /
//!   struct references inside a pattern
//! - `define_pattern_bindings` — write-side: push binding symbols
//!   for fresh names introduced by the pattern
//! - `resolve_effect_list` / `resolve_effect_verb` — effect path
//!   resolution + per-verb resource argument resolution
//!
//! Lives in a sibling `impl<'a> super::Resolver<'a>` block.

use std::collections::HashMap;

use crate::ast::*;
use crate::ids::NodeId;
use crate::token::Span;

use super::{ResolveError, ResolveErrorKind, SymbolId, SymbolKind};

impl<'a> super::Resolver<'a> {
    // ── Type resolution ─────────────────────────────────────────

    pub(crate) fn resolve_type_expr(&mut self, ty: &TypeExpr) {
        match &ty.kind {
            TypeKind::Path(path) => {
                self.resolve_path_expr(path);
            }
            TypeKind::Tuple(types) => {
                for t in types {
                    self.resolve_type_expr(t);
                }
            }
            TypeKind::Array { element, size } => {
                self.resolve_type_expr(element);
                self.resolve_expr(size);
            }
            TypeKind::Pointer { inner, .. } => {
                self.resolve_type_expr(inner);
            }
            TypeKind::FnType {
                params,
                return_type,
                effect_spec,
                is_once: _,
                own_params: _,
            } => {
                for p in params {
                    self.resolve_type_expr(p);
                }
                if let Some(ref ret) = return_type {
                    self.resolve_type_expr(ret);
                }
                if let Some(ref spec) = effect_spec {
                    match spec {
                        EffectSpec::Specific(list) => self.resolve_effect_list(list),
                        EffectSpec::Polymorphic => {}
                    }
                }
            }
            // `Frozen` joins the borrow-like forms: stage 1 resolves it
            // exactly as its inner type (B-2026-08-01-33 mechanism 3).
            TypeKind::Ref(inner)
            | TypeKind::MutRef(inner)
            | TypeKind::Weak(inner)
            | TypeKind::Frozen(inner) => {
                self.resolve_type_expr(inner);
            }
            TypeKind::MutSlice(element) => {
                self.resolve_type_expr(element);
            }
            // `impl Trait` slice 1 stub: resolve the trait path and any
            // generic args / nested `use_effects` clauses analogously to
            // a `Path` type plus an effect-list. The argument-position
            // desugar into an anonymous generic parameter ships in
            // slice 2 (see phase-5-diagnostics.md line 395); until then
            // the resolver records the trait path so downstream
            // typechecker diagnostics can name the trait.
            TypeKind::ImplTrait {
                trait_path,
                args,
                assoc_bindings,
                use_effects,
                ..
            } => {
                self.resolve_path_expr(trait_path);
                for arg in args {
                    match arg {
                        GenericArg::Type(ty) => self.resolve_type_expr(ty),
                        GenericArg::Const(expr) => self.resolve_expr(expr),
                        GenericArg::Shape(_) => {
                            // Shape-literal dims resolve under the Dim/Shape kind
                            // system (Phase 11 Q1) — identifiers inside a shape literal
                            // name Dim-kinded / variadic shape params the resolver
                            // cannot see until that lands; deliberately not walked.
                        }
                    }
                }
                // An inline associated-type binding's RHS is an ordinary
                // type and names ordinary things — `impl Src[Item = Foo]`
                // must resolve `Foo` (B-2026-08-22-4).
                for b in assoc_bindings {
                    self.resolve_type_expr(&b.ty);
                }
                if let Some(list) = use_effects {
                    self.resolve_effect_list(list);
                }
            }
            // `dyn Trait` slice 5: resolve the trait path + nested
            // generic args so downstream typechecker diagnostics (the
            // RPITIT-conflict check and the P1-deferred stub) can name
            // the trait and any malformed nested types are surfaced.
            TypeKind::Dyn {
                trait_path,
                args,
                assoc_bindings,
                effects,
                ..
            } => {
                if let Some(list) = effects {
                    self.resolve_effect_list(list);
                }
                self.resolve_path_expr(trait_path);
                for arg in args {
                    match arg {
                        GenericArg::Type(ty) => self.resolve_type_expr(ty),
                        GenericArg::Const(expr) => self.resolve_expr(expr),
                        GenericArg::Shape(_) => {
                            // Shape-literal dims resolve under the Dim/Shape kind
                            // system (Phase 11 Q1) — identifiers inside a shape literal
                            // name Dim-kinded / variadic shape params the resolver
                            // cannot see until that lands; deliberately not walked.
                        }
                    }
                }
                for b in assoc_bindings {
                    self.resolve_type_expr(&b.ty);
                }
            }
            TypeKind::Unit | TypeKind::Error => {}
        }
    }

    pub(crate) fn resolve_path_expr(&mut self, path: &PathExpr) {
        // Resolve the first segment as a type name
        if let Some(first) = path.segments.first() {
            if let Some(sym) = self.table.lookup(first) {
                let id = sym.id;
                self.record_resolution(&path.span, id);
            } else {
                self.error_undefined_type(first, path.span);
            }
        }
        if let Some(ref effects) = path.effect_args {
            if let Some(name) = path.segments.last() {
                if self.effectless_types.contains(name) {
                    self.errors.push(ResolveError {
                        message: format!(
                            "`{name}` declares no effect variable, so it takes no `with` \
                             argument"
                        ),
                        span: effects.span,
                        kind: ResolveErrorKind::EffectVarKindMismatch,
                        suggestion: Some(format!(
                            "remove the `with ...` argument from `{name}[...]`"
                        )),
                        replacement: None,
                        stub_hint: None,
                    });
                }
            }
            self.resolve_effect_list(effects);
        }
        // Resolve generic args
        if let Some(ref args) = path.generic_args {
            self.resolve_generic_args(&path.segments, args);
        }
    }

    /// The generic arguments written after `segments`, in a type or in an
    /// expression (`Vec[Qqq].new()`, `Pair[i64] { .. }`): each type
    /// resolved, so an undefined name is reported at it (B-2026-11-19-123).
    pub(crate) fn resolve_generic_args(&mut self, segments: &[String], args: &[GenericArg]) {
        // The length of `Array[T, n]` / `Vector[T, n]` is a constant
        // the parser routes to a type path when it is one name. A name
        // nothing declares is left to the typechecker, which reports it
        // as a const generic argument rather than an undefined type
        // (B-2026-11-13-22).
        let sized = segments.len() == 1
            && matches!(segments[0].as_str(), "Array" | "Vector")
            && args.len() == 2;
        for (i, arg) in args.iter().enumerate() {
            if sized && i == 1 {
                if let GenericArg::Type(TypeExpr {
                    kind: TypeKind::Path(p),
                    ..
                }) = arg
                {
                    if p.segments.len() == 1
                        && p.generic_args.is_none()
                        && self.table.lookup(&p.segments[0]).is_none()
                    {
                        continue;
                    }
                }
            }
            match arg {
                GenericArg::Type(ty) => self.resolve_type_expr(ty),
                GenericArg::Const(expr) => self.resolve_expr(expr),
                GenericArg::Shape(_) => {
                    // Shape-literal dims resolve under the Dim/Shape kind
                    // system (Phase 11 Q1) — identifiers inside a shape literal
                    // name Dim-kinded / variadic shape params the resolver
                    // cannot see until that lands; deliberately not walked.
                }
            }
        }
    }

    /// Resolve the trait name and any generic args inside a `TraitBound`.
    /// Records a resolution for the trait path when found. Undefined trait
    /// names are *not* reported here — the typechecker emits a more specific
    /// "unknown trait" diagnostic during bound validation, and double-erroring
    /// would be noise.
    pub(crate) fn resolve_trait_bound(&mut self, bound: &TraitBound) {
        if let Some(first) = bound.path.first() {
            if let Some(sym) = self.table.lookup(first) {
                let id = sym.id;
                self.record_resolution(&bound.span, id);
            }
        }
        if let Some(ref args) = bound.generic_args {
            for arg in args {
                match arg {
                    GenericArg::Type(ty) => self.resolve_type_expr(ty),
                    GenericArg::Const(expr) => self.resolve_expr(expr),
                    GenericArg::Shape(_) => {
                        // Shape-literal dims resolve under the Dim/Shape kind
                        // system (Phase 11 Q1) — identifiers inside a shape literal
                        // name Dim-kinded / variadic shape params the resolver
                        // cannot see until that lands; deliberately not walked.
                    }
                }
            }
        }
    }

    /// Define each generic param as a `TypeParam` symbol and record its inline
    /// bounds. Trait paths in bounds are resolved so they appear in the
    /// resolution map. Returns the mapping from param name to defined SymbolId
    /// (used by where-clause resolution to merge clause-level bounds in).
    pub(crate) fn define_generic_params(
        &mut self,
        generics: &GenericParams,
    ) -> HashMap<String, SymbolId> {
        let mut by_name = HashMap::new();
        for param in &generics.params {
            let kind = if param.is_const {
                SymbolKind::ConstParam
            } else {
                SymbolKind::TypeParam
            };
            match self
                .table
                .define(param.name.clone(), kind, param.span, false)
            {
                Ok(id) => {
                    self.table.record_generic_bounds(id, &param.bounds);
                    by_name.insert(param.name.clone(), id);
                }
                Err(e) => self.errors.push(e),
            }
            for bound in &param.bounds {
                self.resolve_trait_bound(bound);
            }
            // Const params reference their declared type via the source AST;
            // resolve the type expression so its references appear in the
            // resolution map alongside other resolved type expressions.
            if let Some(ty) = &param.const_type {
                self.resolve_type_expr(ty);
            }
        }
        by_name
    }

    /// Walk a where clause and merge `where T: Bound` constraints into the
    /// existing generic-param bound map. `params_by_name` lets the helper map
    /// the textual `T` to the freshly-defined param SymbolId without searching
    /// scopes (which could match an unrelated outer `T` shadowed by ours).
    /// Trait paths in bounds and equality RHS types are resolved so references
    /// land in the resolution map.
    pub(crate) fn resolve_where_clause(
        &mut self,
        where_clause: &WhereClause,
        params_by_name: &HashMap<String, SymbolId>,
    ) {
        for constraint in &where_clause.constraints {
            match constraint {
                WhereConstraint::TypeBound {
                    type_name,
                    bounds,
                    span,
                } => {
                    if let Some(&param_id) = params_by_name.get(type_name) {
                        self.table.record_generic_bounds(param_id, bounds);
                        // The constrained name is a use of the parameter,
                        // for references and rename (B-2026-12-03-92).
                        self.resolve_path_expr(&crate::ast::PathExpr {
                            segments: vec![type_name.clone()],
                            generic_args: None,
                            effect_args: None,
                            span: Span {
                                length: type_name.len(),
                                ..*span
                            },
                        });
                    }
                    for bound in bounds {
                        self.resolve_trait_bound(bound);
                    }
                }
                WhereConstraint::AssocTypeEq { ty, .. } => {
                    self.resolve_type_expr(ty);
                }
                WhereConstraint::ProjectionBound {
                    projection, bounds, ..
                } => {
                    // Resolve the projection's receiver-and-assoc path so
                    // the receiver type-param lands in the resolution map.
                    // GAT slice 8a: bounds carry the trait-bound paths
                    // (e.g., `FromIterator[i64]`); they also resolve so
                    // the trait reference is recorded.
                    self.resolve_type_expr(projection);
                    for bound in bounds {
                        self.resolve_trait_bound(bound);
                    }
                }
                WhereConstraint::ConstPredicate { expr, .. } => {
                    self.resolve_expr(expr);
                }
            }
        }
    }

    // ── Pattern resolution ──────────────────────────────────────

    /// design.md §3 CN-2: a binding is Value-class (snake_case). The parser
    /// checks parameters and `ref` bindings; a bare name in a pattern is a
    /// binding only when it names no unit variant, which is known here
    /// (B-2026-11-06-18). A Const-class name that names a `const` gets its
    /// own wording: a pattern never compares against a constant.
    ///
    /// Returns the error's index and the suggested name when the binding
    /// can be renamed to it: the caller defines the binding, then queues
    /// the rename of it and its uses ([`Self::queue_binding_rename`]).
    fn check_binding_name_class(&mut self, name: &str, span: Span) -> Option<(usize, String)> {
        use crate::lexer::IdentClass;
        let actual = crate::lexer::classify_ident(name);
        // A reserved name (`Fn`) is refused by `define` as reserved: one
        // report is enough.
        if actual == IdentClass::Value
            || name.starts_with("__")
            || super::SymbolTable::RESERVED_IDENTIFIERS
                .iter()
                .any(|(r, _)| *r == name)
        {
            return None;
        }
        let actual_desc = if actual == IdentClass::Type {
            "Type-class"
        } else {
            "Const-class"
        };
        let suggestion = crate::lexer::suggest_name_for_class(name, IdentClass::Value);
        let advice = match &suggestion {
            Some(s) => format!("consider renaming to `{s}`"),
            None => "rename it to snake_case".to_string(),
        };
        let names_const = self
            .table
            .lookup(name)
            .is_some_and(|s| matches!(s.kind, SymbolKind::Constant));
        let note = if names_const {
            format!(
                "; a pattern binds a fresh name and never compares against the constant \
                 `{name}`: write a guard (`x if x == {name}`) to compare"
            )
        } else {
            String::new()
        };
        self.errors.push(ResolveError {
            message: format!(
                "`{name}` is {actual_desc} but binding names must be Value-class \
                 (snake_case) (design.md §3 CN-2); {advice}{note}"
            ),
            span,
            kind: ResolveErrorKind::BindingNameClass,
            suggestion: suggestion.as_ref().map(|s| format!("rename to `{s}`")),
            replacement: None,
            stub_hint: None,
        });
        // A name that is a constant's may be meant as a comparison, which
        // the note offers; no rename is the fix there.
        suggestion
            .filter(|_| !names_const)
            .filter(|_| {
                // B-2026-12-30-5: in a refutable let-else pattern a known
                // unit variant (prelude or user-defined, e.g. `Red`) is
                // ambiguous with a binding; never case-normalize it into
                // one. Ordinary `let` bindings keep their case fix.
                !(self.defining_let_else
                    && (crate::prelude::PRELUDE_VARIANTS.contains(&name)
                        || crate::prelude::PATTERN_VARIANTS
                            .iter()
                            .any(|(v, _)| *v == name)
                        || self.pattern_variant_ref(name).is_some()))
            })
            .map(|s| (self.errors.len() - 1, s))
    }

    /// Queue the E0127 rename of the binding `defined`, written as `name`
    /// at the end of `span`, to the name its diagnostic suggests:
    /// `attach_module_binding_renames` adds the uses, or withholds the
    /// whole rename when one cannot be placed (B-2026-11-21-74).
    fn queue_binding_rename(
        &mut self,
        pending: Option<(usize, String)>,
        defined: &Result<SymbolId, ResolveError>,
        name: &str,
        span: Span,
    ) {
        let (Some((error_index, new_name)), Ok(id)) = (pending, defined) else {
            return;
        };
        if span.length < name.len() {
            return;
        }
        let name_span = Span {
            offset: span.offset + span.length - name.len(),
            length: name.len(),
            ..span
        };
        self.pending_binding_renames
            .push(crate::resolver::PendingBindingRename {
                error_index: Some(error_index),
                symbol: *id,
                new_name,
                name_span,
                diag_span: span,
                name_len: name.len(),
                local: true,
            });
    }

    pub(crate) fn resolve_pattern(&mut self, pattern: &Pattern) {
        match &pattern.kind {
            PatternKind::Wildcard => {}
            PatternKind::Binding(name) => {
                // `E.A` in pattern position is a unit variant, and so is a
                // bare name that already names one; record what it names.
                // A variant binds nothing, so it does not shadow itself: a
                // `None` written in the arm's body is still the variant.
                match self.pattern_variant_ref(name) {
                    Some((id, rest)) => self.record_node_ref(pattern.id, id, &rest),
                    // A dotted name is a path, never a fresh binding: an
                    // unknown root (`zzz.Mode.Slow`, a module that is not
                    // bound) is reported as the struct and tuple paths are,
                    // not bound as a catch-all (B-2026-10-27-24).
                    None if name.contains('.') => {
                        let first = name.split('.').next().unwrap_or(name);
                        self.error_undefined_name(first, pattern.span);
                    }
                    None => {
                        // A Type-class name here may be a bare variant of
                        // the scrutinee's enum, which only the type checker
                        // knows (a library enum's `NotFound`); it reports a
                        // Type-class binding there. A Const-class name is
                        // never a variant.
                        let rename = if crate::lexer::classify_ident(name)
                            != crate::lexer::IdentClass::Type
                        {
                            self.check_binding_name_class(name, pattern.span)
                        } else {
                            None
                        };
                        let defined = self.table.define(
                            name.clone(),
                            SymbolKind::Variable { is_mut: false },
                            pattern.span,
                            false,
                        );
                        self.queue_binding_rename(rename, &defined, name, pattern.span);
                        self.record_binding_node(&defined, pattern.id);
                    }
                }
            }
            PatternKind::Literal(_) => {}
            PatternKind::Struct {
                path,
                fields,
                has_rest: _, // `..` rest binds nothing — the resolver only
                             // needs to walk named-field sub-patterns.
            } => {
                // Resolve the struct/variant path
                if let Some(first) = path.first() {
                    if let Some(sym) = self.table.lookup(first) {
                        let id = sym.id;
                        self.record_resolution(&pattern.span, id);
                        self.record_node_ref(pattern.id, id, &path[1..]);
                    } else {
                        self.error_undefined_name(first, pattern.span);
                    }
                }
                // Define field bindings
                for field in fields {
                    if let Some(ref sub_pattern) = field.pattern {
                        self.resolve_pattern(sub_pattern);
                    } else {
                        // Shorthand: field name becomes binding, bound
                        // through the struct pattern's node.
                        let defined = self.table.define(
                            field.name.clone(),
                            SymbolKind::Variable { is_mut: false },
                            field.span,
                            false,
                        );
                        self.record_binding_node(&defined, pattern.id);
                    }
                }
            }
            PatternKind::TupleVariant { path, patterns } => {
                // Resolve the variant path
                if let Some(first) = path.first() {
                    if let Some(sym) = self.table.lookup(first) {
                        let id = sym.id;
                        self.record_resolution(&pattern.span, id);
                        self.record_node_ref(pattern.id, id, &path[1..]);
                    } else {
                        self.error_undefined_name(first, pattern.span);
                    }
                }
                for p in patterns {
                    self.resolve_pattern(p);
                }
            }
            PatternKind::Tuple(patterns) => {
                for p in patterns {
                    self.resolve_pattern(p);
                }
            }
            PatternKind::Or(alternatives) => {
                for alt in alternatives {
                    self.resolve_pattern(alt);
                }
            }
            PatternKind::RangePattern { .. } => {
                // No bindings to define
            }
            PatternKind::AtBinding {
                name,
                pattern: inner,
                ..
            } => {
                let defined = self.table.define(
                    name.clone(),
                    SymbolKind::Variable { is_mut: false },
                    inner.span,
                    false,
                );
                self.record_binding_node(&defined, pattern.id);
                self.resolve_pattern(inner);
            }
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                for p in prefix {
                    self.resolve_pattern(p);
                }
                if let Some(RestPattern::Bound(name, _)) = rest {
                    let defined = self.table.define(
                        name.clone(),
                        SymbolKind::Variable { is_mut: false },
                        pattern.span,
                        false,
                    );
                    self.record_binding_node(&defined, pattern.id);
                }
                for p in suffix {
                    self.resolve_pattern(p);
                }
            }
        }
    }

    /// What a binding-shaped pattern `name` names when it is really a unit
    /// variant: a dotted path whose first segment resolves, or a bare name that
    /// resolves to a unit variant. The symbol and the segments after it.
    fn pattern_variant_ref(&self, name: &str) -> Option<(SymbolId, Vec<String>)> {
        let mut segs = name.split('.');
        let first = segs.next()?;
        let rest: Vec<String> = segs.map(str::to_string).collect();
        let sym = self.table.lookup(first)?;
        if !rest.is_empty() {
            return Some((sym.id, rest));
        }
        match &sym.kind {
            SymbolKind::EnumVariant {
                variant_kind: super::VariantSymbolKind::Unit,
                ..
            } => Some((sym.id, rest)),
            // A prelude variant (`None`, `Less`, ...) is a scope-0 symbol
            // with a synthetic span, unless user code shadows the name.
            SymbolKind::Function { .. }
                if sym.span.line == 0
                    && sym.span.column == 0
                    && (crate::prelude::PRELUDE_VARIANTS.contains(&first)
                        || crate::prelude::PATTERN_VARIANTS
                            .iter()
                            .any(|(v, _)| *v == first)) =>
            {
                Some((sym.id, rest))
            }
            _ => None,
        }
    }

    /// Define bindings from a let-pattern (used for `let` statements).
    /// Define the bindings introduced by a non-`let` pattern (function
    /// params, closure params, `for`-loop variables). No top-level shadowing:
    /// a name already bound in the current scope is a duplicate-definition
    /// error (e.g. `fn f(x: i64, x: i64)`).
    pub(crate) fn define_pattern_bindings(&mut self, pattern: &Pattern, is_mut: bool) {
        let mut bound = std::collections::HashSet::new();
        self.define_pattern_bindings_inner(pattern, is_mut, false, &mut bound);
    }

    /// Define the bindings of a `let`/`let mut` pattern. A *top-level*
    /// re-binding of a name already present in the current scope **shadows**
    /// it (creates a fresh binding) rather than erroring — design.md
    /// § Variables > Shadowing. Duplicate binders *within the same pattern*
    /// (e.g. `let (a, a) = ...`) are still rejected, tracked via `bound`.
    /// A `fn` parameter's pattern: [`Self::define_pattern_bindings`] without
    /// the binding-class check, which the parser already made.
    pub(crate) fn define_fn_param_bindings(&mut self, pattern: &Pattern) {
        self.defining_fn_params = true;
        self.define_pattern_bindings(pattern, false);
        self.defining_fn_params = false;
    }

    pub(crate) fn define_let_bindings(&mut self, pattern: &Pattern, is_mut: bool) {
        let mut bound = std::collections::HashSet::new();
        self.define_pattern_bindings_inner(pattern, is_mut, true, &mut bound);
    }

    /// Define a single leaf binder. When `allow_shadow` is set, an existing
    /// same-scope binding is shadowed; otherwise it is a duplicate error.
    /// In both modes, a name that already appears *in this pattern* (tracked
    /// in `bound`) is a duplicate-binder error.
    fn define_binding_leaf(
        &mut self,
        name: &str,
        is_mut: bool,
        span: Span,
        node: Option<NodeId>,
        allow_shadow: bool,
        bound: &mut std::collections::HashSet<String>,
    ) {
        let rename = if self.defining_fn_params {
            None
        } else {
            self.check_binding_name_class(name, span)
        };
        if !bound.insert(name.to_string()) {
            self.errors.push(ResolveError {
                message: format!("'{}' is bound more than once in the same pattern", name),
                span,
                kind: ResolveErrorKind::DuplicateDefinition,
                suggestion: Some(format!(
                    "rename one of the two '{name}' bindings, or match the second position with `_`"
                )),
                replacement: None,
                stub_hint: None,
            });
            return;
        }
        let result = if allow_shadow {
            self.table.define_shadowable(
                name.to_string(),
                SymbolKind::Variable { is_mut },
                span,
                false,
            )
        } else {
            self.table.define(
                name.to_string(),
                SymbolKind::Variable { is_mut },
                span,
                false,
            )
        };
        self.queue_binding_rename(rename, &result, name, span);
        if let Some(node) = node {
            self.record_binding_node(&result, node);
        }
        if let Err(e) = result {
            self.errors.push(e);
        }
    }

    fn define_pattern_bindings_inner(
        &mut self,
        pattern: &Pattern,
        is_mut: bool,
        allow_shadow: bool,
        bound: &mut std::collections::HashSet<String>,
    ) {
        match &pattern.kind {
            PatternKind::Binding(name) => {
                self.define_binding_leaf(
                    name,
                    is_mut,
                    pattern.span,
                    Some(pattern.id),
                    allow_shadow,
                    bound,
                );
            }
            PatternKind::Struct {
                path,
                fields,
                has_rest: _,
            } => {
                // Resolve the struct name
                if let Some(first) = path.first() {
                    if let Some(sym) = self.table.lookup(first) {
                        let id = sym.id;
                        self.record_resolution(&pattern.span, id);
                        self.record_node_ref(pattern.id, id, &path[1..]);
                    } else {
                        self.error_undefined_name(first, pattern.span);
                    }
                }
                for field in fields {
                    if let Some(ref sub_pattern) = field.pattern {
                        self.define_pattern_bindings_inner(
                            sub_pattern,
                            is_mut,
                            allow_shadow,
                            bound,
                        );
                    } else {
                        // Shorthand: bound through the struct pattern's node,
                        // as in a match arm.
                        self.define_binding_leaf(
                            &field.name,
                            is_mut,
                            field.span,
                            Some(pattern.id),
                            allow_shadow,
                            bound,
                        );
                    }
                }
            }
            PatternKind::TupleVariant { path, patterns } => {
                if let Some(first) = path.first() {
                    if let Some(sym) = self.table.lookup(first) {
                        let id = sym.id;
                        self.record_resolution(&pattern.span, id);
                        self.record_node_ref(pattern.id, id, &path[1..]);
                    } else {
                        self.error_undefined_name(first, pattern.span);
                    }
                }
                for p in patterns {
                    self.define_pattern_bindings_inner(p, is_mut, allow_shadow, bound);
                }
            }
            PatternKind::Tuple(patterns) => {
                for p in patterns {
                    self.define_pattern_bindings_inner(p, is_mut, allow_shadow, bound);
                }
            }
            PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::RangePattern { .. } => {}
            PatternKind::Or(alternatives) => {
                // Bindings from first alternative (all alts should bind same names)
                if let Some(first) = alternatives.first() {
                    self.define_pattern_bindings_inner(first, is_mut, allow_shadow, bound);
                }
            }
            PatternKind::AtBinding {
                name,
                pattern: inner,
                ..
            } => {
                self.define_binding_leaf(
                    name,
                    is_mut,
                    inner.span,
                    Some(pattern.id),
                    allow_shadow,
                    bound,
                );
                self.define_pattern_bindings_inner(inner, is_mut, allow_shadow, bound);
            }
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                for p in prefix {
                    self.define_pattern_bindings_inner(p, is_mut, allow_shadow, bound);
                }
                if let Some(RestPattern::Bound(name, _)) = rest {
                    self.define_binding_leaf(
                        name,
                        is_mut,
                        pattern.span,
                        Some(pattern.id),
                        allow_shadow,
                        bound,
                    );
                }
                for p in suffix {
                    self.define_pattern_bindings_inner(p, is_mut, allow_shadow, bound);
                }
            }
        }
    }

    // ── Effect resolution ───────────────────────────────────────

    pub(crate) fn resolve_effect_list(&mut self, effects: &EffectList) {
        for item in &effects.items {
            match item {
                EffectItem::Verb(verb) => {
                    self.resolve_effect_verb(verb);
                }
                EffectItem::Group(name) => {
                    if let Some(sym) = self.table.lookup(name) {
                        if matches!(sym.kind, SymbolKind::TypeParam) && name != "Self" {
                            self.errors.push(ResolveError {
                                message: format!(
                                    "`{name}` is a type parameter, not an effect variable; an \
                                     effect set is declared `[with {name}]`"
                                ),
                                span: effects.span,
                                kind: ResolveErrorKind::EffectVarKindMismatch,
                                suggestion: None,
                                replacement: None,
                                stub_hint: None,
                            });
                            continue;
                        }
                        let id = sym.id;
                        self.record_resolution(&effects.span, id);
                    } else {
                        self.error_undefined_name(name, effects.span);
                    }
                }
                EffectItem::Polymorphic => {}
                EffectItem::Variable(_) => {} // declared in [with E]; no resolution needed
            }
        }
    }

    pub(crate) fn resolve_effect_verb(&mut self, verb: &EffectVerb) {
        for resource in &verb.resources {
            let name = resource.path.join(".");
            let first = resource.path.first().map(|s| s.as_str()).unwrap_or("");
            // B-2026-10-31-4 — a resource rooted at the receiver (`sends(self)`,
            // `writes(self.cache)`; design.md § Value-rooted resources). `self`
            // is the receiver parameter, so it roots a resource exactly where
            // the method has one.
            if first == "self" {
                if !self
                    .table
                    .lookup("self")
                    .is_some_and(|s| matches!(s.kind, SymbolKind::SelfValue))
                {
                    self.errors.push(ResolveError {
                        message: format!(
                            "the resource `{name}` is rooted at `self`, and this function has no `self` receiver"
                        ),
                        span: resource.span,
                        kind: ResolveErrorKind::UndefinedName,
                        suggestion: None,
                        replacement: None,
                        stub_hint: None,
                    });
                }
                continue;
            }
            // B-2026-10-31-9 — a resource rooted at a parameter of any type
            // (`writes(f)` on a `File`, `receives(listener)`): substituted by
            // the argument at each call (design.md § Value-rooted resources).
            if self.value_resource_params.iter().any(|p| p == first) {
                continue;
            }
            // A resource a library clause names is the library's own
            // (`Channel`, `Pipe`, `Network`), resolved in its scope, never in
            // the program's: the scope here is the whole program's, where a
            // program's own type or trait of that name would shadow it and
            // refuse the library's clause (review-thread ruling 2026-12-02,
            // B-2026-12-03-2).
            if self
                .program
                .library_start
                .is_some_and(|start| resource.span.offset >= start)
            {
                continue;
            }
            if let Some(sym) = self.table.lookup(first) {
                // Phase-10 (`std.web` gating): the symbol must actually be
                // resource-shaped. Without this check any in-scope name
                // satisfies a verb clause — `writes(Display)` in native
                // code silently resolved against the prelude `Display`
                // (fmt) TRAIT instead of erroring until `std.web.Display`
                // is imported, making the module gate hollow for every
                // colliding name. `Import` is accepted as-is: in
                // single-file mode there is no tree to chase the target's
                // kind through, and in tree mode the import-site
                // validation already confirmed the item exists.
                // B-2026-08-21-32 — a VALUE-ROOTED channel resource. design.md
                // :6049 attaches `sends` / `receives` to the channel VALUE, and
                // writes the whole `Sender`/`Receiver` API in that vocabulary
                // (`with sends(tx)` on a `tx: Sender[T]` parameter). Checked
                // before the kind table below, because the symbol IS a
                // variable — the arm that used to reject it.
                //
                // Purely syntactic: the parameter's declared type is right
                // there in the signature, which is what lets the resolver
                // answer this at all, running as it does before typecheck.
                if resource.path.len() == 1
                    && self.channel_resource_params.iter().any(|p| p == first)
                {
                    continue;
                }
                // B-2026-10-25-40 — the channel a clause cannot name. A
                // function type's parameters have no names, so a slot such as
                // `Fn(ref Receiver[String]) -> String` has no `rx` to root
                // `receives(rx)` at, and the effect checker charges a callback
                // that receives on its parameter with the collapsed resource
                // `CHANNEL_RESOURCE_CANONICAL`. `sends(Channel)` /
                // `receives(Channel)` spell that resource: some channel, the
                // clause cannot say which, so it conflicts with every channel
                // (core-semantics.md §12 item 5). Only under the two channel
                // verbs: `writes(Channel)` still names the prelude type.
                if resource.path.len() == 1
                    && first == crate::ast::CHANNEL_RESOURCE_CANONICAL
                    && matches!(sym.kind, SymbolKind::Primitive)
                    && matches!(verb.kind, EffectVerbKind::Sends | EffectVerbKind::Receives)
                {
                    continue;
                }
                let kind_label = match &sym.kind {
                    SymbolKind::EffectResource | SymbolKind::Import { .. } => None,
                    // Dotted resource paths (`reads(net.Conn)`) resolve
                    // their first segment to a module binding.
                    SymbolKind::Module if resource.path.len() > 1 => None,
                    SymbolKind::Trait { .. } | SymbolKind::TraitAlias => Some("a trait"),
                    SymbolKind::Struct { .. } => Some("a struct"),
                    SymbolKind::Enum { .. } => Some("an enum"),
                    SymbolKind::Union { .. } => Some("a union"),
                    SymbolKind::Function { .. } | SymbolKind::ExternFunction => {
                        Some("a function")
                    }
                    // Scope-0 registers every prelude type AND trait as
                    // `Primitive` (`register_prelude_symbols`) — this is
                    // the arm the `Display`-collision case lands in.
                    SymbolKind::Primitive => Some("a prelude type or trait"),
                    SymbolKind::Variable { .. } => Some("a variable"),
                    SymbolKind::EffectGroup => Some(
                        "an effect group — groups appear bare in a `with` clause, not inside a verb",
                    ),
                    _ => Some("not a resource declaration"),
                };
                if let Some(kind_label) = kind_label {
                    // Guidance lives in the message — `suggestion` renders
                    // as a `did you mean \`X\`?` name replacement, which
                    // has no sensible value here.
                    self.errors.push(ResolveError {
                        message: format!(
                            "'{}' is not an effect resource (it is {}); declare `effect resource {};` or import one (e.g. `import std.web.{};`)",
                            name, kind_label, first, first
                        ),
                        span: resource.span,
                        kind: ResolveErrorKind::UndefinedName,
                        suggestion: None,
                        replacement: None,
                        stub_hint: None,
                    });
                    continue;
                }
                let id = sym.id;
                self.record_resolution(&resource.span, id);
            } else {
                // Same guidance shape as the wrong-kind arm above: name the
                // fix, don't just name the failure (B-2026-08-02-4 — the FFI
                // lint suggests `allocates(Heap)` and users land here when
                // no `effect resource Heap;` declaration exists).
                self.errors.push(ResolveError {
                    message: format!(
                        "undefined effect resource '{}'; declare `effect resource {};` or import one (e.g. `import std.web.{};`)",
                        name, first, first
                    ),
                    span: resource.span,
                    kind: ResolveErrorKind::UndefinedName,
                    suggestion: None,
                    replacement: None,
                    stub_hint: None,
                });
            }
            // Resolve parameterized resource expression
            if let Some(ref param_expr) = resource.param {
                self.resolve_expr(param_expr);
            }
        }
    }
}
