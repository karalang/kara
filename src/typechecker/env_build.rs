//! TypeEnv population: pass-1 walk over the program (plus the baked
//! stdlib + compiler intrinsics) that registers every struct, enum,
//! function, trait, impl, const, type alias, distinct type, opaque
//! foreign type, and extern function into `self.env`.
//!
//! Houses `build_type_env` (the driver), `collect_import_origins`,
//! the stdlib bootstrap (`register_baked_stdlib`,
//! `register_compiler_intrinsic_env`, `register_stdlib_impls`),
//! and the per-item-kind `env_add_*` registrars plus the
//! impl-coherence helpers (`impl_overlap_conflict`, `register_builtin_impl`).
//! Lives in a sibling `impl<'a> super::TypeChecker<'a>` block.

use crate::ast::*;
use std::collections::{HashMap, HashSet};

use super::env::{
    EnumInfo, FunctionSig, ImplAssocTypeEntry, ImplInfo, RefinementPred, StructInfo, TraitInfo,
    UnionInfo,
};
use super::inference::substitute_type_params;
use super::types::{
    method_callee_type_name, type_display, type_is_fully_concrete, FloatSize, IntSize, SubstValue,
    Type, UIntSize, VariantTypeInfo,
};
use super::{
    extract_derived_traits, extract_must_use_message, find_item_visibility, has_display_snake_case,
    has_repr_c, normalize_bounds_into_where_clause, shared_struct_mut_field_names, TypeErrorKind,
};

/// Outcome of the impl-coherence overlap check (`impl_overlap_conflict`).
enum ImplOverlap {
    /// Whole-impl coherence conflict — kept as the v1 rejection: a trait impl
    /// overlapping another trait impl on the same `(trait, target)` pair, or a
    /// generic-vs-specialized trait-impl overlap. The user must pick one.
    WholeImpl,
    /// An inherent specialized impl (`impl Column[i64] { .. }`) redefines one
    /// or more method names already provided by a coexisting inherent impl.
    /// That is specialization — still rejected — but the diagnostic names the
    /// offending methods. Disjoint-method inherent impls are admitted instead.
    MethodRedefinition(Vec<String>),
    /// A second impl of one trait whose header unifies with an existing
    /// one's, bounds ignored: `impl T for S` twice, `impl[X: Eq] T for B[X]`
    /// beside `impl[X: Ord] T for B[X]` (design.md § Coherence, "a type
    /// implements a trait once"). Names the first impl's associated types.
    Duplicate(Vec<(String, Type)>),
}

impl<'a> super::TypeChecker<'a> {
    // ── Build Type Environment (Pass 1) ─────────────────────────

    pub(super) fn build_type_env(&mut self) {
        // Two-step stdlib seeding (CR-202):
        //   1. Walk every item in `runtime/stdlib/*.kara` (baked into
        //      the binary via `prelude::STDLIB_PROGRAMS`) and register
        //      it through the same `env_add_*` paths user items use.
        //   2. Register the residual compiler-internal entries that
        //      have no syntactic representation in baked source —
        //      `impl_assoc_types` mappings, the `Iterator` parametric
        //      pseudo-struct, primitive operator impls, etc.
        self.register_baked_stdlib();
        self.register_compiler_intrinsic_env();

        // MUST precede every local item walk below — see the method's docs.
        self.register_imported_type_aliases();

        let items: &[Item] = &self.program.items;

        // Stub pre-pass for self-referential shared types. Field-type
        // lowering inside `env_add_struct` / `env_add_enum` calls
        // `lower_type_expr`, which checks `env.structs` / `env.enums`
        // for `is_shared` to decide whether to return `Type::Shared(name)`
        // vs `Type::Named { name, args: [] }`. Without the stub, a
        // shared struct's own self-reference resolves before the parent
        // entry is inserted and falls through to `Type::Named` — later
        // uses of the same name resolve to `Type::Shared`, and the two
        // representations fail `types_compatible` with the visually
        // identical "expected 'Option<S>', found 'Option<S>'"
        // diagnostic. Insert empty-fields stubs first so the self-ref
        // path hits the populated entry; the real pass below overwrites
        // with the fully-lowered fields.
        for item in items {
            match item {
                Item::StructDef(s) => {
                    let gp = Self::generic_param_names(&s.generic_params);
                    if let Some(positions) = Self::shape_param_positions(&s.generic_params) {
                        self.env
                            .shape_param_positions
                            .insert(s.name.clone(), positions);
                    }
                    if let Some(positions) = Self::const_param_positions(&s.generic_params) {
                        self.env
                            .const_param_positions
                            .insert(s.name.clone(), positions);
                    }
                    self.record_generic_defaults(&s.name, &s.generic_params);
                    let derived_traits = extract_derived_traits(&s.attributes);
                    let must_use_message = extract_must_use_message(&s.attributes);
                    if !s.stdlib_origin {
                        self.env.user_type_decl_spans.insert(s.name.clone(), s.span);
                    }
                    self.env.structs.insert(
                        s.name.clone(),
                        StructInfo {
                            generic_params: gp,
                            fields: Vec::new(),
                            field_attrs: std::collections::HashMap::new(),
                            // Empty-fields stub; `env_add_struct` overwrites
                            // this entry with the fully-lowered fields and the
                            // real `mut_fields` set below.
                            mut_fields: HashSet::new(),
                            derived_traits,
                            no_rc: s.no_rc,
                            is_shared: s.is_shared,
                            is_par: s.is_par,
                            must_use_message,
                            is_non_exhaustive: s.is_non_exhaustive,
                            defining_stdlib_origin: s.stdlib_origin,
                        },
                    );
                }
                Item::EnumDef(e) => {
                    let gp = Self::generic_param_names(&e.generic_params);
                    if let Some(positions) = Self::shape_param_positions(&e.generic_params) {
                        self.env
                            .shape_param_positions
                            .insert(e.name.clone(), positions);
                    }
                    if let Some(positions) = Self::const_param_positions(&e.generic_params) {
                        self.env
                            .const_param_positions
                            .insert(e.name.clone(), positions);
                    }
                    self.record_generic_defaults(&e.name, &e.generic_params);
                    let derived_traits = extract_derived_traits(&e.attributes);
                    let must_use_message = extract_must_use_message(&e.attributes);
                    if !e.stdlib_origin {
                        self.env.user_type_decl_spans.insert(e.name.clone(), e.span);
                    }
                    self.env.enums.insert(
                        e.name.clone(),
                        EnumInfo {
                            generic_params: gp,
                            variants: Vec::new(),
                            derived_traits,
                            is_shared: e.is_shared,
                            is_par: e.is_par,
                            must_use_message,
                            is_non_exhaustive: e.is_non_exhaustive,
                            defining_stdlib_origin: e.stdlib_origin,
                        },
                    );
                }
                _ => {}
            }
        }

        // An alias that renames a primitive, struct or enum (`type UserId =
        // i64`, `type TcpError = NetError`) is registered before the walk
        // below, so a function signature above it names the type rather than
        // an unknown `UserId` (B-2026-10-15-18: the appended library follows
        // the program). Other aliases may name items the walk registers.
        let renames = |t: &TypeAliasDef, env: &super::env::TypeEnv| {
            t.generic_params.is_none()
                && t.refinement.is_none()
                && matches!(&t.ty.kind, TypeKind::Path(p) if p.segments.len() == 1
                    && (env.structs.contains_key(&p.segments[0])
                        || env.enums.contains_key(&p.segments[0])
                        || crate::prelude::PRELUDE_PRIMITIVES.contains(&p.segments[0].as_str())))
        };
        let early: HashSet<&str> = items
            .iter()
            .filter_map(|it| match it {
                Item::TypeAlias(t) if renames(t, &self.env) => Some(t.name.as_str()),
                _ => None,
            })
            .collect();
        // An early alias's arguments may name a trait, `type Shapes =
        // Vec[dyn Shape]`, so the traits are registered before it too; the
        // pass below registers them again once those aliases exist.
        if items
            .iter()
            .any(|it| matches!(it, Item::TypeAlias(t) if early.contains(t.name.as_str())))
        {
            for item in items {
                match item {
                    Item::TraitDef(t) => self.env_add_trait(t),
                    Item::MarkerTrait(t) => self.env_add_marker_trait(t),
                    _ => {}
                }
            }
        }
        for item in items {
            if let Item::TypeAlias(t) = item {
                if early.contains(t.name.as_str()) {
                    self.lint_override_stack.push(t.lint_overrides.clone());
                    self.env_add_type_alias(t);
                    self.lint_override_stack.pop();
                }
            }
        }

        // A trait's entry is read off its declaration alone, so every trait
        // is registered before the walk: a signature above the trait names
        // it in `dyn Shape` as items are otherwise order-free (B-2026-11-19-37).
        // The walk registers each again, to the same entry.
        for item in items {
            match item {
                Item::TraitDef(t) => self.env_add_trait(t),
                Item::MarkerTrait(t) => self.env_add_marker_trait(t),
                _ => {}
            }
        }

        for item in items {
            // An item's own lint levels cover its header, which is lowered
            // here first: `#[allow(deprecated)] impl Old` or `fn mk() -> Old`
            // (design.md §17 Lint levels; B-2026-11-19-20).
            // A struct's, enum's or alias's covers the types it names
            // (B-2026-11-19-49).
            let header_lints = match item {
                Item::Function(f) => Some(f.lint_overrides.clone()),
                Item::ImplBlock(i) => Some(i.lint_overrides.clone()),
                Item::StructDef(s) => Some(s.lint_overrides.clone()),
                Item::EnumDef(e) => Some(e.lint_overrides.clone()),
                Item::TypeAlias(t) => Some(t.lint_overrides.clone()),
                Item::TraitDef(t) => Some(t.lint_overrides.clone()),
                Item::ConstDecl(c) => Some(c.lint_overrides.clone()),
                Item::DistinctType(d) => Some(d.lint_overrides.clone()),
                _ => None,
            };
            let framed = header_lints.is_some_and(|l| {
                let some = !l.is_empty();
                if some {
                    self.lint_override_stack.push(l);
                }
                some
            });
            match item {
                Item::StructDef(s) => self.env_add_struct(s),
                Item::UnionDef(u) => self.env_add_union(u),
                Item::EnumDef(e) => self.env_add_enum(e),
                Item::Function(f) => self.env_add_function(f),
                Item::TraitDef(t) => self.env_add_trait(t),
                Item::TraitAlias(t) => self.env_add_trait_alias(t),
                Item::MarkerTrait(t) => self.env_add_marker_trait(t),
                Item::ImplBlock(i) => self.env_add_impl(i),
                Item::ConstDecl(c) => self.env_add_const(c),
                Item::ModuleBinding(b) => self.env_add_module_binding(b),
                Item::TypeAlias(t) if !early.contains(t.name.as_str()) => {
                    self.env_add_type_alias(t)
                }
                Item::ExternFunction(e) => self.env_add_extern_function(e),
                Item::ExternBlock(b) => {
                    for it in &b.items {
                        match it {
                            ExternItem::Function(f) => self.env_add_extern_function(f),
                            ExternItem::OpaqueType(o) => self.env_add_opaque_foreign_type(o),
                        }
                    }
                }
                Item::DistinctType(d) => self.env_add_distinct_type(d),
                Item::EffectResource(r) => {
                    // v2 core §14.1, §14.7: `Env`, `Clock` and `RandomSource`
                    // are the library's, bound and called through its
                    // provider traits; a program's own declaration of one
                    // shadowed it with a resource no check or build could
                    // bind (B-2026-10-25-24).
                    // A program's own `effect resource Network;` predates
                    // the provider (§14.12), which only a program that
                    // names `NetworkProvider` gets, and stays its own.
                    if self.cli_lint_overrides.strict_core
                        && r.span.offset < self.program.library_start.unwrap_or(usize::MAX)
                        && r.name != "Network"
                    {
                        if let Some(t) = crate::typechecker::library_provider_trait(&r.name) {
                            self.type_error_with_fix_it(
                                format!(
                                    "`{0}` is declared by the library, as `effect resource \
                                     {0}: {t}` with a default provider (core-semantics.md \
                                     §14.1, §14.7): delete this declaration, and implement \
                                     `{t}` for a provider bound with `with_provider[{0}]`",
                                    r.name
                                ),
                                r.span,
                                TypeErrorKind::TypeMismatch,
                                super::FixIt {
                                    span: r.span,
                                    replacement: String::new(),
                                },
                            );
                            continue;
                        }
                    }
                    self.user_effect_resources
                        .insert(r.name.clone(), r.provider_bounds.clone());
                    if let Some(k) = &r.key_param {
                        self.resource_key_types.insert(r.name.clone(), k.ty.clone());
                    }
                }
                _ => {}
            }
            if framed {
                self.lint_override_stack.pop();
            }
        }

        // Resolve module-const values for downstream consumers that lack the
        // `eval_const_expr` driver. Exhaustiveness checking reads
        // `env.const_values` to fold a const-named range-pattern bound
        // (`MIN_AGE..=MAX_AGE`) into a concrete interval. Runs after the item
        // loop so an enum-variant-valued const sees a fully-populated
        // `env.enums`. Failures are silent here — a non-const initializer is
        // reported by the const decl's own check elsewhere.
        for item in items {
            if let Item::ConstDecl(c) = item {
                let ty = self.lower_type_expr(&c.ty, &[]);
                if let Ok(cv) = self.eval_const_expr(&c.value, &ty) {
                    self.env.const_values.insert(c.name.clone(), cv);
                }
            }
        }

        // Resolve a representative override type for every trait-less
        // user resource so `resolve_path_type` can type `R.method(...)`
        // dispatch sites from the override's inherent impl (the trait-ful
        // case types from the trait declaration instead and needs no
        // scan). Runs after the items pass so `user_effect_resources` is
        // populated.
        self.collect_user_resource_override_types(items);

        // Cross-module origins: record every imported item's declared
        // visibility in its origin module so `check_signature_visibility`
        // and `infer_field_access` can enforce three-level rules across
        // modules. Silent when `tree` is unset (single-file mode).
        self.collect_import_origins();
    }

    /// Resolve a representative override type name for every trait-less
    /// user `effect resource` by scanning function / impl-method bodies
    /// for `with_provider[R](provider, ...)` sites. Mirrors codegen's
    /// eager ambient-vtable pre-pass (`emit_ambient_provider_vtables`):
    /// the provider type is recovered syntactically from a struct
    /// literal, a `let`-bound provider binding, or a constructor call
    /// whose declared return type is a plain named type. Shapes the scan
    /// can't see (function params, field projections, …) simply leave
    /// the resource unrecorded — `resolve_path_type` then falls through
    /// to the pre-existing permissive path, so nothing that typechecked
    /// before is newly rejected.
    ///
    /// First resolvable site wins (`or_insert`): all overrides of a
    /// resource must share their lowered method signatures for vtable
    /// dispatch to work at all, so any one is representative.
    fn collect_user_resource_override_types(&mut self, items: &[Item]) {
        // Only trait-less user resources need a representative override;
        // trait-ful ones type their dispatch sites from the trait.
        if !self.user_effect_resources.values().any(|b| b.is_empty()) {
            return;
        }
        let ctor_returns = collect_ctor_return_type_names(items);
        let empty = HashMap::new();
        for item in items {
            match item {
                Item::Function(f) => {
                    self.scan_block_for_resource_overrides(&f.body, &ctor_returns, &empty)
                }
                Item::ImplBlock(imp) => {
                    for ii in &imp.items {
                        if let ImplItem::Method(m) = ii {
                            self.scan_block_for_resource_overrides(&m.body, &ctor_returns, &empty);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Block walker for [`Self::collect_user_resource_override_types`].
    /// Tracks `let p = <provider>` bindings (struct literal or ctor
    /// call) so a provider passed by identifier resolves to its type;
    /// `inherited` seeds the map with bindings from enclosing scopes so
    /// a nested `with_provider` inside a block-bodied closure still
    /// resolves an outer-bound provider.
    fn scan_block_for_resource_overrides(
        &mut self,
        block: &Block,
        ctor_returns: &HashMap<String, String>,
        inherited: &HashMap<String, String>,
    ) {
        let mut bindings: HashMap<String, String> = inherited.clone();
        for stmt in &block.stmts {
            match &stmt.kind {
                StmtKind::Let { pattern, value, .. } => {
                    if let PatternKind::Binding(name) = &pattern.kind {
                        if let Some(ty) = provider_type_name(value, &bindings, ctor_returns) {
                            bindings.insert(name.clone(), ty);
                        }
                    }
                    self.scan_expr_for_resource_overrides(value, &bindings, ctor_returns);
                }
                StmtKind::Expr(e) => {
                    self.scan_expr_for_resource_overrides(e, &bindings, ctor_returns)
                }
                _ => {}
            }
        }
        if let Some(tail) = &block.final_expr {
            self.scan_expr_for_resource_overrides(tail, &bindings, ctor_returns);
        }
    }

    fn scan_expr_for_resource_overrides(
        &mut self,
        expr: &Expr,
        bindings: &HashMap<String, String>,
        ctor_returns: &HashMap<String, String>,
    ) {
        match &expr.kind {
            ExprKind::Call { callee, args } => {
                if let Some((resource, provider_expr, closure_expr)) =
                    match_with_provider_call_shape(callee, args)
                {
                    if self
                        .user_effect_resources
                        .get(&resource)
                        .is_some_and(|b| b.is_empty())
                    {
                        if let Some(ty) = provider_type_name(provider_expr, bindings, ctor_returns)
                        {
                            self.user_resource_override_types
                                .entry(resource)
                                .or_insert(ty);
                        }
                    }
                    if let ExprKind::Closure { body, .. } = &closure_expr.kind {
                        self.scan_expr_for_resource_overrides(body, bindings, ctor_returns);
                    }
                    return;
                }
                for a in args {
                    self.scan_expr_for_resource_overrides(&a.value, bindings, ctor_returns);
                }
            }
            ExprKind::Block(b) => self.scan_block_for_resource_overrides(b, ctor_returns, bindings),
            ExprKind::Closure { body, .. } => {
                self.scan_expr_for_resource_overrides(body, bindings, ctor_returns)
            }
            _ => {}
        }
    }

    /// Register IMPORTED type aliases, before any local item is lowered.
    ///
    /// The ordering is load-bearing, and only for aliases.
    /// [`Self::collect_import_origins`] — which registers every other kind of
    /// imported item — runs at the END of `build_type_env`. That is harmless for
    /// an imported struct, enum or trait: those stay NOMINAL, so a signature
    /// lowered before the import was registered and an expression lowered after
    /// it both produce the same `Type::Named`, and they unify.
    ///
    /// An alias must EXPAND, so registering it late yields two different
    /// lowerings of one source name. Registering `type Row = Map[String, Value]`
    /// only at the end left `examples/db_pipeline`'s trait signature
    /// `Result[Vec[Row], DbError]` holding a nominal `Row` while the impl body's
    /// value expanded to `Map<String, Value>` — 16 fresh errors of the form
    /// `expected 'Map<String, Value>', found 'Row'`, strictly worse than the
    /// opaque-alias failure being fixed. B-2026-07-29-25.
    ///
    /// Deliberately narrow: this duplicates a slice of `collect_import_origins`'
    /// walk rather than hoisting that whole pass, because the rest of it has no
    /// ordering requirement and moving it would change registration precedence
    /// for every imported item kind. Re-registering the same alias later is a
    /// no-op `HashMap` insert.
    fn register_imported_type_aliases(&mut self) {
        let Some(tree) = self.tree else {
            return;
        };
        // A genuine local declaration wins over an import of the same name.
        let local_names: std::collections::HashSet<String> = self
            .program
            .items
            .iter()
            .filter_map(|it| match it {
                Item::StructDef(s) => Some(s.name.clone()),
                Item::EnumDef(e) => Some(e.name.clone()),
                Item::UnionDef(u) => Some(u.name.clone()),
                Item::TraitDef(t) => Some(t.name.clone()),
                Item::TypeAlias(t) => Some(t.name.clone()),
                _ => None,
            })
            .collect();
        // Collect first: the walk borrows `self.program`, and `env_add_*` needs
        // `&mut self`.
        let mut found: Vec<(String, TypeAliasDef, Vec<String>)> = Vec::new();
        for item in &self.program.items {
            let Item::Import(imp) = item else { continue };
            for ii in &imp.items {
                let bound = ii.alias.clone().unwrap_or_else(|| ii.name.clone());
                if local_names.contains(&bound) {
                    continue;
                }
                let Some((origin_path, origin_name)) =
                    crate::module::canonical_origin(tree, &imp.path, &ii.name)
                else {
                    continue;
                };
                let Some(&origin_id) = tree.graph.by_path.get::<[String]>(&origin_path) else {
                    continue;
                };
                // The import may BE an alias...
                let mut seeds: Vec<String> = Vec::new();
                for oitem in &tree.module(origin_id).items {
                    match oitem {
                        Item::TypeAlias(t) if t.name == origin_name => {
                            found.push((bound.clone(), t.clone(), origin_path.clone()));
                        }
                        // ...or an aggregate whose fields / variant payloads
                        // NAME one. `examples/db_pipeline`'s planner.kara
                        // imports `Query`, never `Row`, and meets `Row` only
                        // through `Query.Insert { row: Row }` — that path needs
                        // the same early registration, or the alias arrives
                        // late and iterating it reports `tuple pattern used but
                        // type is 'Row'`.
                        Item::StructDef(sd) if sd.name == origin_name => {
                            seeds = struct_referenced_names(sd);
                        }
                        Item::EnumDef(ed) if ed.name == origin_name => {
                            seeds = enum_referenced_names(ed);
                        }
                        _ => {}
                    }
                }
                // Alias-only transitive sweep over those names. Bounded by
                // `seen`, so a cyclic aggregate cannot spin.
                let mut work: std::collections::VecDeque<String> = seeds.into();
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                while let Some(dep) = work.pop_front() {
                    if !seen.insert(dep.clone()) || local_names.contains(&dep) {
                        continue;
                    }
                    for oitem in &tree.module(origin_id).items {
                        match oitem {
                            Item::TypeAlias(t) if t.name == dep => {
                                found.push((dep.clone(), t.clone(), origin_path.clone()));
                                for n in type_alias_referenced_names(t) {
                                    work.push_back(n);
                                }
                            }
                            Item::StructDef(sd) if sd.name == dep => {
                                for n in struct_referenced_names(sd) {
                                    work.push_back(n);
                                }
                            }
                            Item::EnumDef(ed) if ed.name == dep => {
                                for n in enum_referenced_names(ed) {
                                    work.push_back(n);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        // B-2026-11-17-114 — an imported `shared` aggregate is known to be
        // shared before the module's own signatures are lowered, as a local
        // one is through the stub pre-pass: otherwise `fn show(c: Counter)`
        // lowers `Counter` as a plain nominal while `make()` returns the
        // shared one, and the call reads "expected 'Counter', found
        // 'Counter'". The full definition overwrites the stub later.
        for item in &self.program.items {
            let Item::Import(imp) = item else { continue };
            for ii in &imp.items {
                let bound = ii.alias.clone().unwrap_or_else(|| ii.name.clone());
                if local_names.contains(&bound) {
                    continue;
                }
                let Some((origin_path, origin_name)) =
                    crate::module::canonical_origin(tree, &imp.path, &ii.name)
                else {
                    continue;
                };
                let Some(&origin_id) = tree.graph.by_path.get::<[String]>(&origin_path) else {
                    continue;
                };
                for oitem in &tree.module(origin_id).items {
                    match oitem {
                        Item::StructDef(sd)
                            if sd.name == origin_name && (sd.is_shared || sd.is_par) =>
                        {
                            self.env.structs.insert(
                                bound.clone(),
                                StructInfo {
                                    generic_params: Self::generic_param_names(&sd.generic_params),
                                    fields: Vec::new(),
                                    field_attrs: std::collections::HashMap::new(),
                                    mut_fields: HashSet::new(),
                                    derived_traits: extract_derived_traits(&sd.attributes),
                                    no_rc: sd.no_rc,
                                    is_shared: sd.is_shared,
                                    is_par: sd.is_par,
                                    must_use_message: extract_must_use_message(&sd.attributes),
                                    is_non_exhaustive: sd.is_non_exhaustive,
                                    defining_stdlib_origin: sd.stdlib_origin,
                                },
                            );
                        }
                        Item::EnumDef(ed)
                            if ed.name == origin_name && (ed.is_shared || ed.is_par) =>
                        {
                            self.env.enums.insert(
                                bound.clone(),
                                EnumInfo {
                                    generic_params: Self::generic_param_names(&ed.generic_params),
                                    variants: Vec::new(),
                                    derived_traits: extract_derived_traits(&ed.attributes),
                                    is_shared: ed.is_shared,
                                    is_par: ed.is_par,
                                    must_use_message: extract_must_use_message(&ed.attributes),
                                    is_non_exhaustive: ed.is_non_exhaustive,
                                    defining_stdlib_origin: ed.stdlib_origin,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
        for (bound, t, origin_path) in found {
            let mut local_def = t.clone();
            local_def.name = bound;
            self.env_add_type_alias(&local_def);
            // The alias body names types from ITS module, not the consumer's.
            self.register_transitive_type_deps(
                tree,
                type_alias_referenced_names(&t),
                &origin_path,
                &local_names,
            );
        }
    }

    /// Walk `self.program.items` imports, look each target up in the
    /// `ProgramTree`, and stash the (origin path, origin visibility) pair
    /// under the locally-bound name. CR-24 slice 6 (slice 7 extension:
    /// chases `pub import` re-export chains so cross-module field access and
    /// signature-leak checks see the canonical defining module, not the
    /// re-exporter).
    fn collect_import_origins(&mut self) {
        let Some(tree) = self.tree else {
            return;
        };
        // Items collected for env_add_* registration. Done in two
        // passes so the iteration borrow on `self.program.items` ends
        // before the env_add_* methods take `&mut self`.
        let mut imported_items: Vec<(String, crate::ast::Item, Vec<String>)> = Vec::new();
        // Inherent + trait `impl` blocks for imported types, pulled from the
        // type's DEFINING module so per-module typecheck can dispatch an
        // imported type's associated functions / methods. Without this,
        // `import providers.{InMemoryUserDB}` then `InMemoryUserDB.new()` (a
        // `pub fn new` in an `impl InMemoryUserDB` block back in providers.kara)
        // failed per-module typecheck with "no associated function 'new' on
        // type 'InMemoryUserDB'" — the import carried the STRUCT but not its
        // impl block — even though the merged super-program typechecks fine.
        // That made `karac build` (project mode) reject a program `karac run`
        // (super-program) accepts (B-2026-07-08-20).
        //
        // ALIASED imports are collected too (B-2026-07-29-22). They were
        // originally excluded on the reasoning that "an aliased type is
        // re-bound under a new name while the impl's target still names the
        // origin, so registering it as-is would be inconsistent". That holds
        // for the STRUCT re-binding above, which rewrites `name` to the bound
        // name — but it is backwards for the impl TABLE, which is keyed by the
        // type's own name and consulted through `Env::type_alias_canonical`'s
        // alias -> origin retry. Registering the impl UNCHANGED, under the
        // origin name, is exactly what that retry expects. Skipping it left
        // `env.impls` with no entry for the imported type at all, so
        // `import m.{Impl as W, Doer as D}` + `run[T: D](w: W)` was rejected
        // E0200 with both alias retries firing correctly against an empty
        // table.
        //
        // A SECOND copy is registered under the alias so method dispatch on an
        // alias-typed value (`w.go()`, where `w: Widget`) finds the methods —
        // the struct itself is registered only under the bound name, so an
        // origin-keyed impl alone leaves `Widget` method-less.
        let mut imported_impls: Vec<crate::ast::ImplBlock> = Vec::new();
        let mut imported_fns: Vec<String> = Vec::new();
        let mut imported_fn_types: Vec<(String, Function, Vec<String>)> = Vec::new();
        for item in &self.program.items {
            let Item::Import(imp) = item else { continue };
            for ii in &imp.items {
                // Canonical origin walks `pub import` re-exports to the
                // defining module. Falls back to the direct target when no
                // matching item exists (E0113 handles that case in the
                // resolver — typechecker skips the entry silently).
                let Some((origin_path, origin_name)) =
                    crate::module::canonical_origin(tree, &imp.path, &ii.name)
                else {
                    continue;
                };
                let Some(&origin_id) = tree.graph.by_path.get::<[String]>(&origin_path) else {
                    continue;
                };
                let origin_module = tree.module(origin_id);
                // A function imported from a module of the package binds its
                // name here, over the baked library function of that name
                // (`import ast.{take}` is not `std.mem`'s generic `take`), as
                // it does in the package's combined source (B-2026-10-25-34).
                if !origin_module.is_synthetic {
                    if let Some(f) = origin_module.items.iter().find_map(|it| match it {
                        Item::Function(f) if f.name == origin_name => Some(f),
                        _ => None,
                    }) {
                        imported_fns.push(ii.alias.clone().unwrap_or_else(|| ii.name.clone()));
                        // The types its signature names, resolved from ITS
                        // module: `mk() -> P` types `mk()` as `P` here even
                        // when `P` is not imported (B-2026-10-26-1).
                        imported_fn_types.push((
                            ii.alias.clone().unwrap_or_else(|| ii.name.clone()),
                            f.clone(),
                            origin_path.clone(),
                        ));
                    }
                }
                if let Some(vis) = find_item_visibility(origin_module, &origin_name) {
                    let bound = ii.alias.clone().unwrap_or_else(|| ii.name.clone());
                    // B-2026-07-29-10: an ALIASED trait import needs its
                    // canonical name reachable from the impl-table matcher,
                    // which has no access to `type_origins`. Record it on the
                    // env so `type_satisfies_trait` can retry under the name
                    // the impls are actually keyed by.
                    if bound != origin_name
                        && origin_module
                            .items
                            .iter()
                            .any(|it| matches!(it, Item::TraitDef(t) if t.name == origin_name))
                    {
                        self.env
                            .trait_alias_canonical
                            .insert(bound.clone(), origin_name.clone());
                    }
                    // B-2026-07-29-14: the type-side twin. An aliased STRUCT /
                    // ENUM / UNION import needs the same canonicalization, for
                    // the same reason — the impl table is keyed by the type's
                    // own name. Only the both-aliased shape (`Impl as Widget`
                    // AND `Doer as D`) exercised it, which is why -10 shipped
                    // with just the trait half.
                    if bound != origin_name
                        && origin_module.items.iter().any(|it| match it {
                            Item::StructDef(sd) => sd.name == origin_name,
                            Item::EnumDef(ed) => ed.name == origin_name,
                            Item::UnionDef(ud) => ud.name == origin_name,
                            _ => false,
                        })
                    {
                        self.env
                            .type_alias_canonical
                            .insert(bound.clone(), origin_name.clone());
                    }
                    self.type_origins
                        .insert(bound, (origin_path.clone(), origin_name.clone(), vis));
                }
                // Theme 4 follow-up (2026-05-10) — pull the imported
                // item's full definition into the local env so per-
                // module typecheck sees imported structs / enums /
                // traits as first-class types. Without this, struct
                // literals on imported types fired `E0207 NotAStruct`
                // even though resolution succeeded. The original CR-24
                // slice-6 surface only carried `(origin_path, name,
                // vis)` in `type_origins`; the full definition is
                // needed for struct-literal validation, variant
                // construction, and trait-method dispatch.
                for oitem in &origin_module.items {
                    let matches = match oitem {
                        Item::StructDef(s) => s.name == origin_name,
                        Item::EnumDef(e) => e.name == origin_name,
                        Item::TraitDef(t) => t.name == origin_name,
                        Item::TraitAlias(t) => t.name == origin_name,
                        Item::MarkerTrait(t) => t.name == origin_name,
                        // B-2026-07-29-25: a TYPE alias was missing here, so an
                        // imported `pub type Row = Map[String, Value];` never
                        // reached `env.type_aliases` and stayed an opaque
                        // nominal in the consumer — `let r: Row = Map.new();`
                        // failed with `expected 'Row', found 'Map<?T0, ?T1>'`
                        // while the identical alias declared locally worked.
                        Item::TypeAlias(t) => t.name == origin_name,
                        _ => false,
                    };
                    if matches {
                        imported_items.push((
                            ii.alias.clone().unwrap_or_else(|| ii.name.clone()),
                            oitem.clone(),
                            origin_path.clone(),
                        ));
                        break;
                    }
                }
                // Pull the imported type's `impl` blocks from its defining
                // module so its associated fns / methods dispatch under
                // per-module typecheck (B-2026-07-08-20) — see the
                // `imported_impls` declaration for why aliased imports are
                // included too (B-2026-07-29-22).
                let bound_name = ii.alias.clone().unwrap_or_else(|| ii.name.clone());
                for oitem in &origin_module.items {
                    let Item::ImplBlock(imp) = oitem else {
                        continue;
                    };
                    let TypeKind::Path(p) = &imp.target_type.kind else {
                        continue;
                    };
                    if p.segments.last().map(|s| s.as_str()) != Some(origin_name.as_str()) {
                        continue;
                    }
                    imported_impls.push(imp.clone());
                    // Alias twin, re-targeted at the bound name, so method
                    // dispatch on an alias-typed value resolves. Skipped when
                    // the names coincide — that would register the same impl
                    // twice and read as a coherence conflict.
                    if bound_name != origin_name {
                        let mut aliased = imp.clone();
                        if let TypeKind::Path(ap) = &mut aliased.target_type.kind {
                            if let Some(last) = ap.segments.last_mut() {
                                *last = bound_name.clone();
                            }
                        }
                        imported_impls.push(aliased);
                    }
                }
            }
        }
        // Names the CURRENT module defines itself. An import must yield to a
        // genuine local definition, but MUST shadow a prelude/stdlib-baked
        // type of the same name — exactly as a local definition already does.
        // The previous `env.{structs,enums,traits}.contains_key` guard skipped
        // on ANY collision, including the baked prelude, so `import x.Span;
        // Span { .. }` resolved to the prelude's tracing `Span` instead of the
        // import (the self-hosting lexer's cross-module split surfaced this).
        // `defining_stdlib_origin` can't distinguish the two here because the
        // always-on `STDLIB_PROGRAMS` bake doesn't flip it (only the gated
        // path does), so we test the current module's own items directly.
        let local_type_names: std::collections::HashSet<String> = self
            .program
            .items
            .iter()
            .filter_map(|it| match it {
                Item::StructDef(s) => Some(s.name.clone()),
                Item::EnumDef(e) => Some(e.name.clone()),
                Item::UnionDef(u) => Some(u.name.clone()),
                Item::TraitDef(t) => Some(t.name.clone()),
                Item::TraitAlias(t) => Some(t.name.clone()),
                Item::MarkerTrait(t) => Some(t.name.clone()),
                // A local TYPE alias shadows an import too. Missing while
                // imported aliases were never registered (B-2026-07-29-25), so
                // there was nothing for it to shadow.
                Item::TypeAlias(t) => Some(t.name.clone()),
                _ => None,
            })
            .collect();
        for name in imported_fns {
            let local = self
                .program
                .items
                .iter()
                .any(|it| matches!(it, Item::Function(f) if f.name == name));
            if !local {
                self.env.functions.remove(&name);
            }
        }
        for (bound, f, origin_path) in imported_fn_types {
            if self
                .program
                .items
                .iter()
                .any(|it| matches!(it, Item::Function(g) if g.name == bound))
            {
                continue;
            }
            self.register_transitive_type_deps(
                tree,
                fn_referenced_names(&f),
                &origin_path,
                &local_type_names,
            );
            let mut sig = f;
            sig.name = bound;
            self.env_add_function(&sig);
        }
        for (bound_name, item, origin_path) in imported_items {
            if local_type_names.contains(&bound_name) {
                // A real local definition shadows the import.
                continue;
            }
            match &item {
                Item::StructDef(s) => {
                    // Re-bind the struct under its locally-bound name so
                    // `infer_struct_literal`'s lookup succeeds. The
                    // canonical name is preserved in `type_origins` for
                    // visibility / canonicalization checks.
                    let mut local_def = s.clone();
                    local_def.name = bound_name;
                    self.env_add_struct(&local_def);
                    // Transitively register the types this struct's fields
                    // reference (resolved from its DEFINING module), so a
                    // consumer that uses an imported struct's field need not
                    // also import that field's type by name. Without this,
                    // `t.span` (where `SpannedTok.span: Span` is defined via
                    // another module) re-lowers `Span` in the consumer's
                    // namespace and resolves to the prelude `Span`.
                    self.register_transitive_type_deps(
                        tree,
                        struct_referenced_names(s),
                        &origin_path,
                        &local_type_names,
                    );
                }
                Item::EnumDef(e) => {
                    let mut local_def = e.clone();
                    local_def.name = bound_name;
                    self.env_add_enum(&local_def);
                    self.register_transitive_type_deps(
                        tree,
                        enum_referenced_names(e),
                        &origin_path,
                        &local_type_names,
                    );
                }
                Item::TraitDef(t) => {
                    let mut local_def = t.clone();
                    local_def.name = bound_name;
                    self.env_add_trait(&local_def);
                }
                Item::TraitAlias(t) => {
                    let mut local_def = t.clone();
                    local_def.name = bound_name;
                    self.env_add_trait_alias(&local_def);
                }
                Item::MarkerTrait(t) => {
                    let mut local_def = t.clone();
                    local_def.name = bound_name;
                    self.env_add_marker_trait(&local_def);
                }
                Item::TypeAlias(t) => {
                    let mut local_def = t.clone();
                    local_def.name = bound_name;
                    self.env_add_type_alias(&local_def);
                    self.register_transitive_type_deps(
                        tree,
                        type_alias_referenced_names(t),
                        &origin_path,
                        &local_type_names,
                    );
                }
                _ => {}
            }
        }
        // Register the imported types' impl blocks (collected above) so their
        // associated fns / methods dispatch. A local definition of the same
        // type shadows the import, so skip an imported impl whose target the
        // current module defines itself (the local impls already registered).
        for imp in imported_impls {
            if let TypeKind::Path(p) = &imp.target_type.kind {
                if let Some(target) = p.segments.last() {
                    if local_type_names.contains(target) {
                        continue;
                    }
                }
            }
            self.env_add_impl(&imp);
        }
    }

    /// Register, into the current module's env, the struct/enum types
    /// transitively referenced by an imported aggregate's field / variant-
    /// payload types — resolved from the aggregate's DEFINING module, not the
    /// importer's. Each referenced type is bound under the name it is referenced
    /// by, so the consumer's by-name lookups (`infer_field_access`, struct-
    /// literal checks) see the right type instead of falling through to a
    /// same-named prelude type. Worklist + visited set bound the walk over
    /// recursive / shared types; a name the current module defines itself is
    /// left untouched (local wins). Unresolved names (primitives, generic
    /// params) are silently skipped.
    fn register_transitive_type_deps(
        &mut self,
        tree: &crate::module::ProgramTree,
        seed_names: Vec<String>,
        seed_origin: &[String],
        local_type_names: &std::collections::HashSet<String>,
    ) {
        let mut visited: std::collections::HashSet<(Vec<String>, String)> =
            std::collections::HashSet::new();
        let mut work: std::collections::VecDeque<(Vec<String>, String)> = seed_names
            .into_iter()
            .map(|n| (seed_origin.to_vec(), n))
            .collect();
        while let Some((from_mod, tname)) = work.pop_front() {
            if local_type_names.contains(&tname) {
                continue; // a genuine local definition wins over the import
            }
            let Some((dep_path, dep_name)) =
                resolve_type_origin_in_module(tree, &from_mod, &tname, 0)
            else {
                continue; // primitive / generic param / unresolved — nothing to pull
            };
            if !visited.insert((dep_path.clone(), dep_name.clone())) {
                continue;
            }
            let Some(&dep_mid) = tree.graph.by_path.get::<[String]>(&dep_path) else {
                continue;
            };
            let dep_mod = tree.module(dep_mid);
            let found: Option<crate::ast::Item> = dep_mod.items.iter().find_map(|it| match it {
                Item::StructDef(s) if s.name == dep_name => Some(it.clone()),
                Item::EnumDef(e) if e.name == dep_name => Some(it.clone()),
                // A dependency can be a type ALIAS rather than an aggregate —
                // `Query.Insert { row: Row }` where `Row = Map[String, Value]`
                // lives in the same module. Without this the alias reached
                // planner.kara only as an opaque nominal, so iterating it
                // reported `tuple pattern used but type is 'Row'`
                // (B-2026-07-29-25).
                Item::TypeAlias(t) if t.name == dep_name => Some(it.clone()),
                _ => None,
            });
            let next: Vec<String> = match &found {
                Some(Item::StructDef(s)) => struct_referenced_names(s),
                Some(Item::EnumDef(e)) => enum_referenced_names(e),
                Some(Item::TypeAlias(t)) => type_alias_referenced_names(t),
                _ => Vec::new(),
            };
            match found {
                Some(Item::StructDef(mut s)) => {
                    s.name = tname;
                    self.env_add_struct(&s);
                }
                Some(Item::EnumDef(mut e)) => {
                    e.name = tname;
                    self.env_add_enum(&e);
                }
                Some(Item::TypeAlias(mut t)) => {
                    t.name = tname;
                    self.env_add_type_alias(&t);
                }
                _ => continue,
            }
            for n in next {
                work.push_back((dep_path.clone(), n));
            }
        }
    }

    /// Walk every item in `runtime/stdlib/*.kara` (baked into the
    /// binary via [`crate::prelude::STDLIB_PROGRAMS`]) and register it
    /// through the same `env_add_*` paths user items use.
    ///
    /// CR-202 incrementally migrated the prelude surface to baked
    /// source; this function is the single entry point that pulls
    /// every type, trait, and impl declaration out of stdlib source
    /// files into the typechecker's environment. See
    /// `runtime/stdlib/` for the authoritative declarations.
    fn register_baked_stdlib(&mut self) {
        // Collision-skip (the typecheck peer of codegen's
        // `user_redefines_stdlib_type`, #6/#34): when the USER program redefines
        // a struct/enum that an always-injected stdlib module exports — e.g. the
        // self-hosted compiler's `struct Parser` vs `std.cli`'s `Parser`, or its
        // `struct Span` vs `std.tracing`'s `Span` — the user's definition (and
        // its impls) must own the name, so `Parser.new(tokens)` resolves to the
        // user impl, not the prelude's `Parser.new(program: String)`.
        //
        // Scope of the skip: ONLY the items the redefinition actually shadows —
        // the stdlib `struct`/`enum` of the collided name, plus any impl block
        // whose target type is that name. Sibling items in the same module
        // (other types, their impls, free functions) stay always-injected.
        //
        // This is deliberately per-item, not per-module. The original #34 fix
        // dropped the WHOLE colliding module, which silently broke every program
        // that redefined one stdlib type while still using the module's OTHERS:
        // a `struct Response { ... }` (a common name) collided with
        // `http.kara`'s `Response` and took `Server` / `Request` / `impl Server`
        // down with it, so `Server.serve(...)` hard-errored `no associated
        // function 'serve' on type 'Server'` at typecheck (B-2026-06-30-11 — the
        // whole `tests/http_server.rs` serve/serve_tls/http2 suite). Dropping
        // only the collided type + its impls fixes #34 just as well (the user's
        // `struct Parser` + `impl Parser` become the sole `Parser` surface,
        // std.cli's `struct Parser` and `impl Parser` both gone) without
        // amputating the rest of the module. A kept sibling impl whose signature
        // names the redefined type now references the user's type through the
        // shared env — the same shadowing behavior a program gets today for any
        // stdlib type it redefines; only sites that actually call such a sibling
        // are affected, and those were already the user's to reconcile.
        //
        // Gated on `!self.compiling_stdlib`: when a baked stdlib module compiles
        // standalone (`lower_stdlib_source`), self.program IS that module, so its
        // own types match the injected copy — skipping would make it skip
        // itself and corrupt its lowering (the reverted first attempt broke the
        // `e2e_tracing_*` / `ordering` codegen). Stdlib self-compiles register
        // the full prelude, exactly as before.
        let user_types: std::collections::HashSet<&str> = if self.compiling_stdlib {
            std::collections::HashSet::new()
        } else {
            self.program
                .items
                .iter()
                .filter_map(|it| match it {
                    // A type an import spliced from a gated `std.*` module
                    // shadows a baked one as a user type does (`std.encoding`'s
                    // `DecodeError`; B-2026-10-15-17).
                    Item::StructDef(s)
                        if !s.stdlib_origin || crate::prelude::is_gated_module_type(&s.name) =>
                    {
                        Some(s.name.as_str())
                    }
                    Item::EnumDef(e)
                        if !e.stdlib_origin || crate::prelude::is_gated_module_type(&e.name) =>
                    {
                        Some(e.name.as_str())
                    }
                    // The v2 `std.net`'s `type TcpError = NetError` replaces
                    // the baked `enum TcpError` (B-2026-10-15-18).
                    Item::TypeAlias(a) => Some(a.name.as_str()),
                    _ => None,
                })
                .collect()
        };
        // Head type name of an impl block's target (`impl Response` → "Response",
        // `impl[T] Box[T]` → "Box"), so an impl on a redefined type is dropped
        // alongside the type. `None` for non-path targets (tuples, etc.), which
        // never collide with a user struct/enum name.
        fn impl_target_name(imp: &ImplBlock) -> Option<&str> {
            match &imp.target_type.kind {
                TypeKind::Path(path) => path.segments.last().map(|s| s.as_str()),
                _ => None,
            }
        }
        // Self-copy exclusion (B-2026-08-25-13): a baked module type-checked as
        // its own program must not also receive the INJECTED copy of itself, or
        // every one of its types is declared twice and its own method calls go
        // ambiguous against identical candidates. Only the verification pass
        // sets this; the lowering pass leaves it `None` and is unaffected.
        let self_module = self.stdlib_self_module.as_deref();
        // A library source (`crate::prelude::LIBRARY_SOURCES`) that re-states
        // a baked inherent impl's every method on the same target
        // (`impl Option[Ordering]`) replaces it, as a redefined type replaces
        // its baked copy above; both kept would be a conflicting impl.
        fn method_names(imp: &ImplBlock) -> impl Iterator<Item = &str> {
            imp.items.iter().filter_map(|it| match it {
                ImplItem::Method(f) => Some(f.name.as_str()),
                ImplItem::AssocType(_) => None,
            })
        }
        let restated: HashMap<String, HashSet<&str>> = if self.library_methods_from_source {
            let mut m: HashMap<_, HashSet<&str>> = HashMap::new();
            for it in &self.program.items {
                if let Item::ImplBlock(i) = it {
                    if i.trait_name.is_none() {
                        m.entry(crate::formatter::render_type_expr(&i.target_type))
                            .or_default()
                            .extend(method_names(i));
                    }
                }
            }
            for (target, names) in &self.pruned_library_methods {
                m.entry(target.clone())
                    .or_default()
                    .extend(names.iter().map(String::as_str));
            }
            m
        } else {
            HashMap::new()
        };
        // Borrowed from the static parse, not cloned: copying every baked
        // item cost about 17M instructions per check (B-2026-11-09-28).
        let baked: Vec<&'static Item> = crate::prelude::STDLIB_PROGRAMS
            .iter()
            .filter(|(name, _)| Some(*name) != self_module)
            .flat_map(|(_, p)| p.items.iter())
            .filter(|it| match it {
                Item::ImplBlock(i) if i.trait_name.is_none() && !restated.is_empty() => {
                    let target = crate::formatter::render_type_expr(&i.target_type);
                    !restated
                        .get(&target)
                        .is_some_and(|ms| method_names(i).all(|n| ms.contains(n)))
                }
                _ => true,
            })
            .filter(|it| {
                if user_types.is_empty() {
                    return true;
                }
                match it {
                    Item::StructDef(s) => !user_types.contains(s.name.as_str()),
                    Item::EnumDef(e) => !user_types.contains(e.name.as_str()),
                    Item::ImplBlock(i) => {
                        impl_target_name(i).is_none_or(|n| !user_types.contains(n))
                    }
                    _ => true,
                }
            })
            .collect();
        for &item in &baked {
            match item {
                Item::Function(f) => self.env_add_function(f),
                Item::StructDef(s) => self.env_add_struct(s),
                Item::EnumDef(e) => self.env_add_enum(e),
                Item::TraitDef(t) => self.env_add_trait(t),
                // A library marker (`Pod`, `ScopeLocal`) is a marker in a
                // program's impl too: its body must be empty
                // (B-2026-11-20-117).
                Item::MarkerTrait(t) => self.env_add_marker_trait(t),
                Item::ImplBlock(i) => {
                    let n = self.env.impls.len();
                    self.registering_baked = true;
                    self.env_add_impl(i);
                    self.registering_baked = false;
                    self.baked_impls.extend(n..self.env.impls.len());
                }
                // Baked `distinct type`s (e.g. `Symbol`, `ExitCode`) register
                // their derived-trait set + base type the same way user
                // distinct types do, so downstream phases see e.g. `Symbol`'s
                // `#[derive(Copy, Eq, Hash)]`. Without this, ownership's
                // `is_copy_type` (`tc.distinct_type_traits`) never sees a
                // baked Copy derive and a `Symbol` passed by value moves
                // instead of copies. (`ExitCode` carries no derives, so its
                // entry is an empty set — harmless; its `SUCCESS`/`FAILURE`
                // intercepts and `coerce_to_distinct_base` path are unchanged.)
                Item::DistinctType(d) => self.env_add_distinct_type(d),
                Item::UnionDef(_)
                | Item::TraitAlias(_)
                | Item::ConstDecl(_)
                | Item::TypeAlias(_)
                | Item::ExternFunction(_)
                | Item::ExternBlock(_)
                | Item::EffectResource(_)
                | Item::EffectGroup(_)
                | Item::EffectVerbDecl(_)
                | Item::Import(_)
                | Item::LayoutDef(_)
                | Item::AliasDecl(_)
                | Item::IndependentDecl(_)
                | Item::ModuleBinding(_)
                | Item::TestCase(_) => {
                    // Not yet exercised by baked stdlib source — broaden
                    // the match if a future stdlib file uses one of these
                    // item kinds.
                }
            }
        }
    }

    /// Register the residual compiler-internal entries that have no
    /// syntactic representation in baked source. CR-202 slice 6.5
    /// scrubbed this function down from the original
    /// `register_builtin_types` once the migratable surface had moved
    /// to `runtime/stdlib/*.kara`. What remains is:
    ///
    /// - `impl_assoc_types` mappings keyed `(type, assoc_name) -> Type`
    ///   that thread collection types to their iterator element type.
    ///   `Map[K, V]` yields `(K, V)`, the rest yield `T`.
    /// - The `Iterator` and `Array` parametric pseudo-structs in
    ///   `env.structs`. `Iterator` is a trait per design.md but is
    ///   also treated as a parametric pseudo-type at this layer so
    ///   `for x in v.iter()` resolves through the same
    ///   `impl_assoc_types` path as concrete collections. `Array[T]`
    ///   is a built-in primitive (lowered specially in
    ///   `lower_path_type`); a separate primitive-vs-struct design CR
    ///   would migrate it to baked source.
    /// - The `Range*` family of typechecker-internal iteration types.
    ///   Constructed from `a..b` syntax; never user-referenced as
    ///   `Range[T]`, so a baked struct adds no value.
    /// - Module-path free-function aliases (`env.args`, `env.var`,
    ///   `process.exit`). These cannot be expressed as `impl Env { fn args() }`
    ///   blocks because the lowercase identifier (`env`) doesn't name a
    ///   type; they're a syntactically distinct surface that aliases the
    ///   capitalized `Env.args` / `Env.var` (which now live in baked source).
    ///   The full ambient effect-resource surface — Stdin, Stdout, Stderr,
    ///   FileSystem, Env, Clock, RandomSource — has migrated to
    ///   `runtime/stdlib/io.kara` via the companion-struct pattern; the
    ///   `EffectResource` symbol kind and the baked struct coexist because
    ///   baked source bypasses the resolver, so each resource stays a
    ///   `SymbolKind::EffectResource` for `with_provider[R]` purposes while
    ///   `env.structs` / `env.impls` carries the type+method shape for
    ///   `infer_path_type` lookups.
    /// - The primitive operator impl table via [`Self::register_stdlib_impls`]
    ///   (`impl Add for i32`, `impl Eq for u8`, the numeric widening
    ///   `From` impls, …). Documented as permanently programmatic — a
    ///   compiler-internal dispatch table, not user-readable type
    ///   declarations.
    fn register_compiler_intrinsic_env(&mut self) {
        let t = || Type::TypeParam("T".to_string());
        let k = || Type::TypeParam("K".to_string());
        let v = || Type::TypeParam("V".to_string());

        // Iterator / Array parametric pseudo-structs (see fn doc).
        // The Iterator pseudo-struct carries the `#[must_use]` message
        // slice 2 of the `#[must_use]` mandate would have written into
        // baked source if `Iterator` had a syntactic struct declaration
        // there. Per slice 2's design, the annotation lands here in
        // `register_compiler_intrinsic_env` alongside the slice 4
        // `StructInfo.must_use_message` field that consumes it. Every
        // iterator-adapter return type from `src/typechecker/stdlib_iter.rs`
        // (`map`, `filter`, `take`, `skip`, `chain`, `zip`, `enumerate`,
        // `rev`, `flatten`, `flat_map`, `inspect`, `cycle`, `step_by`,
        // `Vec.iter()`, …) collapses to `Type::Named { name: "Iterator", … }`,
        // so this single annotation propagates the discard-site warning
        // across the whole adapter surface.
        let iterator_must_use_msg = "discarding the iterator drops every \
             adapter without running it — chain a terminal method or \
             bind the result"
            .to_string();
        for name in &["Array", "Iterator"] {
            let must_use_message = if *name == "Iterator" {
                Some(iterator_must_use_msg.clone())
            } else {
                None
            };
            self.env
                .structs
                .entry(name.to_string())
                .or_insert_with(|| StructInfo {
                    generic_params: vec!["T".to_string()],
                    fields: vec![],
                    field_attrs: std::collections::HashMap::new(),
                    mut_fields: HashSet::new(),
                    derived_traits: HashSet::new(),
                    no_rc: false,
                    is_shared: false,
                    is_par: false,
                    must_use_message,
                    is_non_exhaustive: false,
                    defining_stdlib_origin: true,
                });
            self.env.impl_assoc_types.insert(
                (name.to_string(), "Item".to_string()),
                ImplAssocTypeEntry {
                    ty: t(),
                    gat_params: vec![],
                    param_bound_traits: Vec::new(),
                    where_clause: None,
                },
            );
        }

        // Comptime reflection record types (substrate 2). `Type.fields()`
        // returns `Vec[Field]` and `Type.variants()` returns `Vec[Variant]`;
        // these intrinsic records expose the reflected metadata as ordinary
        // values so plain field-access inference resolves `f.name` / `f.ty` /
        // `v.field_count` with no special-casing. `Field.ty` is the `Type`
        // pseudotype itself, so `field.ty.name()` chains. Spec: deferred.md
        // § Comptime — Reflection API.
        let type_pseudo = || Type::Named {
            name: "Type".to_string(),
            args: vec![],
        };
        self.env
            .structs
            .entry("Field".to_string())
            .or_insert_with(|| StructInfo {
                generic_params: vec![],
                fields: vec![
                    ("name".to_string(), Type::Str, true),
                    ("ty".to_string(), type_pseudo(), true),
                    ("is_pub".to_string(), Type::Bool, true),
                    (
                        "attrs".to_string(),
                        Type::Named {
                            name: "Vec".to_string(),
                            args: vec![Type::Str],
                        },
                        true,
                    ),
                ],
                field_attrs: std::collections::HashMap::new(),
                mut_fields: HashSet::new(),
                derived_traits: HashSet::new(),
                no_rc: false,
                is_shared: false,
                is_par: false,
                must_use_message: None,
                is_non_exhaustive: false,
                defining_stdlib_origin: true,
            });
        self.env
            .structs
            .entry("Variant".to_string())
            .or_insert_with(|| StructInfo {
                generic_params: vec![],
                fields: vec![
                    ("name".to_string(), Type::Str, true),
                    ("field_count".to_string(), Type::Int(IntSize::I64), true),
                    ("payload".to_string(), Type::Str, true),
                    ("payload_ty".to_string(), type_pseudo(), true),
                    (
                        "field_names".to_string(),
                        Type::Named {
                            name: "Vec".to_string(),
                            args: vec![Type::Str],
                        },
                        true,
                    ),
                    (
                        "field_types".to_string(),
                        Type::Named {
                            name: "Vec".to_string(),
                            args: vec![Type::Str],
                        },
                        true,
                    ),
                    (
                        "attrs".to_string(),
                        Type::Named {
                            name: "Vec".to_string(),
                            args: vec![Type::Str],
                        },
                        true,
                    ),
                ],
                field_attrs: std::collections::HashMap::new(),
                mut_fields: HashSet::new(),
                derived_traits: HashSet::new(),
                no_rc: false,
                is_shared: false,
                is_par: false,
                must_use_message: None,
                is_non_exhaustive: false,
                defining_stdlib_origin: true,
            });

        // Iterator-element-type (`Item`) mappings for baked collection
        // types. The structs themselves are baked; the assoc-type
        // mapping has no syntactic representation in baked source.
        for name in &["Vec", "VecDeque", "SortedSet", "Set", "Peekable", "Slice"] {
            // On the MIR pipeline `Peekable` is the library's Kāra struct,
            // whose impl names its `Item`.
            if *name == "Peekable" && self.library_methods_from_source {
                continue;
            }
            self.env.impl_assoc_types.insert(
                (name.to_string(), "Item".to_string()),
                ImplAssocTypeEntry {
                    ty: t(),
                    gat_params: vec![],
                    param_bound_traits: Vec::new(),
                    where_clause: None,
                },
            );
        }
        self.env.impl_assoc_types.insert(
            ("Map".to_string(), "Item".to_string()),
            ImplAssocTypeEntry {
                ty: Type::Tuple(vec![k(), v()]),
                gat_params: vec![],
                param_bound_traits: Vec::new(),
                where_clause: None,
            },
        );
        // SortedMap yields `(K, V)` tuples in ascending key order, same Item
        // shape as Map.
        self.env.impl_assoc_types.insert(
            ("SortedMap".to_string(), "Item".to_string()),
            ImplAssocTypeEntry {
                ty: Type::Tuple(vec![k(), v()]),
                gat_params: vec![],
                param_bound_traits: Vec::new(),
                where_clause: None,
            },
        );

        // `LinesIter` (phase-8 `BufReader.lines()` slice) — its element type
        // is concretely `Result[String, IoError]`, so the `Item` binding
        // carries no `TypeParam` (and `LinesIter` is non-generic at v1). The
        // baked `struct LinesIter` declaration (bufreader.kara) has no
        // syntactic `Item` mapping; it lives here like the other built-in
        // collection element types. Drives `element_type_of` so
        // `for line in br.lines()` binds `line: Result[String, IoError]`.
        self.env.impl_assoc_types.insert(
            ("LinesIter".to_string(), "Item".to_string()),
            ImplAssocTypeEntry {
                ty: Type::Named {
                    name: "Result".to_string(),
                    args: vec![
                        Type::Str,
                        Type::Named {
                            name: "IoError".to_string(),
                            args: vec![],
                        },
                    ],
                },
                gat_params: vec![],
                param_bound_traits: Vec::new(),
                where_clause: None,
            },
        );

        // `StdinLines` (phase-8 `Stdin.lines()` slice) — the stdin sibling of
        // `LinesIter`, same `Result[String, IoError]` Item so
        // `for line in stdin.lines()` binds `line: Result[String, IoError]`. A
        // distinct type (not `LinesIter`) because the interpreter's `LinesIter`
        // value is welded to a `std::fs::File` reader; stdin is ambient.
        self.env.impl_assoc_types.insert(
            ("StdinLines".to_string(), "Item".to_string()),
            ImplAssocTypeEntry {
                ty: Type::Named {
                    name: "Result".to_string(),
                    args: vec![
                        Type::Str,
                        Type::Named {
                            name: "IoError".to_string(),
                            args: vec![],
                        },
                    ],
                },
                gat_params: vec![],
                param_bound_traits: Vec::new(),
                where_clause: None,
            },
        );

        // Range family — typechecker-internal types constructed from
        // `a..b` syntax. Both struct shape and assoc-type mapping
        // registered here.
        for name in &[
            "Range",
            "RangeInclusive",
            "RangeFrom",
            "RangeTo",
            "RangeToInclusive",
        ] {
            // On the MIR pipeline `Range`, `RangeInclusive` and `RangeFrom`
            // are the library's Kāra structs, whose impls name their `Item`.
            if matches!(
                *name,
                "Range" | "RangeInclusive" | "RangeFrom" | "RangeTo" | "RangeToInclusive"
            ) && self.library_methods_from_source
            {
                continue;
            }
            self.env
                .structs
                .entry(name.to_string())
                .or_insert_with(|| StructInfo {
                    generic_params: vec!["T".to_string()],
                    fields: vec![],
                    field_attrs: std::collections::HashMap::new(),
                    mut_fields: HashSet::new(),
                    derived_traits: HashSet::new(),
                    no_rc: false,
                    is_shared: false,
                    is_par: false,
                    must_use_message: None,
                    is_non_exhaustive: false,
                    defining_stdlib_origin: true,
                });
            self.env.impl_assoc_types.insert(
                (name.to_string(), "Item".to_string()),
                ImplAssocTypeEntry {
                    ty: t(),
                    gat_params: vec![],
                    param_bound_traits: Vec::new(),
                    where_clause: None,
                },
            );
        }

        // ── Standard I/O function signatures ───────────────────────────────────
        //
        // The capitalized I/O resource methods (`Stdin.read_line`,
        // `Stdout.println`, `FileSystem.write`, `Env.args`, …) live in baked
        // stdlib source (`runtime/stdlib/io.kara`) as
        // `impl <Resource> { #[compiler_builtin] fn ... }` blocks. The
        // signatures flow through `register_baked_stdlib` → `env_add_impl` →
        // `env.impls`, found by `resolve_path_type`'s impl lookup
        // (`infer_path_type` line ~7227) before the
        // `env.functions.get("Resource.method")` fallback.
        //
        // The lowercase module-path forms `env.args()` / `env.var(name)` stay
        // here — they're aliases that share dispatch with the capitalized
        // form (interpreter routes `env` → `Env` via the alias map at
        // `eval_method_call`) but the lowercase surface has no syntactic
        // representation as an `impl Env { fn args() }` block.

        let vec_string = Type::Named {
            name: "Vec".to_string(),
            args: vec![Type::Str],
        };
        let args_sig = FunctionSig {
            generic_params: vec![],
            param_names: vec![],
            params: vec![],
            return_type: vec_string,
            where_clause: None,
        };
        self.env.functions.insert("env.args".to_string(), args_sig);

        let result_str_var = Type::Named {
            name: "Result".to_string(),
            args: vec![
                Type::Str,
                Type::Named {
                    name: "VarError".to_string(),
                    args: vec![],
                },
            ],
        };
        let var_sig = FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("name".to_string())],
            params: vec![Type::Str],
            return_type: result_str_var,
            where_clause: None,
        };
        self.env.functions.insert("env.var".to_string(), var_sig);

        // `env.set(name, value)` — lowercase alias for `Env.set`. The
        // capitalized form lives in baked stdlib (`runtime/stdlib/io.kara`)
        // alongside `Env.var` / `Env.args`; this lowercase entry mirrors the
        // `env.var` registration above. Carries `writes(Env)` (seeded in
        // `effectchecker::check`) so callers must declare it.
        let str_view = || Type::Named {
            name: "StringSlice".to_string(),
            args: vec![],
        };
        let set_sig = FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("name".to_string()), Some("value".to_string())],
            // `Str` (time-random-env.md § Environment): a `String` passes
            // as one, and a `Str` caller is not turned away.
            params: vec![str_view(), str_view()],
            return_type: Type::Unit,
            where_clause: None,
        };
        self.env.functions.insert("env.set".to_string(), set_sig);

        // NOTE: the remaining lowercase ambient methods (`clock.now()`,
        // `rand.next_u64()`, `stdin.read_line()`, `stdout.println(s)`,
        // `fs.write(p, c)`, …) need no `env.functions` entries here. They
        // resolve through the lowercase→capitalized alias map in
        // `expr_method_call.rs`, which finds the signature in the capitalized
        // resource's baked `impl` (`env.impls`, from `runtime/stdlib/io.kara`)
        // — that baked sig carries the exact return type. The hand-written
        // `env.args` / `env.var` / `env.set` entries above predate the baked
        // I/O impls and are retained only for the `env.*` path; the newer
        // resources are baked-impl-only.

        // `String.from_utf8(bytes: Slice[u8]) -> Result[String, Utf8Error]` —
        // UTF-8-validating String constructor. Path-keyed sibling of
        // `env.var` above. The peer `Utf8Error` enum is declared in
        // `runtime/stdlib/utf8_error.kara` (prelude); the interpreter
        // dispatch lives at `eval_call.rs` parallel to `Url.decode` /
        // `Base64.decode`.
        //
        // B-2026-08-14-20 — the parameter is a `Slice[u8]`, not the
        // `Vec[u8]` it was signed over originally, and the widening is what
        // makes `String.from_utf8(s.bytes())` — the round trip out of a
        // String and back — expressible at all: `String.bytes()` hands back
        // a `Slice[u8]`, and nothing bridged the two, so every caller
        // starting from an existing String's bytes had to materialize a
        // second `Vec` through a hand-rolled push loop first.
        //
        // A `Vec[u8]` argument still passes: `Slice[T]` accepts an owned
        // `Vec[T]` / `Array[T, N]` (and their `ref` borrows) at a call
        // boundary — the general coercion in `types_compatible`. So this is
        // a pure WIDENING of what typechecks, with no existing call site
        // rejected.
        //
        // It does NOT change the ownership story, which is worth stating
        // because the type reads like it should: the ownership pass maps an
        // immutable `Slice[T]` formal to `OwnershipMode::Own`
        // (`param_modes_from_signature`), so a `Vec[u8]` argument is still
        // reported moved on reuse — exactly as it is for a user
        // `fn take(xs: Slice[u8])`. That the runtime never consumes the
        // bytes (`karac_runtime_cstr_to_string` COPIES them into a fresh
        // String, and codegen leaves the caller's buffer its own scope-exit
        // drop) is a property of every slice formal, not of this one, and
        // tracked separately.
        let bytes_slice = Type::Slice {
            element: Box::new(Type::UInt(UIntSize::U8)),
            mutable: false,
        };
        let result_str_utf8 = Type::Named {
            name: "Result".to_string(),
            args: vec![
                Type::Str,
                Type::Named {
                    name: "Utf8Error".to_string(),
                    args: vec![],
                },
            ],
        };
        let from_utf8_sig = FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("bytes".to_string())],
            params: vec![bytes_slice],
            return_type: result_str_utf8,
            where_clause: None,
        };
        self.env
            .functions
            .insert("String.from_utf8".to_string(), from_utf8_sig);
        // `String.from_utf8_lossy(bytes: Slice[u8]) -> String` (strings.md,
        // B-2026-11-11-24): Rust's, each invalid sequence replaced with
        // U+FFFD, so bytes off a socket or a file decode without a
        // `Result` to unwrap. Borrows its argument like `from_utf8`.
        self.env.functions.insert(
            "String.from_utf8_lossy".to_string(),
            FunctionSig {
                generic_params: vec![],
                param_names: vec![Some("bytes".to_string())],
                params: vec![Type::Slice {
                    element: Box::new(Type::UInt(UIntSize::U8)),
                    mutable: false,
                }],
                return_type: Type::Str,
                where_clause: None,
            },
        );
        // `CString.from_bytes(bytes: Slice[u8]) -> Result[CString, NulError]`
        // (strings.md, C strings): `to_cstring` over bytes that need not be
        // UTF-8, refused at an interior NUL (B-2026-11-06-32).
        self.env.functions.insert(
            "CString.from_bytes".to_string(),
            FunctionSig {
                generic_params: vec![],
                param_names: vec![Some("bytes".to_string())],
                params: vec![Type::Slice {
                    element: Box::new(Type::UInt(UIntSize::U8)),
                    mutable: false,
                }],
                return_type: Type::Named {
                    name: "Result".to_string(),
                    args: vec![
                        Type::Named {
                            name: "CString".to_string(),
                            args: vec![],
                        },
                        Type::Named {
                            name: "NulError".to_string(),
                            args: vec![],
                        },
                    ],
                },
                where_clause: None,
            },
        );

        // Register process.exit in the function table
        self.env.functions.insert(
            "process.exit".to_string(),
            FunctionSig {
                generic_params: vec![],
                param_names: vec![Some("code".to_string())],
                params: vec![Type::Int(IntSize::I32)],
                return_type: Type::Never,
                where_clause: None,
            },
        );

        // `process.id()`: the operating system's id for this process, an
        // `i64` as `Child.id` is. No effect: it is fixed for the process
        // (time-random-env.md § process.id).
        self.env.functions.insert(
            "process.id".to_string(),
            FunctionSig {
                generic_params: vec![],
                param_names: vec![],
                params: vec![],
                return_type: Type::Int(IntSize::I64),
                where_clause: None,
            },
        );

        // ── ptr namespace — strict-provenance pointer APIs ──────────────────
        // Spec: `design.md § Pointer Provenance` (v60 item 20). Seven
        // module-path functions registered programmatically because Kāra
        // function identifiers cannot syntactically contain `.` —
        // sibling pattern to `env.var` / `process.exit` above.
        //
        // The pair `addr` / `with_addr` operate without escaping the
        // pointer's provenance metadata; `expose` / `from_exposed`
        // explicitly escape it (the codegen lowering in slice 3 will
        // diverge here — `expose` invalidates noalias, `addr` does not).
        // `from_exposed` / `from_exposed_mut` carry an unsafe precondition
        // ("the returned pointer must point at a live object of the right
        // type"); slice 2 enforces this through the existing
        // unsafe_op_in_unsafe_fn lint (see `unsafe_lint.rs`).
        let type_param_t = || Type::TypeParam("T".to_string());
        let const_ptr_t = || Type::Pointer {
            is_mut: false,
            inner: Box::new(type_param_t()),
        };
        let mut_ptr_t = || Type::Pointer {
            is_mut: true,
            inner: Box::new(type_param_t()),
        };
        let usize_ty = || Type::UInt(UIntSize::Usize);

        // ptr.addr[T](p: *const T) -> usize
        self.env.functions.insert(
            "ptr.addr".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("p".to_string())],
                params: vec![const_ptr_t()],
                return_type: usize_ty(),
                where_clause: None,
            },
        );
        // ptr.with_addr[T](p: *const T, addr: usize) -> *const T
        self.env.functions.insert(
            "ptr.with_addr".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("p".to_string()), Some("addr".to_string())],
                params: vec![const_ptr_t(), usize_ty()],
                return_type: const_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.with_addr_mut[T](p: *mut T, addr: usize) -> *mut T
        self.env.functions.insert(
            "ptr.with_addr_mut".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("p".to_string()), Some("addr".to_string())],
                params: vec![mut_ptr_t(), usize_ty()],
                return_type: mut_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.expose[T](p: *const T) -> usize
        self.env.functions.insert(
            "ptr.expose".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("p".to_string())],
                params: vec![const_ptr_t()],
                return_type: usize_ty(),
                where_clause: None,
            },
        );
        // ptr.expose_mut[T](p: *mut T) -> usize
        self.env.functions.insert(
            "ptr.expose_mut".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("p".to_string())],
                params: vec![mut_ptr_t()],
                return_type: usize_ty(),
                where_clause: None,
            },
        );
        // ptr.from_exposed[T](addr: usize) -> *const T   (unsafe)
        self.env.functions.insert(
            "ptr.from_exposed".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("addr".to_string())],
                params: vec![usize_ty()],
                return_type: const_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.from_exposed_mut[T](addr: usize) -> *mut T   (unsafe)
        self.env.functions.insert(
            "ptr.from_exposed_mut".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("addr".to_string())],
                params: vec![usize_ty()],
                return_type: mut_ptr_t(),
                where_clause: None,
            },
        );

        // ── ptr.container_of / ptr.container_of_mut ─────────────────────
        // Intrusive-DS pointer recovery: given a `*const F` (or `*mut F`)
        // that points at a known field of an enclosing `T`, recover a
        // `*const T` (or `*mut T`) by subtracting the field's offset
        // from the field pointer's address. Spec: `design.md § Field
        // Offsets` (v60 item 25). The full spec API takes a field-path
        // syntax for the offset argument — the parser-sugar form
        // (`ptr.container_of[T, F](field_ptr, inner.y)`) requires method-
        // call turbofish parsing and lands as a follow-up; today the
        // offset is supplied as a plain usize, typically via
        // `offset_of[T](inner.y)`.
        //
        // Type params: `T` (enclosing, returned) and `F` (field type,
        // inferred from the pointer arg). The field-ptr ↔ named-field
        // type match is an *unsafe contract* the caller must uphold —
        // there's no type-level verification without the field-path
        // sugar.
        let type_param_f = || Type::TypeParam("F".to_string());
        let const_ptr_f = || Type::Pointer {
            is_mut: false,
            inner: Box::new(type_param_f()),
        };
        let mut_ptr_f = || Type::Pointer {
            is_mut: true,
            inner: Box::new(type_param_f()),
        };
        // ptr.container_of[T, F](field_ptr: *const F, offset: usize) -> *const T   (unsafe)
        self.env.functions.insert(
            "ptr.container_of".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string(), "F".to_string()],
                param_names: vec![Some("field_ptr".to_string()), Some("offset".to_string())],
                params: vec![const_ptr_f(), usize_ty()],
                return_type: const_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.container_of_mut[T, F](field_ptr: *mut F, offset: usize) -> *mut T   (unsafe)
        self.env.functions.insert(
            "ptr.container_of_mut".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string(), "F".to_string()],
                param_names: vec![Some("field_ptr".to_string()), Some("offset".to_string())],
                params: vec![mut_ptr_f(), usize_ty()],
                return_type: mut_ptr_t(),
                where_clause: None,
            },
        );

        // ── Null / dangling / is_null pointer primitives ─────────────────
        // Spec: design.md § Raw Pointer Construction (v60 item 19).
        // `null[T]()` / `null_mut[T]()` produce the all-zeroes pointer;
        // `dangling[T]()` / `dangling_mut[T]()` produce a non-null
        // pointer aligned to T's alignment that is *not* dereferenceable
        // (analogous to Rust's `ptr::dangling`). `is_null[T](p)` returns
        // `true` exactly when `p` was produced by `null` / `null_mut`
        // (provenance-aware compare against the all-zeroes pointer).
        // Construction is safe — only deref / arithmetic on these
        // pointers requires `unsafe { }`.
        // ptr.null[T]() -> *const T
        self.env.functions.insert(
            "ptr.null".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![],
                params: vec![],
                return_type: const_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.null_mut[T]() -> *mut T
        self.env.functions.insert(
            "ptr.null_mut".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![],
                params: vec![],
                return_type: mut_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.dangling[T]() -> *const T
        self.env.functions.insert(
            "ptr.dangling".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![],
                params: vec![],
                return_type: const_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.dangling_mut[T]() -> *mut T
        self.env.functions.insert(
            "ptr.dangling_mut".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![],
                params: vec![],
                return_type: mut_ptr_t(),
                where_clause: None,
            },
        );
        // ptr.is_null[T](p: *const T) -> bool
        self.env.functions.insert(
            "ptr.is_null".to_string(),
            FunctionSig {
                generic_params: vec!["T".to_string()],
                param_names: vec![Some("p".to_string())],
                params: vec![const_ptr_t()],
                return_type: Type::Bool,
                where_clause: None,
            },
        );

        // ── Stats namespace ──────────────────────────────────────────────────
        // CR-202 slice 6.3: every Stats method now lives in baked source as
        // `impl Stats { #[compiler_builtin] fn ... }`. See
        // `runtime/stdlib/stats.kara`.

        // ── Regex namespace ──────────────────────────────────────────────────
        // CR-202 slice 6.3: every Regex method now lives in baked source as
        // `impl Regex { #[compiler_builtin] fn ... }`. See
        // `runtime/stdlib/regex.kara`. Instance-method calls
        // (`r.is_match(s)`, …) still route through `infer_regex_method` /
        // `eval_regex_method`; only the path-call form `Regex.compile(...)`
        // and the env.functions surface migrated.

        // ── std.http namespace ───────────────────────────────────────────────
        // CR-202 slice 6.3: every Client / Response / HttpError method now
        // lives in baked source as `impl <Type> { #[compiler_builtin] fn ... }`.
        // See `runtime/stdlib/http.kara`. Instance-method calls still route
        // through `infer_http_*_method` / `eval_http_*_method`; only
        // `Client.new()` (associated) and the env.functions surface migrated.

        // ── std.encoding namespace (Base64 / Hex / Url) ──────────────────────
        // CR-202 slice 6.3: every Base64 / Hex / Url method now lives in
        // baked source as `impl <Type> { #[compiler_builtin] fn ... }`.
        // See `runtime/stdlib/encoding.kara`. Interpreter dispatches each
        // call by matching on the path string in `eval_encoding_fn`.

        // `register_stdlib_traits` retired — every trait it registered
        // moved to baked source under `runtime/stdlib/*.kara` across
        // CR-202 slices 5a–5l, 6.2a–6.2e. The only remaining hardcoded
        // trait registration is the `Iterator` / `IntoIterator` pseudo-
        // struct + assoc-type pair below (slice 6.2d migrated the trait
        // shape; the pseudo-struct stays in code).
        self.register_stdlib_impls();
    }

    /// Register stdlib trait impls for primitives, String, and F32/F64 wrappers.
    /// Operator dispatch in Step 6 keys off these. Generic-target impls
    /// (Vec/Option/Result Eq/Ord) are deferred — they need bound checking
    /// against type arguments, which the impl table doesn't model yet.
    fn register_stdlib_impls(&mut self) {
        // Method-signature builders. All operator methods are homogeneous in v1
        // (`fn op(self, rhs: Self) -> Self`). Eq/Ord return bool / Ordering.
        let binop = |ty: &Type| FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("self".into()), Some("rhs".into())],
            params: vec![ty.clone(), ty.clone()],
            return_type: ty.clone(),
            where_clause: None,
        };
        let unop = |ty: &Type| FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("self".into())],
            params: vec![ty.clone()],
            return_type: ty.clone(),
            where_clause: None,
        };
        let eq_sig = |ty: &Type| FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("self".into()), Some("other".into())],
            params: vec![ty.clone(), ty.clone()],
            return_type: Type::Bool,
            where_clause: None,
        };
        let ord_sig = |ty: &Type| FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("self".into()), Some("other".into())],
            params: vec![ty.clone(), ty.clone()],
            return_type: Type::Named {
                name: "Ordering".into(),
                args: vec![],
            },
            where_clause: None,
        };

        // B-2026-08-30-41 — `partial_cmp`'s signature: an `Option[Ordering]`,
        // the total-order answer plus the "incomparable" case bare floats need
        // for NaN.
        let partial_ord_sig = |ty: &Type| FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("self".into()), Some("other".into())],
            params: vec![ty.clone(), ty.clone()],
            return_type: Type::Named {
                name: "Option".into(),
                args: vec![Type::Named {
                    name: "Ordering".into(),
                    args: vec![],
                }],
            },
            where_clause: None,
        };

        // Every width, 128 bits included: a `u128` calls `cmp` and meets an
        // `Ord` or `Add` bound as an `i64` does (B-2026-10-19-71).
        let signed_ints: &[(&str, Type)] = &[
            ("i8", Type::Int(IntSize::I8)),
            ("i16", Type::Int(IntSize::I16)),
            ("i32", Type::Int(IntSize::I32)),
            ("i64", Type::Int(IntSize::I64)),
            ("i128", Type::Int(IntSize::I128)),
            ("isize", Type::Int(IntSize::Isize)),
        ];
        let unsigned_ints: &[(&str, Type)] = &[
            ("u8", Type::UInt(UIntSize::U8)),
            ("u16", Type::UInt(UIntSize::U16)),
            ("u32", Type::UInt(UIntSize::U32)),
            ("u64", Type::UInt(UIntSize::U64)),
            ("u128", Type::UInt(UIntSize::U128)),
            ("usize", Type::UInt(UIntSize::Usize)),
        ];
        let floats: &[(&str, Type)] = &[
            ("f16", Type::Float(FloatSize::F16)),
            ("bf16", Type::Float(FloatSize::BF16)),
            ("f32", Type::Float(FloatSize::F32)),
            ("f64", Type::Float(FloatSize::F64)),
        ];
        let f_wrappers: &[(&str, Type)] = &[
            (
                "F32",
                Type::Named {
                    name: "F32".into(),
                    args: vec![],
                },
            ),
            (
                "F64",
                Type::Named {
                    name: "F64".into(),
                    args: vec![],
                },
            ),
            (
                "F16",
                Type::Named {
                    name: "F16".into(),
                    args: vec![],
                },
            ),
            (
                "Bf16",
                Type::Named {
                    name: "Bf16".into(),
                    args: vec![],
                },
            ),
        ];

        let all_ints: Vec<(&str, Type)> = signed_ints
            .iter()
            .chain(unsigned_ints.iter())
            .cloned()
            .collect();
        let all_numeric: Vec<(&str, Type)> =
            all_ints.iter().chain(floats.iter()).cloned().collect();
        let signed_numeric: Vec<(&str, Type)> =
            signed_ints.iter().chain(floats.iter()).cloned().collect();

        // Arithmetic on all numeric primitives (binary).
        for (target, ty) in &all_numeric {
            for (trait_name, method) in [
                ("Add", "add"),
                ("Sub", "sub"),
                ("Mul", "mul"),
                ("Div", "div"),
                ("Rem", "rem"),
            ] {
                self.register_builtin_impl(trait_name, target, vec![(method, binop(ty))]);
            }
        }
        // Neg on signed integers and floats only.
        for (target, ty) in &signed_numeric {
            self.register_builtin_impl("Neg", target, vec![("neg", unop(ty))]);
        }
        // Bitwise BitAnd/BitOr/BitXor on integers + bool.
        for (target, ty) in all_ints
            .iter()
            .chain(std::iter::once(&("bool", Type::Bool)))
        {
            for (trait_name, method) in [
                ("BitAnd", "bitand"),
                ("BitOr", "bitor"),
                ("BitXor", "bitxor"),
            ] {
                self.register_builtin_impl(trait_name, target, vec![(method, binop(ty))]);
            }
        }
        // Shifts on integers only (rhs = Self per v1 homogeneity rule).
        for (target, ty) in &all_ints {
            for (trait_name, method) in [("Shl", "shl"), ("Shr", "shr")] {
                self.register_builtin_impl(trait_name, target, vec![(method, binop(ty))]);
            }
        }
        // Not on integers + bool.
        for (target, ty) in all_ints
            .iter()
            .chain(std::iter::once(&("bool", Type::Bool)))
        {
            self.register_builtin_impl("Not", target, vec![("not", unop(ty))]);
        }
        // B-2026-08-27-14 — a wrapper name the USER has redeclared gets no
        // builtin impls.
        //
        // These are seeded by NAME, and `F32`/`F64`/`F16`/`Bf16` are ordinary
        // struct names a user may take: design.md § Module System says prelude
        // names are not reserved. Seeded unconditionally, a user
        // `struct F64 { x: i64, tag: i64 }` with NO derives answered
        // `has_impl("Eq", "F64")` and compiled `a == b`, while an identical
        // `struct Other` was correctly refused — and the Map-key diagnostic
        // reported the borrowed impl back AS THE USER'S ("you have written
        // `impl Eq for F64`"), sending them to look for source that does not
        // exist.
        //
        // Skipping at the SEEDING, rather than filtering at lookup, is what
        // makes the fix reach every consumer: `env.impls` feeds `has_impl`
        // (the typecheck gate), `trait_impls` (the operator-lowering gate in
        // `rewrite_binary`), `trait_impl_methods`, and method resolution. A
        // lookup-time filter fixed the first and left `rewrite_binary` still
        // rewriting `a == b` into a `T.eq(a, b)` nothing implements — measured,
        // and it reaches codegen's unknown-callee tail as a const `i64` 0.
        //
        // Same rule and same recipe as `register_baked_stdlib`'s collision-skip
        // ("the user's definition — and its impls — must own the name"),
        // including its `compiling_stdlib` guard so a stdlib self-compile still
        // registers the full prelude.
        let user_shadowed_wrappers: std::collections::HashSet<&str> = if self.compiling_stdlib {
            std::collections::HashSet::new()
        } else {
            self.program
                .items
                .iter()
                .filter_map(|it| match it {
                    Item::StructDef(s) if !s.stdlib_origin => Some(s.name.as_str()),
                    Item::EnumDef(e) if !e.stdlib_origin => Some(e.name.as_str()),
                    _ => None,
                })
                .collect()
        };
        // Eq + Ord on integers, bool, char, String, F32/F64 wrappers.
        // Floats (f32/f64) deliberately excluded — IEEE NaN breaks Eq/Ord.
        // The four bare float widths — `PartialOrd` but deliberately not `Ord`.
        let bare_floats: &[(&str, Type)] = &[
            ("f16", Type::Float(FloatSize::F16)),
            ("bf16", Type::Float(FloatSize::BF16)),
            ("f32", Type::Float(FloatSize::F32)),
            ("f64", Type::Float(FloatSize::F64)),
        ];
        let eq_ord_targets: Vec<(&str, Type)> = all_ints
            .iter()
            .cloned()
            .chain(std::iter::once(("bool", Type::Bool)))
            .chain(std::iter::once(("char", Type::Char)))
            .chain(std::iter::once(("String", Type::Str)))
            .chain(
                f_wrappers
                    .iter()
                    .filter(|(n, _)| !user_shadowed_wrappers.contains(n))
                    .cloned(),
            )
            .collect();
        // `ne`/`lt`/`le`/`gt`/`ge` share the bool-returning shape that
        // `eq_sig` produces, so reuse it for them. `cmp` is the only Ord
        // method with the Ordering-returning shape. Registering these makes
        // the names directly callable (e.g. `i32.lt(a, b)`) alongside the
        // operator-lowered form.
        for (target, ty) in &eq_ord_targets {
            let cmp_bool = eq_sig(ty);
            self.register_builtin_impl(
                "Eq",
                target,
                vec![("eq", cmp_bool.clone()), ("ne", cmp_bool.clone())],
            );
            self.register_builtin_impl(
                "Ord",
                target,
                vec![
                    ("cmp", ord_sig(ty)),
                    ("lt", cmp_bool.clone()),
                    ("le", cmp_bool.clone()),
                    ("gt", cmp_bool.clone()),
                    ("ge", cmp_bool),
                ],
            );
        }
        // B-2026-08-30-41 — `PartialOrd::partial_cmp` for every scalar, which
        // is what makes a `T: PartialOrd` bound RUNNABLE.
        //
        // The bound was already SATISFIABLE by every scalar (`builtin_satisfied`
        // in `env.rs` answers structurally, with no impl behind it), so
        // `fn g[T: PartialOrd](a: T, b: T) -> bool { a < b }` type-checked
        // clean — and then failed on both backends, because lowering turns that
        // `<` into `T.partial_cmp(a, b).is_lt()` and no primitive had the
        // method. The tree-walk aborted with "method 'partial_cmp' not found on
        // type 'i64'" and `karac build` with "no handler for method 'is_lt'".
        //
        // `cmp` IS NOT AN ALTERNATIVE HERE, and that is forced rather than
        // preferred: supertrait methods do not re-export through the requiring
        // trait (design.md § "Constraints and method resolution"), so a
        // `T: PartialOrd` bound cannot call `cmp` — `type_param_comparator`'s
        // own doc says so. And routing to `cmp` would in any case fail for
        // exactly the population the bound exists to serve: the bare floats,
        // which are `PartialOrd` and deliberately NOT `Ord`.
        //
        // So this list is `eq_ord_targets` PLUS the bare floats. The floats are
        // the whole reason `PartialOrd` is a separate trait, and leaving them
        // out would fix the bound for the types that could already have used
        // `T: Ord` and leave the motivating case broken.
        //
        // Registering a method on a primitive does NOT reroute concrete
        // operators: the `ordering_dispatch_comparator` path in `lowering.rs`
        // is gated on `Type::Named | Type::Shared`, so `a < b` on two `i64`s
        // keeps taking the direct comparison it always did. Only the
        // type-param path, which has no direct form, changes.
        let partial_ord_targets: Vec<(&str, Type)> = eq_ord_targets
            .iter()
            .cloned()
            .chain(bare_floats.iter().cloned())
            .collect();
        for (target, ty) in &partial_ord_targets {
            self.register_builtin_impl(
                "PartialOrd",
                target,
                vec![("partial_cmp", partial_ord_sig(ty))],
            );
        }

        // Add for String — heap concatenation. Effect tracking (allocates(Heap))
        // wired in Step 6 when operator lowering routes through this impl.
        //
        // B-2026-08-18-32 — the receiver BORROWS. It used to be the shared
        // `binop` signature, whose first param is a bare `ty` and therefore an
        // OWNED receiver, and the ownership checker read that faithfully:
        // `let x = e + "x"; let y = e + "y";` warned "value 'e' moved here,
        // used again here" and advised `e.clone()`.
        //
        // Neither backend ever enforced that move — `e` is intact and correct
        // after both concatenations on interp, JIT, AOT and AOT under
        // KARAC_AUTO_PAR=0 — so the warning described a rule nothing applied,
        // and its remedy was a real deep copy for a problem that does not
        // exist at runtime. Aligning the signature with the two backends is
        // the resolution the owner chose over teaching the backends to consume;
        // it is also the smaller diff, since the emitted code does not change.
        //
        // Only String's `Add` takes a ref receiver: the shared `binop` helper
        // stays owned for the scalar types, where the receiver is a register
        // copy and the distinction costs nothing.
        let string_add = FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("self".into()), Some("rhs".into())],
            // The right operand borrows too (core-semantics §3.1, strings.md
            // `+`): `a.add(b)` leaves `b` usable, as `a + b` does
            // (B-2026-12-03-44).
            params: vec![
                Type::Ref(Box::new(Type::Str)),
                Type::Ref(Box::new(Type::Str)),
            ],
            return_type: Type::Str,
            where_clause: None,
        };
        self.register_builtin_impl("Add", "String", vec![("add", string_add)]);

        // Numeric widening: register `impl From[Source] for Target` for every
        // lossless source→target pair. `target.from(value)` then dispatches
        // through this table; the source type disambiguates between impls
        // sharing a target.
        let from_sig = |source: &Type, target: &Type| FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("value".into())],
            params: vec![source.clone()],
            return_type: target.clone(),
            where_clause: None,
        };
        let widening_pairs: &[(&str, Type, &str, Type)] = &[
            // signed → signed
            ("i8", Type::Int(IntSize::I8), "i16", Type::Int(IntSize::I16)),
            ("i8", Type::Int(IntSize::I8), "i32", Type::Int(IntSize::I32)),
            ("i8", Type::Int(IntSize::I8), "i64", Type::Int(IntSize::I64)),
            (
                "i16",
                Type::Int(IntSize::I16),
                "i32",
                Type::Int(IntSize::I32),
            ),
            (
                "i16",
                Type::Int(IntSize::I16),
                "i64",
                Type::Int(IntSize::I64),
            ),
            (
                "i32",
                Type::Int(IntSize::I32),
                "i64",
                Type::Int(IntSize::I64),
            ),
            // unsigned → unsigned
            (
                "u8",
                Type::UInt(UIntSize::U8),
                "u16",
                Type::UInt(UIntSize::U16),
            ),
            (
                "u8",
                Type::UInt(UIntSize::U8),
                "u32",
                Type::UInt(UIntSize::U32),
            ),
            (
                "u8",
                Type::UInt(UIntSize::U8),
                "u64",
                Type::UInt(UIntSize::U64),
            ),
            (
                "u8",
                Type::UInt(UIntSize::U8),
                "usize",
                Type::UInt(UIntSize::Usize),
            ),
            (
                "u16",
                Type::UInt(UIntSize::U16),
                "u32",
                Type::UInt(UIntSize::U32),
            ),
            (
                "u16",
                Type::UInt(UIntSize::U16),
                "u64",
                Type::UInt(UIntSize::U64),
            ),
            (
                "u16",
                Type::UInt(UIntSize::U16),
                "usize",
                Type::UInt(UIntSize::Usize),
            ),
            (
                "u32",
                Type::UInt(UIntSize::U32),
                "u64",
                Type::UInt(UIntSize::U64),
            ),
            // unsigned → wider signed (always lossless)
            (
                "u8",
                Type::UInt(UIntSize::U8),
                "i16",
                Type::Int(IntSize::I16),
            ),
            (
                "u8",
                Type::UInt(UIntSize::U8),
                "i32",
                Type::Int(IntSize::I32),
            ),
            (
                "u8",
                Type::UInt(UIntSize::U8),
                "i64",
                Type::Int(IntSize::I64),
            ),
            (
                "u16",
                Type::UInt(UIntSize::U16),
                "i32",
                Type::Int(IntSize::I32),
            ),
            (
                "u16",
                Type::UInt(UIntSize::U16),
                "i64",
                Type::Int(IntSize::I64),
            ),
            (
                "u32",
                Type::UInt(UIntSize::U32),
                "i64",
                Type::Int(IntSize::I64),
            ),
            // float widening
            (
                "f32",
                Type::Float(FloatSize::F32),
                "f64",
                Type::Float(FloatSize::F64),
            ),
        ];
        for (_src_name, src_ty, tgt_name, tgt_ty) in widening_pairs {
            self.register_builtin_impl("From", tgt_name, vec![("from", from_sig(src_ty, tgt_ty))]);
        }

        // `impl From[char] for String` — a single `char` becomes a one-glyph
        // owned `String` (the "from char literals" half of the phase-8
        // conversion-traits follow-up; Rust ships the same `From<char> for
        // String`). Extends the design table's explicit `From[StringSlice] for
        // String` row. Enables `c.into()` at a `String`-expected position (the
        // registration is what `try_apply_into_coercion` consults); the direct
        // `String.from(c)` call is typed by the loose `String.from` path-arm and
        // executed by the interpreter / codegen `String.from` char arms. The
        // string-literal → `String` construction is already covered by
        // `String.from("…")`, so no `From[StringSlice]`/`From[String]` blanket
        // is registered here (a reflexive `From[String] for String` would be an
        // out-of-character identity conversion no other type has).
        self.register_builtin_impl(
            "From",
            "String",
            vec![("from", from_sig(&Type::Char, &Type::Str))],
        );

        // Numeric narrowing / sign-changing conversions: `impl TryFrom[S] for T`
        // for every ordered integer type pair (design.md § Conversion Traits —
        // "Narrowing numeric conversion — fails if out of range"). The Error
        // type is `String` (matching the refinement-/distinct-`TryFrom`
        // convention); the runtime range-checks the value and returns
        // `Err("out of range …")` when it doesn't fit. Every pair is registered
        // — including widening / identity pairs, which always succeed — so
        // `T.try_from(any_int)` and `x.try_into()` at a `Result[T, _]` position
        // are uniformly available (Rust makes `TryFrom` universal the same way).
        // The registration only carries the signature for dispatch + return
        // typing; the fallible value computation lives in the interpreter and
        // codegen (`numeric_conv::fits_in_target`). Sources/targets are the
        // fixed-width integer set plus `usize` and `isize` (no `i128`/`u128`).
        // The receiver gate in `method_identifier_receiver.rs` must list exactly
        // these: a target it admits but this table does not register resolves no
        // TryFrom impl, and the arm falls through to "expects an integer
        // argument, got `i64`" — a message that blames the ARGUMENT for a
        // missing registration of the TARGET (B-2026-08-21-31).
        let int_types: &[(&str, Type)] = &[
            ("i8", Type::Int(IntSize::I8)),
            ("i16", Type::Int(IntSize::I16)),
            ("i32", Type::Int(IntSize::I32)),
            ("i64", Type::Int(IntSize::I64)),
            ("isize", Type::Int(IntSize::Isize)),
            ("u8", Type::UInt(UIntSize::U8)),
            ("u16", Type::UInt(UIntSize::U16)),
            ("u32", Type::UInt(UIntSize::U32)),
            ("u64", Type::UInt(UIntSize::U64)),
            ("usize", Type::UInt(UIntSize::Usize)),
        ];
        let try_from_sig = |source: &Type, target: &Type| FunctionSig {
            generic_params: vec![],
            param_names: vec![Some("value".into())],
            params: vec![source.clone()],
            return_type: Type::Named {
                name: "Result".to_string(),
                args: vec![target.clone(), Type::Str],
            },
            where_clause: None,
        };
        for (_src_name, src_ty) in int_types {
            for (tgt_name, tgt_ty) in int_types {
                self.register_builtin_impl(
                    "TryFrom",
                    tgt_name,
                    vec![("try_from", try_from_sig(src_ty, tgt_ty))],
                );
            }
        }
    }

    /// Records `name`'s generic parameters in `env.generic_defaults` when
    /// one of them has a default.
    fn record_generic_defaults(&mut self, name: &str, params: &Option<GenericParams>) {
        let Some(params) = params else {
            return;
        };
        if params.params.iter().all(|p| p.default.is_none()) {
            return;
        }
        let defaults = params
            .params
            .iter()
            .map(|p| (p.name.clone(), p.default.clone()))
            .collect();
        self.env.generic_defaults.insert(name.to_string(), defaults);
    }

    fn env_add_struct(&mut self, s: &StructDef) {
        let gp = Self::generic_param_names(&s.generic_params);
        // Phase 11 Q1: record shape-kinded (`...S`) param positions so
        // `lower_generic_args` accepts shape literals — canonical
        // registration covering both baked-stdlib and user structs (the
        // user-items stub pass also records early for self-ref ordering).
        if let Some(positions) = Self::shape_param_positions(&s.generic_params) {
            self.env
                .shape_param_positions
                .insert(s.name.clone(), positions);
        }
        if let Some(positions) = Self::const_param_positions(&s.generic_params) {
            self.env
                .const_param_positions
                .insert(s.name.clone(), positions);
        }
        let fields: Vec<(String, Type, bool)> = s
            .fields
            .iter()
            .map(|f| {
                // A field's own lint levels cover its type (B-2026-11-19-49).
                let own = crate::lints::levels_in(&f.attributes);
                let framed = !own.is_empty();
                if framed {
                    self.lint_override_stack.push(own);
                }
                let ty = self.lower_type_expr(&f.ty, &gp);
                if framed {
                    self.lint_override_stack.pop();
                }
                (f.name.clone(), ty, f.is_pub)
            })
            .collect();
        let field_attrs: std::collections::HashMap<String, Vec<String>> = s
            .fields
            .iter()
            .filter(|f| !f.attributes.is_empty())
            .map(|f| {
                (
                    f.name.clone(),
                    f.attributes.iter().map(super::render_attribute).collect(),
                )
            })
            .collect();
        let derived_traits = extract_derived_traits(&s.attributes);
        let must_use_message = extract_must_use_message(&s.attributes);
        self.env.structs.insert(
            s.name.clone(),
            StructInfo {
                generic_params: gp,
                fields,
                field_attrs,
                mut_fields: shared_struct_mut_field_names(&s.fields),
                derived_traits,
                no_rc: s.no_rc,
                is_shared: s.is_shared,
                is_par: s.is_par,
                must_use_message,
                is_non_exhaustive: s.is_non_exhaustive,
                defining_stdlib_origin: s.stdlib_origin,
            },
        );
    }

    fn env_add_union(&mut self, u: &UnionDef) {
        // Unions are non-generic at v1 — pass an empty generic-params
        // list when lowering field types.
        let no_generics: Vec<String> = Vec::new();
        let fields: Vec<(String, Type, bool)> = u
            .fields
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    self.lower_type_expr(&f.ty, &no_generics),
                    f.is_pub,
                )
            })
            .collect();
        let is_repr_c = has_repr_c(&u.attributes);
        self.env.unions.insert(
            u.name.clone(),
            UnionInfo {
                fields,
                is_repr_c,
                defining_stdlib_origin: u.stdlib_origin,
            },
        );

        // Declaration-time validation:
        //   - `#[repr(C)]` is required.
        //   - Every field type must be `Copy` (unions overlap storage
        //     and cannot run destructors). Surfaces a focused
        //     `E_UNION_FIELD_NOT_COPY` per offending field; the field
        //     stays in the registered shape so downstream phases can
        //     still see the declared field list.
        //   - `#[derive(...)]` is rejected (derived impls require
        //     per-variant / per-field machinery that overlapping
        //     storage cannot support).
        // Drop-impl rejection and use-site `unsafe { … }` rules ship
        // in follow-up slices (see phase-5 tracker line 549).
        if !is_repr_c {
            self.type_error(
                format!(
                    "error[E_UNION_REQUIRES_REPR]: union `{}` is missing the \
                     required `#[repr(C)]` attribute — unions are an FFI \
                     boundary and need a fixed layout. Add `#[repr(C)]` (or \
                     `#[repr(C, packed)]`) on the declaration",
                    u.name
                ),
                u.span,
                TypeErrorKind::TypeMismatch,
            );
        }
        for (fname, fty, _) in &self.env.unions[&u.name].fields.clone() {
            if !self.is_type_copy(fty) {
                self.type_error(
                    format!(
                        "error[E_UNION_FIELD_NOT_COPY]: union field `{}.{}` has \
                         type `{}`, which is not `Copy` — every field of a \
                         union must be `Copy` because overlapping storage means \
                         the compiler cannot run a destructor on the right \
                         variant. Replace the type with a `Copy` equivalent or \
                         hold it behind a raw pointer (`*mut T` / `*const T`)",
                        u.name,
                        fname,
                        type_display(fty),
                    ),
                    u.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        // `#[derive(...)]` rejection — list every derive the user wrote
        // back to them so they can see which one was offending.
        let derived = extract_derived_traits(&u.attributes);
        if !derived.is_empty() {
            let mut names: Vec<&String> = derived.iter().collect();
            names.sort();
            let list = names
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            self.type_error(
                format!(
                    "error[E_UNION_DERIVE_FORBIDDEN]: `#[derive({list})]` on \
                     union `{}` — derives are not supported on union types \
                     because overlapping storage prevents the compiler from \
                     synthesising per-variant code. Remove the derive; if you \
                     need equality / hashing, implement the trait by hand \
                     inside `unsafe {{ }}`",
                    u.name,
                ),
                u.span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    fn env_add_enum(&mut self, e: &EnumDef) {
        let gp = Self::generic_param_names(&e.generic_params);
        if let Some(positions) = Self::shape_param_positions(&e.generic_params) {
            self.env
                .shape_param_positions
                .insert(e.name.clone(), positions);
        }
        if let Some(positions) = Self::const_param_positions(&e.generic_params) {
            self.env
                .const_param_positions
                .insert(e.name.clone(), positions);
        }
        let variants: Vec<(String, VariantTypeInfo)> = e
            .variants
            .iter()
            .map(|v| {
                // A variant's own lint levels cover its payload's types
                // (B-2026-11-19-49).
                let own = crate::lints::levels_in(&v.attributes);
                let framed = !own.is_empty();
                if framed {
                    self.lint_override_stack.push(own);
                }
                let vtype = match &v.kind {
                    VariantKind::Unit => VariantTypeInfo::Unit,
                    VariantKind::Tuple(types) => VariantTypeInfo::Tuple(
                        types.iter().map(|t| self.lower_type_expr(t, &gp)).collect(),
                    ),
                    VariantKind::Struct(fields) => VariantTypeInfo::Struct(
                        fields
                            .iter()
                            .map(|f| (f.name.clone(), self.lower_type_expr(&f.ty, &gp)))
                            .collect(),
                    ),
                };
                if framed {
                    self.lint_override_stack.pop();
                }
                (v.name.clone(), vtype)
            })
            .collect();
        let derived_traits = extract_derived_traits(&e.attributes);
        if has_display_snake_case(&e.attributes) {
            self.display_snake_case_enums.insert(e.name.clone());
        }
        let must_use_message = extract_must_use_message(&e.attributes);
        self.env.enums.insert(
            e.name.clone(),
            EnumInfo {
                generic_params: gp,
                variants,
                derived_traits,
                is_shared: e.is_shared,
                is_par: e.is_par,
                must_use_message,
                is_non_exhaustive: e.is_non_exhaustive,
                defining_stdlib_origin: e.stdlib_origin,
            },
        );
    }

    fn env_add_function(&mut self, f: &Function) {
        let gp = Self::generic_param_names(&f.generic_params);
        let param_names: Vec<Option<String>> = f
            .params
            .iter()
            .map(|p| p.name().map(|s| s.to_string()))
            .collect();
        let params: Vec<Type> = f
            .params
            .iter()
            .map(|p| self.lower_type_expr(&p.ty, &gp))
            .collect();
        let return_type = f
            .return_type
            .as_ref()
            .map(|t| self.lower_type_expr(t, &gp))
            .unwrap_or(Type::Unit);
        self.env.functions.insert(
            f.name.clone(),
            FunctionSig {
                generic_params: gp,
                param_names,
                params,
                return_type,
                // Normalize inline param bounds into the where-clause so the
                // call-site discharge engine sees both forms uniformly.
                // Slice 0.a, sub-step 1 of monomorphized collections prereq.
                where_clause: normalize_bounds_into_where_clause(
                    &f.generic_params,
                    &f.where_clause,
                ),
            },
        );
        // Call-site default fill (B-2026-08-17-19): record how many params
        // carry defaults so the arity diagnostic can phrase the expectation
        // as a range for a call the pre-resolve fill could not complete.
        let default_count = f
            .params
            .iter()
            .filter(|p| p.default_value.is_some())
            .count();
        if default_count > 0 {
            self.env
                .fn_default_arg_counts
                .insert(f.name.clone(), default_count);
        }
        if f.attributes.iter().any(|a| a.is_bare("compiler_builtin")) {
            self.env.compiler_builtins.insert(f.name.clone());
        }
        // Slice 4 of the `#[must_use]` mandate: record the attribute on
        // the free function so the discard-site walker can flag callers
        // that drop the return value at statement position. Keyed by
        // the function's bare name; impl-method must-use is keyed by
        // `"TargetType.method"` in `env_add_impl` below.
        if let Some(msg) = extract_must_use_message(&f.attributes) {
            self.env
                .must_use_functions
                .insert(f.name.clone(), Some(msg));
        }
    }

    fn env_add_impl(&mut self, imp: &ImplBlock) {
        // Impl-level generic params are in scope when lowering method
        // signatures so `T` in `impl[T] Box[T] { fn echo(v: T) -> T }` is
        // recognized as a `Type::TypeParam("T")` rather than a `Type::Named
        // { "T", [] }` fallback. The method's own generic params extend the
        // scope; the per-method `generic_params` field on `FunctionSig`
        // continues to record only the method's own names so generic-call
        // inference at the use site doesn't accidentally rebind the
        // impl-level params.
        let impl_gp_names: Vec<String> = imp
            .generic_params
            .as_ref()
            .map(|gp| gp.params.iter().map(|p| p.name.clone()).collect())
            .unwrap_or_default();

        // Slice 1b: `impl Foo { ... }` and `impl Trait for Foo` are both
        // rejected when `Foo` is an opaque foreign type — opaque types have
        // no Kāra-visible methods or trait implementations. We check this
        // before `lower_type_expr` is called on the target so the user
        // doesn't see a duplicate `E_OPAQUE_TYPE_REQUIRES_INDIRECTION`
        // diagnostic on the same span. Bail before `add_impl` so the impl
        // doesn't register and produce downstream confusion.
        if let TypeKind::Path(path) = &imp.target_type.kind {
            if path.segments.len() == 1 {
                let target_name = &path.segments[0];
                if self.env.opaque_foreign_types.contains(target_name) {
                    let prefix = match &imp.trait_name {
                        Some(tp) => format!(
                            "`impl {} for {}`",
                            tp.segments.last().cloned().unwrap_or_default(),
                            target_name
                        ),
                        None => format!("`impl {}`", target_name),
                    };
                    self.type_error(
                        format!(
                            "error[E_OPAQUE_TYPE_NO_INHERENT_OR_TRAIT_IMPLS]: cannot \
                             write {prefix} — opaque foreign type '{target_name}' has \
                             no Kāra-visible methods or trait implementations. Wrap \
                             '{target_name}' in a Kāra-side newtype (e.g. `shared \
                             struct {target_name}Handle {{ p: ref {target_name} }}`) \
                             and impl on the wrapper instead"
                        ),
                        imp.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return;
                }
            }
        }

        // Lower the target type-expression through the standard pipeline so
        // type aliases canonicalize at registration time (`type MyOpt =
        // Option[Ordering]; impl Foo for MyOpt` resolves to target_type
        // "Option" + target_args [Ordering] before insertion). Theme-4
        // slice — see `phase-4-interpreter.md` § `impl Option[Ordering]`.
        let lowered_target = self.lower_type_expr(&imp.target_type, &impl_gp_names);
        // Raw target args (with the impl's params, e.g. `Column[T]` →
        // `[TypeParam("T")]`) — kept for the parameterized-bound arg check even
        // though `target_args` below collapses to empty for a generic impl.
        let target_generic_args: Vec<Type> = match &lowered_target {
            Type::Named { args, .. } => args.clone(),
            Type::Slice { element, .. } => vec![(**element).clone()],
            // An array's element, then its length as a `const_arg_type`, so
            // `impl[T, const N: i64] .. for Array[T, N]` binds both against
            // a receiver's (B-2026-11-26-68).
            Type::Array { element, size } => vec![
                (**element).clone(),
                super::types::const_arg_type(size.clone()),
            ],
            // A tuple's elements, so a generic tuple impl (`impl[A, B] Show
            // for (A, B)`) binds its params against a receiver's.
            Type::Tuple(elems) => elems.clone(),
            _ => Vec::new(),
        };
        let (type_name, target_args) = match &lowered_target {
            Type::Named { name, args } => {
                // Specialized impls store the concrete arg vector;
                // generic-on-name impls (anything containing a TypeParam
                // recursively) collapse to empty target_args so the
                // args-match rule treats them as wildcard-match.
                let concrete = !args.is_empty() && args.iter().all(type_is_fully_concrete);
                if concrete {
                    (name.clone(), args.clone())
                } else {
                    (name.clone(), Vec::new())
                }
            }
            // Shared structs: `impl S { ... }` for a `shared struct S`
            // registers under the bare name (no target_args — shared
            // structs are non-generic at v1 per design.md § Part 5).
            // Sub-item 2 audit miss caught during sub-item 3a.
            Type::Shared(name) => (name.clone(), Vec::new()),
            // Refinement types: `impl Positive { ... }` registers under the
            // refinement's nominal name so its own methods are reachable
            // and take precedence over the base type's during method
            // resolution (phase-9 step 2, §1C). Non-generic at v1.
            Type::Refinement { name, .. } => (name.clone(), Vec::new()),
            // Trait impls on a PRIMITIVE scalar target (`impl Dbl for u8`,
            // `impl From[i32] for i64`, …). The lowered target is
            // `Type::UInt(U8)` / `Type::Int(I64)` / `Type::Float(_)` /
            // `Bool` / `Char`; register under its canonical name (`"u8"`,
            // `"i64"`, …, matching `method_callee_type_name` at the value-
            // receiver call site) so `find_methods_with_args` resolves
            // `x.m()` and a generic bound `T: Dbl` sees the primitive as
            // satisfying it. Without this the impl fell through the
            // `_ => return` below and never registered — the call site then
            // errored "no method 'm' on type 'u8'". Non-generic (no
            // target_args). B-2026-07-03-5.
            Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char => {
                match method_callee_type_name(&lowered_target) {
                    Some(name) => (name, Vec::new()),
                    None => return,
                }
            }
            // Trait impls on `String` — the one non-`Named`, non-scalar builtin
            // whose method dispatch is complete end-to-end. B-2026-08-12-32, and
            // it is the SAME BUG the primitive arm above was added to fix, one
            // type family later: without an arm here the impl fell through the
            // `_ => return` and never registered, so `impl Zero for String` was
            // accepted in full silence and the first call site reported
            // `no method 'describe' on type 'String'` — phrased as though the
            // method had never been declared. It also made the impl invisible to
            // BOUND checking, so `T: Zero` over a `String` reported "`String`
            // does not implement `Zero`" with the impl omitted from the
            // "implemented by" list.
            //
            // Registered under `method_callee_type_name`'s canonical name, which
            // is what the value-receiver call site looks up — the same
            // correspondence the primitive arm relies on.
            //
            Type::Str => match method_callee_type_name(&lowered_target) {
                Some(name) => (name, Vec::new()),
                None => return,
            },
            // B-2026-08-13-7 — `Slice[T]` joins on the same terms, and the
            // ORDER in which it did is the lesson. Registering it was tried
            // twice before (B-2026-08-12-32, B-2026-08-12-34) and reverted both
            // times, because the typecheck and codegen halves alone left
            // `--interp` failing on a program both compiled backends ran: the
            // interpreter reported a slice receiver as `Vec`, so an impl
            // registered here under `Slice` was never found. Naming it there
            // (`value_type_name`) had to land FIRST; with that done this is
            // safe.
            //
            // `Array[T, N]` / `Vector[T, N]` are still out — they have no
            // call-site gate or codegen fallthrough, and a wider arm here also
            // swallows the "requires an explicit `.iter()`" hint for an Array
            // receiver (`test_absent_fixed_array_methods_rejected_with_iter_hint`).
            //
            // A NON-CONCRETE element is NOT registered — `impl[T] Zero for
            // Slice[T]` stays rejected at check, as it was before this row.
            // Codegen mangles a generic impl's methods per instantiation, so no
            // plain `Slice.<method>` fn exists for the slice dispatcher to find
            // and the build dies with "no handler for slice method" while check
            // and `--interp` both pass. That check-green/backend-dead shape is
            // the failure this row exists to remove, so it is not worth trading
            // one instance of it for another. (The same gap exists today for a
            // generic `impl[T] … for Vec[T]`, which is check-green and
            // interp-green with the build dead — pre-existing and filed
            // separately; `Slice` deliberately does not join it.)
            //
            // The element arg is therefore always present and always concrete,
            // so `impl Zero for Slice[i64]` cannot answer for a `Slice[String]`
            // receiver.
            //
            // `mutable` GATES THE TARGET but not the receiver. `impl … for mut
            // Slice[T]` parses as `TypeKind::MutSlice`, which is not a path, so
            // codegen's `impl_target_name` declines it and no `Slice.<method>`
            // fn is ever emitted — registering it would make the call
            // check-green with both compiled backends dead (measured: `--interp`
            // "not found on type 'Vec'", build "no handler for slice method"),
            // which is the exact failure shape this row exists to avoid. A `mut
            // Slice[T]` RECEIVER still reaches an `impl … for Slice[T]`, because
            // `impl_table_key` keys on the element alone — mutability is a
            // property of the view, not a distinct impl target.
            Type::Slice {
                element,
                mutable: false,
            } => {
                let Some(name) = method_callee_type_name(&lowered_target) else {
                    return;
                };
                // The MIR backends instantiate a generic impl per use, so
                // the library's `impl[T] Slice[T]` (its `iter`) registers
                // there as a generic-on-name impl does.
                if !type_is_fully_concrete(element) {
                    if !self.library_methods_from_source {
                        return;
                    }
                    (name, Vec::new())
                } else {
                    (name, vec![(**element).clone()])
                }
            }
            // B-2026-08-18-13 — `Array[T, N]`, on the same terms as `Slice`
            // above and with one extra caveat of its own.
            //
            // THE SIZE IS NOT PART OF THE KEY. `target_args` is a `Vec<Type>`
            // and `N` is a const, so `impl Zero for Array[i64, 3]` registers
            // under the element alone, exactly as the `Slice` arm does. That
            // is consistent with the rest of the pipeline rather than a local
            // shortcut: `impl_dispatch::render_impl_target` already DECLINES a
            // target with a const arg (`render_declines_const_args` pins it),
            // so two `Array` impls differing only in `N` could not be given
            // distinct dispatch names even if they were registered
            // separately — they would collapse to one `Array.<method>` symbol
            // and one of them would silently answer for both, which is the
            // B-2026-08-13-8 wrong-answer shape.
            //
            // Both ways that could bite are refused at check rather than left
            // to the backends. Two impls differing ONLY in `N` land on the
            // identical `(trait, "Array", [element])` key and hit the existing
            // conflicting-impl check ("another `impl Head for Array[i64]`
            // already exists"). Two differing in ELEMENT get distinct keys and
            // so pass that check, but their targets still carry a const arg and
            // cannot be qualified apart — `reject_unqualifiable_impl_collisions`
            // is what catches those, and it catches the pre-existing `Tensor`
            // version of the same shape with them.
            //
            // A NON-CONCRETE element registers generic-on-name for a trait
            // impl (`impl[T, const N: i64] Sum for Array[T, N]`), as a
            // generic tuple impl does: the MIR instances its methods at each
            // array receiver the written target fits (B-2026-11-26-68). An
            // inherent one stays unregistered.
            Type::Array { element, .. } => {
                let Some(name) = method_callee_type_name(&lowered_target) else {
                    return;
                };
                if !type_is_fully_concrete(element) {
                    if imp.trait_name.is_none() || !self.library_methods_from_source {
                        return;
                    }
                    (name, Vec::new())
                } else {
                    (name, vec![(**element).clone()])
                }
            }
            // A blanket trait impl over its own parameter (`impl[I: Iterator]
            // IntoIterator for I`, design.md §9) registers under the
            // parameter's name; a bound asks it through the parameter's
            // bounds (`type_satisfies_bound`), never by that name.
            Type::TypeParam(name) if imp.trait_name.is_some() => (name.clone(), Vec::new()),
            // A trait impl for a tuple. The library's own `Display`, `Clone`,
            // .. for tuples makes an impl of one of those an overlap
            // (design.md § Coherence, B-2026-11-20-122). Any other trait's
            // impl for a concrete tuple registers under `Tuple` with the
            // elements as its arguments, as `impl_table_key` keys a tuple
            // receiver (B-2026-11-21-30); one over the impl's own params
            // (`impl[A, B] Show for (A, B)`) registers generic-on-name.
            Type::Tuple(elems) if !self.registering_baked => {
                let library_start = self.program.library_start.unwrap_or(usize::MAX);
                let user = imp.span.offset < library_start;
                let Some(t) = imp.trait_name.as_ref().and_then(|p| p.segments.last()) else {
                    if user {
                        self.type_error(
                            format!(
                                "`impl {}`: a tuple type has no inherent impl; wrap the \
                                 tuple in a struct, or declare a trait and implement it for \
                                 the tuple",
                                type_display(&lowered_target)
                            ),
                            imp.span,
                            TypeErrorKind::ConflictingImpl,
                        );
                    }
                    return;
                };
                let shown = type_display(&lowered_target);
                let builtin = matches!(
                    t.as_str(),
                    "Clone"
                        | "Copy"
                        | "Debug"
                        | "Display"
                        | "Hash"
                        | "Eq"
                        | "PartialEq"
                        | "Ord"
                        | "PartialOrd"
                        | "Default"
                );
                if builtin {
                    if user {
                        self.type_error(
                            format!(
                                "conflicting impl: the standard library already implements \
                                 `{t}` for tuples whose elements implement it, so `impl {t} \
                                 for {shown}` overlaps the library's (design.md § Coherence); \
                                 wrap the tuple in a struct to give it its own `{t}`"
                            ),
                            imp.span,
                            TypeErrorKind::ConflictingImpl,
                        );
                    }
                    return;
                }
                // A tuple over the impl's own params registers
                // generic-on-name, as `impl[T] Show for Vec[T]` does: its
                // written elements (`target_generic_args`) bind the params
                // against a receiver's.
                if !elems.iter().all(type_is_fully_concrete) {
                    ("Tuple".to_string(), Vec::new())
                } else {
                    ("Tuple".to_string(), elems.clone())
                }
            }
            // A trait impl for a raw pointer to a concrete type (`impl Show
            // for *mut i64`), keyed `*mut` / `*const` with the pointee, as
            // `impl_table_key` keys a pointer receiver (B-2026-11-21-81, on
            // the tuple pattern of B-2026-11-21-30). A raw pointer has no
            // inherent impl beyond its own methods, and a pointee that is a
            // type parameter (`impl[T] Show for *mut T`) is refused until a
            // generic pointer impl can be instanced.
            Type::Pointer { inner, is_mut } if !self.registering_baked => {
                let library_start = self.program.library_start.unwrap_or(usize::MAX);
                let user = imp.span.offset < library_start;
                let shown = type_display(&lowered_target);
                let Some(t) = imp.trait_name.as_ref().and_then(|p| p.segments.last()) else {
                    if user {
                        self.type_error(
                            format!(
                                "`impl {shown}`: a raw pointer type has no inherent impl \
                                 beyond its own methods; declare a trait and implement it \
                                 for the pointer, or wrap the pointer in a struct"
                            ),
                            imp.span,
                            TypeErrorKind::ConflictingImpl,
                        );
                    }
                    return;
                };
                if !type_is_fully_concrete(inner) {
                    if user {
                        self.type_error(
                            format!(
                                "`impl {t} for {shown}`: a trait impl for a raw pointer whose \
                                 pointee is a type parameter is not supported yet; implement \
                                 `{t}` for each concrete pointer type, or wrap the pointer in \
                                 a generic struct (deferred.md § Generic trait impls for \
                                 raw-pointer types)"
                            ),
                            imp.span,
                            TypeErrorKind::ConflictingImpl,
                        );
                    }
                    return;
                }
                let key = if *is_mut { "*mut" } else { "*const" };
                (key.to_string(), vec![(**inner).clone()])
            }
            // Other non-path target types are unsupported in v1; bail
            // without registering. Matches the pre-Theme-4 behavior of the
            // path-only short-circuit.
            _ => return,
        };

        let trait_name = imp
            .trait_name
            .as_ref()
            .and_then(|p| p.segments.last().cloned());
        // The trait's own generic args (`impl[T] Reduce[T] for Column[T]` →
        // `[TypeParam("T")]`), lowered with the impl's generic params in scope.
        // Checked against a parameterized bound's args (B-2026-07-02-42).
        let trait_args: Vec<Type> = imp
            .trait_name
            .as_ref()
            .and_then(|p| p.generic_args.as_ref())
            .map(|args| {
                args.iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(te) => Some(self.lower_type_expr(te, &impl_gp_names)),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Phase-5 FFI unions slice 3a: reject `impl Drop for U` when `U`
        // names a registered union. Per design.md § FFI Unions: every
        // union field is `Copy` (slice 1d enforces this), so the
        // compiler never emits a destructor for union storage; a hand-
        // written `Drop` impl would silently never run, which is
        // exactly the foot-gun this focused diagnostic exists to
        // prevent. Early-return ahead of method registration so the
        // bogus impl doesn't enter `env.impls` and produce downstream
        // confusion (mirrors the opaque-foreign-type early-return
        // pattern above). Non-`Drop` trait impls on unions are
        // intentionally NOT rejected here — design.md § FFI Unions
        // points users at hand-written `impl SomeTrait for U` inside
        // `unsafe { }` blocks when equality / hashing / etc. is needed.
        if let Some(trait_str) = trait_name.as_deref() {
            if trait_str == "Drop" && self.env.unions.contains_key(&type_name) {
                self.type_error(
                    format!(
                        "error[E_UNION_DROP_FORBIDDEN]: cannot implement `Drop` \
                         for union `{type_name}` — unions overlap storage \
                         across their fields, so the compiler cannot \
                         determine which variant is active and never emits a \
                         destructor; a hand-written `Drop` impl would \
                         silently never run. Remove the impl; if a union \
                         field holds a resource that must be released, do it \
                         manually inside an `unsafe {{ }}` block at every \
                         site that finishes with that variant"
                    ),
                    imp.span,
                    TypeErrorKind::TypeMismatch,
                );
                return;
            }
        }

        // Phase-11 std.secret: reject `impl <Trait> for Secret[T]` for the
        // trait set that would leak or structurally compare the wrapped
        // value, defeating the whole point of the wrapper. Per design.md
        // § Secret Type, `Secret[T]` deliberately withholds Debug/Display
        // (no accidental `{:?}` in a log), Serialize/Deserialize (no serde
        // round-trip onto the wire), every comparison/ordering/hash trait
        // (structural `==` isn't constant-time — use `.ct_eq(...)`), the
        // transparent-access traits Deref/Borrow/AsRef (reading must be the
        // explicit, greppable `.expose()`), and `Copy` (a secret must not be
        // silently duplicated). A hand-written impl of any of these
        // reintroduces exactly the exposure path the type exists to prevent.
        // Gate on the stdlib-defined `Secret` (a user's unrelated
        // `struct Secret` is their own affair) and fire regardless of where
        // the impl is authored — the stdlib itself never implements these for
        // `Secret` either (equality is `ConstantTimeEq`, zeroing is
        // `Zeroize`/`Drop`, none of which are on this list). Mirrors the
        // `E_UNION_DROP_FORBIDDEN` early-return above.
        const SECRET_FORBIDDEN_TRAITS: &[&str] = &[
            "Debug",
            "Display",
            "Serialize",
            "Deserialize",
            "PartialEq",
            "Eq",
            "PartialOrd",
            "Ord",
            "Hash",
            "Deref",
            "Borrow",
            "AsRef",
            "Copy",
        ];
        if let Some(trait_str) = trait_name.as_deref() {
            if type_name == "Secret"
                && SECRET_FORBIDDEN_TRAITS.contains(&trait_str)
                && self
                    .env
                    .structs
                    .get("Secret")
                    .is_some_and(|i| i.defining_stdlib_origin)
            {
                self.type_error(
                    format!(
                        "error[E_SECRET_TRAIT_FORBIDDEN]: cannot implement \
                         `{trait_str}` for `Secret[T]` — the wrapper deliberately \
                         withholds this trait so a secret cannot be printed, \
                         serialized, or structurally compared by accident (see \
                         docs/library/secret.md). Read the value with \
                         `.expose()` where you genuinely need it; for equality \
                         use the constant-time `.ct_eq(...)`, and rely on the \
                         built-in `Zeroize`/`Drop` for wiping"
                    ),
                    imp.span,
                    TypeErrorKind::TypeMismatch,
                );
                return;
            }
        }

        // Phase 7 user-`impl Drop` dispatch — Prereq.1. Validate the
        // impl block matches `trait Drop { fn drop(mut ref self); }`
        // exactly: a single method named `drop`, receiver `mut ref
        // self`, no further parameters, no return type, no method-
        // level generics. The focused diagnostic surfaces the rule
        // ahead of generic trait-impl-coherence diagnostics so that
        // user-source mistakes get a clear pointer at the impl site
        // rather than downstream type-mismatch noise from the
        // drop-glue codegen (Prereq.2). Duplicate `impl Drop for X`
        // blocks are caught by the Theme-4 overlap check further
        // below — no separate gate needed here. Type-side recording
        // of validated impls lives in `TypeChecker::finish` where
        // `drop_method_keys` is populated from `self.env.impls`.
        if trait_name.as_deref() == Some("Drop") {
            // Reject a second `impl Drop for Type` for the same target.
            // The Theme-4 overlap check above intentionally leaves
            // generic-vs-generic duplicates to "pre-existing trait-
            // coherence concerns" — Drop can't tolerate that gap
            // because the drop-glue codegen (Prereq.2) needs a single
            // canonical method per type. Earliest-impl-wins so the
            // diagnostic points at the second (offending) block.
            let already_has_drop = self.env.impls.iter().any(|existing| {
                existing.trait_name.as_deref() == Some("Drop") && existing.target_type == type_name
            });
            if already_has_drop {
                self.type_error(
                    format!(
                        "error[E_DROP_DUPLICATE_IMPL]: type `{type_name}` already has an \
                         `impl Drop` block — a type may declare at most one Drop \
                         implementation; merge the cleanup logic into the existing \
                         `impl Drop for {type_name}` block"
                    ),
                    imp.span,
                    TypeErrorKind::ConflictingImpl,
                );
                return;
            }
            // design.md §9: `Drop` and `Copy` are exclusive. A destructor
            // that runs on every bitwise copy releases its resource once
            // per copy (B-2026-11-06-24). A manual `impl Copy` is refused
            // by the resolver; the derive is the way `Copy` arrives here.
            let derives_copy = self
                .env
                .structs
                .get(&type_name)
                .map(|s| s.derived_traits.contains("Copy"))
                .or_else(|| {
                    self.env
                        .enums
                        .get(&type_name)
                        .map(|e| e.derived_traits.contains("Copy"))
                })
                .unwrap_or(false);
            if derives_copy {
                self.type_error(
                    format!(
                        "`{type_name}` derives `Copy` and implements `Drop`, and a type \
                         cannot be both: every copy would run `drop`, so the cleanup \
                         would happen once per copy. Remove `Copy` from the \
                         `#[derive(...)]` on `{type_name}` (a value is then moved, and \
                         dropped once), or remove this `impl Drop`"
                    ),
                    imp.span,
                    TypeErrorKind::ConflictingImpl,
                );
                return;
            }
            let method_items: Vec<&Function> = imp
                .items
                .iter()
                .filter_map(|i| match i {
                    ImplItem::Method(m) => Some(m.as_ref()),
                    ImplItem::AssocType(_) => None,
                })
                .collect();
            let mut sig_problems: Vec<&'static str> = Vec::new();
            // The receiver alone is wrong (`fn drop(self)`, `fn drop(own
            // self)`): the error sits on it, and the fix spells the form.
            let mut receiver_fix: Option<crate::token::Span> = None;
            let has_assoc_type = imp
                .items
                .iter()
                .any(|i| matches!(i, ImplItem::AssocType(_)));
            if method_items.len() != 1 || method_items[0].name != "drop" || has_assoc_type {
                sig_problems.push(
                    "the impl block must contain exactly one method named `drop` (no other \
                     methods, no associated types)",
                );
            }
            if let Some(m) = method_items.first() {
                if m.self_param != Some(SelfParam::MutRef) {
                    sig_problems.push("the `drop` method's receiver must be `mut ref self`");
                    receiver_fix = m.self_span;
                }
                if !m.params.is_empty() {
                    sig_problems
                        .push("the `drop` method must take no parameters beyond `mut ref self`");
                }
                if m.return_type.is_some() {
                    sig_problems.push("the `drop` method must not declare a return type");
                }
                if m.generic_params.is_some() {
                    sig_problems
                        .push("the `drop` method must not declare its own generic parameters");
                }
            }
            if !sig_problems.is_empty() {
                let message = format!(
                    "error[E_DROP_SIGNATURE_INVALID]: `impl Drop for {}` does not \
                     match `trait Drop {{ fn drop(mut ref self); }}` — {}",
                    type_name,
                    sig_problems.join("; "),
                );
                match receiver_fix.filter(|_| sig_problems.len() == 1) {
                    Some(at) => self.type_error_with_fix_it(
                        message,
                        at,
                        TypeErrorKind::TypeMismatch,
                        crate::typechecker::FixIt {
                            span: at,
                            replacement: "mut ref self".to_string(),
                        },
                    ),
                    None => self.type_error(message, imp.span, TypeErrorKind::TypeMismatch),
                }
                return;
            }
        }

        let mut methods = HashMap::new();
        for item in &imp.items {
            let method = match item {
                ImplItem::Method(m) => m,
                ImplItem::AssocType(_) => continue,
            };
            // A deprecated method is still checked, never offered.
            if method.self_param.is_some() && method.deprecation.is_none() {
                self.receiver_methods
                    .insert(format!("{}.{}", type_name, method.name));
            }
            let method_gp = Self::generic_param_names(&method.generic_params);
            let mut lowering_scope = impl_gp_names.clone();
            lowering_scope.extend(method_gp.iter().cloned());
            let param_names: Vec<Option<String>> = method
                .params
                .iter()
                .map(|p: &Param| p.name().map(|s| s.to_string()))
                .collect();
            // The method's own lint levels cover its signature
            // (B-2026-11-19-20).
            self.lint_override_stack.push(method.lint_overrides.clone());
            let params: Vec<Type> = method
                .params
                .iter()
                .map(|p| self.lower_type_expr(&p.ty, &lowering_scope))
                .collect();
            let mut return_type = method
                .return_type
                .as_ref()
                .map(|t| self.lower_type_expr(t, &lowering_scope))
                .unwrap_or(Type::Unit);
            self.lint_override_stack.pop();
            // `Self` in an impl of a non-generic `shared` / `sync` struct is
            // the handle type its name lowers to, `Type::Shared`; left as
            // `Self` a call's result read as a plain `Node` and was "expected
            // 'Node', found 'Node'" against any annotation (B-2026-11-08-70).
            let mut params = params;
            if let Some(info) = self.env.structs.get(&type_name) {
                if (info.is_shared || info.is_par) && info.generic_params.is_empty() {
                    let handle = Type::Shared(type_name.clone());
                    return_type = Self::resolve_self_in_type(return_type, &handle);
                    params = params
                        .into_iter()
                        .map(|p| Self::resolve_self_in_type(p, &handle))
                        .collect();
                }
            }
            methods.insert(
                method.name.clone(),
                FunctionSig {
                    generic_params: method_gp,
                    param_names,
                    params,
                    return_type,
                    // Method-level inline bounds normalize alongside the
                    // method's own where-clause; impl-level inline bounds
                    // are tracked separately on `ImplInfo.generic_params`
                    // and discharged by `impl_bounds_discharge` at the
                    // dispatch site — NOT folded in here.
                    where_clause: normalize_bounds_into_where_clause(
                        &method.generic_params,
                        &method.where_clause,
                    ),
                },
            );
            // Slice 4 of the `#[must_use]` mandate: register impl
            // methods under the `"TargetType.method"` key shape that
            // `method_callee_types` / `bare_assoc_fn_targets` already
            // produce at call sites, so the discard-site walker can do
            // a single lookup. Both inherent impls and trait-impl
            // methods register; this covers inherent annotations and
            // impl-side overrides of trait defaults. Trait-declaration
            // `#[must_use]` registers separately through `env_add_trait`'s
            // default-body path (where applicable) and via the
            // future trait-attribute-inheritance follow-up.
            if let Some(msg) = extract_must_use_message(&method.attributes) {
                self.env
                    .must_use_functions
                    .insert(format!("{}.{}", type_name, method.name), Some(msg));
            }
        }

        // Theme-4 overlap check: reject coexistence of generic-on-name and
        // specialized impls for the same `(trait_name, target_type)` pair,
        // and reject duplicate specialized impls on the same concrete args.
        // Generic-vs-generic and same-args-duplicate cases are pre-existing
        // trait-coherence concerns left unchanged. See
        // `phase-4-interpreter.md` § `impl Option[Ordering]` for the
        // locked design rationale (rejection over Rust-style
        // specialization).
        let library_start = self.program.library_start.unwrap_or(usize::MAX);
        self.overlap_from_program = !self.registering_baked && imp.span.offset < library_start;
        let user_impl = |c: &Self, i: usize| {
            !c.baked_impls.contains(&i)
                && c.env.impls[i]
                    .target_span
                    .is_some_and(|s| s.offset < library_start)
        };
        let overlaps = |only: &dyn Fn(usize) -> bool| {
            self.impl_overlap_conflict(
                &trait_name,
                &type_name,
                &target_args,
                &trait_args,
                (&target_generic_args, &impl_gp_names),
                (&methods, only),
            )
        };
        let user_overlap = if imp.span.offset >= library_start {
            overlaps(&|i| user_impl(self, i))
        } else {
            None
        };
        let overlap = match &user_overlap {
            Some(_) => None,
            None => overlaps(&|_| true),
        };
        // A library impl that overlaps a program's own impl: the program's
        // impl is the one at fault, so it is the one named. An inherent impl
        // on a library type already has its own error (a package writes
        // inherent impls only for its own types); a trait impl overlapping
        // the library's is reported at its own target (design.md § Coherence).
        // Reported at the library's impl instead, it read as a library bug,
        // and a library impl re-stating a baked one passed silently, leaving
        // the program's impl to replace the library's.
        if let Some((_, i)) = &user_overlap {
            if let Some(user_span) = self.env.impls[*i].target_span {
                if let Some(t) = trait_name.as_deref() {
                    self.type_error(
                        format!(
                            "conflicting impl: the standard library already implements `{t}` \
                             for `{type_name}`; a type implements a trait once, so this impl \
                             overlaps the library's (design.md § Coherence)"
                        ),
                        user_span,
                        TypeErrorKind::ConflictingImpl,
                    );
                }
                return;
            }
        }
        // The impl overlapped is the library's: a program's impl of a library
        // trait for a library type is allowed (the application is exempt
        // from the orphan rule) unless it overlaps one (design.md § Coherence).
        let overlaps_library = overlap.as_ref().is_some_and(|(_, i)| {
            self.baked_impls.contains(i)
                || self.env.impls[*i]
                    .target_span
                    .is_none_or(|s| s.offset >= library_start)
        }) && self.overlap_from_program;
        // A library type implements the derive-style builtins (`Clone`,
        // `Display`, ..) without an impl-table entry: `String`'s `Clone` is
        // the compiler's. A program impl of one of them for a library type
        // that already has it would replace the library's (B-2026-11-09-31).
        // A generic impl (`impl[T: Display] Display for Vec[T]`) overlaps
        // the library's when its header unifies with it, whatever its bounds
        // (design.md § Coherence): it is tested at one instance, every
        // parameter `i64`, which every one of these traits has. It was
        // accepted, and then replaced the library's impl (`Display`) or was
        // ignored (`PartialEq`) (B-2026-11-20-125). A blanket impl over a
        // bare parameter is left to its own check.
        let probe_target =
            (!impl_gp_names.is_empty() && !impl_gp_names.contains(&type_name)).then(|| {
                let subs: HashMap<String, SubstValue> = impl_gp_names
                    .iter()
                    .map(|n| (n.clone(), SubstValue::Type(Type::Int(IntSize::I64))))
                    .collect();
                substitute_type_params(&lowered_target, &subs)
            });
        if overlap.is_none()
            && self.overlap_from_program
            && (impl_gp_names.is_empty() || probe_target.is_some())
        {
            let lowered_target = probe_target.as_ref().unwrap_or(&lowered_target);
            if let Some(t) = trait_name.as_deref() {
                if matches!(
                    t,
                    "Clone"
                        | "Copy"
                        | "Debug"
                        | "Display"
                        | "Hash"
                        | "Eq"
                        | "PartialEq"
                        | "Ord"
                        | "PartialOrd"
                        | "Default"
                ) && !self.program_declares_type(&type_name)
                    && self.type_satisfies_bound(lowered_target, t)
                {
                    self.type_error(
                        format!(
                            "conflicting impl: the standard library already implements `{t}` \
                             for `{}`; a type implements a trait once, so a program may \
                             implement a library trait for a library type only where the \
                             library does not (design.md § Coherence)",
                            type_display(lowered_target)
                        ),
                        imp.span,
                        TypeErrorKind::ConflictingImpl,
                    );
                    return;
                }
            }
        }
        // Where the impl this one overlaps is written, for the message.
        // The other impl's trait arguments, when they differ from this
        // one's: `Mul2[R]` beside `Mul2[Col]` (B-2026-11-24-18).
        let shown_args = |args: &[Type]| {
            if args.is_empty() {
                String::new()
            } else {
                format!(
                    "[{}]",
                    args.iter().map(type_display).collect::<Vec<_>>().join(", ")
                )
            }
        };
        let other_trait_args = overlap
            .as_ref()
            .and_then(|(_, i)| self.env.impls.get(*i))
            .filter(|other| other.trait_args != trait_args)
            .map(|other| shown_args(&other.trait_args))
            .unwrap_or_default();
        let new_trait_args = if other_trait_args.is_empty() {
            String::new()
        } else {
            shown_args(&trait_args)
        };
        let other_at = overlap
            .as_ref()
            .and_then(|(_, i)| self.env.impls.get(*i))
            .and_then(|other| other.target_span)
            .filter(|s| s.offset < self.program.library_start.unwrap_or(usize::MAX))
            .map(|s| format!(" at line {}", s.line))
            .unwrap_or_default();
        match overlap.map(|(o, _)| o) {
            None => {}
            // A library source re-stating a baked impl where it does not
            // replace it (a package member's check): the baked one stands,
            // as it did when this was a dropped library error.
            Some(ImplOverlap::Duplicate(_))
                if imp.span.offset >= self.program.library_start.unwrap_or(usize::MAX)
                    && self.restates_baked(&trait_name, &type_name, &target_args, &trait_args) =>
            {
                return;
            }
            Some(ImplOverlap::Duplicate(assoc)) => {
                let trait_shown = trait_name.as_deref().unwrap_or_default();
                let args = if trait_args.is_empty() {
                    String::new()
                } else {
                    format!(
                        "[{}]",
                        trait_args
                            .iter()
                            .map(type_display)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let with = if assoc.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", with {}",
                        assoc
                            .iter()
                            .map(|(n, t)| format!("{n} = {}", type_display(t)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let message = if overlaps_library {
                    format!(
                        "conflicting impl: the standard library already implements \
                         `{trait_shown}{args}` for `{type_name}`{with}; a type implements a \
                         trait once, so a program may implement a library trait for a \
                         library type only where the library does not (design.md § Coherence)"
                    )
                } else {
                    let type_name = if type_name == "Tuple" {
                        type_display(&lowered_target)
                    } else {
                        type_name.clone()
                    };
                    format!(
                        "conflicting impl: `{type_name}` already implements \
                         `{trait_shown}{args}`{with}; a type implements a trait once, and \
                         two impls whose headers unify overlap whatever their bounds \
                         (design.md § Coherence)"
                    )
                };
                self.type_error(message, imp.span, TypeErrorKind::ConflictingImpl);
                return;
            }
            Some(ImplOverlap::MethodRedefinition(names)) => {
                let rendered_args = if target_args.is_empty() {
                    String::new()
                } else {
                    format!(
                        "[{}]",
                        target_args
                            .iter()
                            .map(super::types::named_arg_display)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let joined = names
                    .iter()
                    .map(|n| format!("`{}`", n))
                    .collect::<Vec<_>>()
                    .join(", ");
                let plural = if names.len() == 1 { "" } else { "s" };
                self.type_error(
                    format!(
                        "conflicting impl: `impl {}{}` redefines method{} {} already \
                         provided by an existing `impl {}`; a specialized inherent impl \
                         may only ADD new methods, not redefine or specialize an \
                         existing one (0.8 has no method specialization)",
                        type_name, rendered_args, plural, joined, type_name,
                    ),
                    imp.span,
                    TypeErrorKind::ConflictingImpl,
                );
                return;
            }
            Some(ImplOverlap::WholeImpl) => {
                // A tuple has no name to show: the written target, `(A, B)`.
                let tuple_shown;
                let (type_name, target_args): (&str, &[Type]) = if type_name == "Tuple" {
                    tuple_shown = type_display(&lowered_target);
                    (&tuple_shown, &[])
                } else {
                    (&type_name, &target_args)
                };
                // Overlap is refused by the rules, not by a release's limits
                // (review-thread ruling 2026-11-20 on the §9 conformance pass).
                self.type_error(
                    format!(
                        "conflicting impl: overlapping impls are not allowed: `impl{} \
                         {}{}` overlaps another impl{} for `{type_name}`{other_at} \
                         (design.md § Coherence)",
                        trait_name
                            .as_deref()
                            .map(|t| format!(" {t}{new_trait_args} for"))
                            .unwrap_or_default(),
                        type_name,
                        if target_args.is_empty() {
                            String::new()
                        } else {
                            let rendered = target_args
                                .iter()
                                .map(super::types::named_arg_display)
                                .collect::<Vec<_>>()
                                .join(", ");
                            format!("[{}]", rendered)
                        },
                        trait_name
                            .as_deref()
                            .map(|t| format!(" of `{t}{other_trait_args}`"))
                            .unwrap_or_default(),
                    ),
                    imp.span,
                    TypeErrorKind::ConflictingImpl,
                );
                return;
            }
        }

        // The impl block's check lowers these again and reports what is
        // wrong with them, so this lowering reports nothing.
        let (errors, warnings) = (self.errors.len(), self.warnings.len());
        let own_assoc: Vec<(String, Type)> = imp
            .items
            .iter()
            .filter_map(|i| match i {
                ImplItem::AssocType(b) if b.generic_params.is_none() => {
                    Some((b.name.clone(), self.lower_type_expr(&b.ty, &impl_gp_names)))
                }
                _ => None,
            })
            .collect();
        self.errors.truncate(errors);
        self.warnings.truncate(warnings);
        if trait_name.is_none() {
            for i in &imp.items {
                if let ImplItem::Method(f) = i {
                    if let Some(sp) = &f.self_param {
                        self.env
                            .inherent_self_params
                            .entry((type_name.clone(), f.name.clone()))
                            .or_insert_with(|| sp.clone());
                    }
                }
            }
        }
        let info = ImplInfo {
            target_type: type_name,
            do_not_recommend: imp.do_not_recommend,
            target_args,
            trait_name,
            trait_args,
            target_generic_args,
            methods,
            generic_params: imp.generic_params.clone(),
            where_clause: imp.where_clause.clone(),
            target_span: Some(imp.target_type.span),
            assoc_fns: imp
                .items
                .iter()
                .filter_map(|i| match i {
                    ImplItem::Method(f) if f.self_param.is_none() => Some(f.name.clone()),
                    _ => None,
                })
                .collect(),
        };
        // On the MIR pipeline a library source re-states a baked stdlib
        // trait impl in Kāra (`impl Display for AllocError`); it replaces the
        // baked entry rather than making every call ambiguous. A program's
        // own impl of the same pair is not baked and is left alone. The
        // trait's arguments are part of the pair: `impl From[NetError] for
        // IoError` sits beside the baked `From` from `VarError`, it does not
        // replace it (B-2026-11-17-7).
        if self.library_methods_from_source && info.trait_name.is_some() {
            let source = trait_instance_source(&info);
            if let Some(i) = self.env.impls.iter().enumerate().position(|(i, e)| {
                self.baked_impls.contains(&i)
                    && e.trait_name == info.trait_name
                    && e.target_type == info.target_type
                    && e.target_args == info.target_args
                    && trait_instance_source(e) == source
            }) {
                self.env.impls[i] = info;
                self.env.impl_own_assoc_types.insert(i, own_assoc);
                self.impl_self_types.insert(i, lowered_target);
                return;
            }
        }
        let i = self.env.add_impl(info);
        if !own_assoc.is_empty() {
            self.env.impl_own_assoc_types.insert(i, own_assoc);
        }
        self.impl_self_types.insert(i, lowered_target);
    }

    /// A blanket impl over its own parameter (`impl[T: Display] Tr for T`)
    /// overlaps every other impl of its trait whose `Self` could meet its
    /// bounds: `impl Tr for i64` beside it is a second impl for `i64`, and
    /// letting the concrete one win is the specialization design.md rules
    /// out (§ Coherence, § No specialization; B-2026-11-17-17). The
    /// name-keyed check in `env_add_impl` never compares the two, since the
    /// blanket registers under its parameter's name. Two blankets of one
    /// trait always overlap, their bounds ignored. A `Self` that cannot meet
    /// the blanket's bounds (`Vec[T]` against the library's `impl[I:
    /// Iterator] IntoIterator for I`) is disjoint from it, as in Rust; that
    /// is the reading that lets a collection implement `IntoIterator` at all.
    ///
    /// Runs once every impl is registered, so the answer does not depend on
    /// the order impls appear in: `impl Display for S` written after `impl
    /// Tr for S` still makes `S` meet the blanket's `T: Display`. Reported
    /// at the program's impl of the pair (the later one when both are the
    /// program's); two library impls are the library's business.
    pub(super) fn reject_blanket_impl_overlaps(&mut self) {
        let library_start = self.program.library_start.unwrap_or(usize::MAX);
        let is_program = |c: &Self, i: usize| {
            !c.baked_impls.contains(&i)
                && c.env.impls[i]
                    .target_span
                    .is_some_and(|s| s.offset < library_start)
        };
        let blanket_param = |imp: &ImplInfo| -> Option<String> {
            imp.trait_name.as_ref()?;
            let gp = imp.generic_params.as_ref()?;
            gp.params
                .iter()
                .any(|p| p.name == imp.target_type)
                .then(|| imp.target_type.clone())
        };
        let mut reports: Vec<(crate::token::Span, String)> = Vec::new();
        let mut reported: HashSet<usize> = HashSet::new();
        for b in 0..self.env.impls.len() {
            let Some(param) = blanket_param(&self.env.impls[b]) else {
                continue;
            };
            for o in 0..self.env.impls.len() {
                if o == b || reported.contains(&o) || reported.contains(&b) {
                    continue;
                }
                let (bi, oi) = (&self.env.impls[b], &self.env.impls[o]);
                if oi.trait_name != bi.trait_name {
                    continue;
                }
                let (b_prog, o_prog) = (is_program(self, b), is_program(self, o));
                if !b_prog && !o_prog {
                    continue;
                }
                let other_blanket = blanket_param(oi).is_some();
                // Two blankets are visited twice; take the pair once.
                if other_blanket && o < b {
                    continue;
                }
                // `From[A]` and `From[B]` are two traits.
                let params_of = |imp: &ImplInfo| -> Vec<String> {
                    imp.generic_params
                        .as_ref()
                        .map(|gp| gp.params.iter().map(|p| p.name.clone()).collect())
                        .unwrap_or_default()
                };
                let (bp, op) = (params_of(bi), params_of(oi));
                if bi.trait_args.len() == oi.trait_args.len()
                    && !bi
                        .trait_args
                        .iter()
                        .zip(&oi.trait_args)
                        .all(|(x, y)| types_could_unify(x, y, &bp, &op))
                {
                    continue;
                }
                let self_ty = if other_blanket {
                    Type::TypeParam(oi.target_type.clone())
                } else {
                    match self.impl_self_types.get(&o) {
                        Some(t) => t.clone(),
                        None => continue,
                    }
                };
                if !other_blanket && !self.env.blanket_bounds_hold(bi, &param, &self_ty) {
                    continue;
                }
                // The impl at fault: the program's, the later when both are.
                let (bspan, ospan) = (bi.target_span, oi.target_span);
                let blame_other = match (b_prog, o_prog) {
                    (true, true) => match (bspan, ospan) {
                        (Some(x), Some(y)) => y.offset > x.offset,
                        _ => true,
                    },
                    (_, o_prog) => o_prog,
                };
                let (at, span) = if blame_other { (o, ospan) } else { (b, bspan) };
                let Some(span) = span else { continue };
                let tr = bi.trait_name.clone().unwrap_or_default();
                let bounds = blanket_bounds_display(bi, &param);
                let shown = if other_blanket {
                    format!(
                        "two blanket impls of `{tr}` overlap: each covers every type its \
                         bounds admit, and their bounds are ignored when deciding overlap"
                    )
                } else {
                    let ty = type_display(&self_ty);
                    format!(
                        "conflicting impl: `impl[{param}{bounds}] {tr} for {param}` already \
                         covers `{ty}`, which meets its bounds, so `impl {tr} for {ty}` is a \
                         second impl of `{tr}` for `{ty}`. A type implements a trait once and \
                         no most-specific impl wins (design.md § Coherence, § No \
                         specialization); remove one, or narrow the blanket's bounds so \
                         `{ty}` does not meet them"
                    )
                };
                reported.insert(at);
                reports.push((span, shown));
            }
        }
        for (span, message) in reports {
            self.type_error(message, span, TypeErrorKind::ConflictingImpl);
        }
    }

    /// Theme-4 overlap detection. Returns `Some(..)` iff registering an impl
    /// with `(trait_name, target_type, target_args, new_methods)` would
    /// conflict with an already-registered impl on the same
    /// `(trait_name, target_type)` pair under the v1 rule: generic-on-name
    /// (`target_args.is_empty()`) cannot coexist with any specialized variant,
    /// and two specialized variants cannot vector-equal on `target_args`.
    /// Exception (S6c-12 final): an *inherent* specialized impl that only adds
    /// new method names is admitted (`ImplOverlap::MethodRedefinition` names
    /// the offending methods when it does redefine one). Anything else
    /// (different concrete instantiations, different traits) is fine.
    fn impl_overlap_conflict(
        &self,
        trait_name: &Option<String>,
        target_type: &str,
        target_args: &[Type],
        trait_args: &[Type],
        (written, params): (&[Type], &[String]),
        // The new impl's methods, and which registered impls to compare
        // it with.
        (new_methods, only): (&HashMap<String, FunctionSig>, &dyn Fn(usize) -> bool),
    ) -> Option<(ImplOverlap, usize)> {
        for (i, existing) in self.env.impls.iter().enumerate() {
            if existing.trait_name != *trait_name || existing.target_type != target_type || !only(i)
            {
                continue;
            }
            // Two impls overlap only when their headers unify (design.md
            // § Coherence): `W[A[T]]` and `W[B[T]]` name one type each and
            // never the same one, though both are generic over `W`'s name
            // (B-2026-11-06-6). So do `W[A[T]]` and `W[B[i64]]`. Inherent
            // impls keep the name rule below: their methods are called by
            // `Type.method`, which one disjoint pair would name twice.
            if trait_name.is_some() && !headers_unify(existing, written, params) {
                continue;
            }
            // Two trait impls on the same header: both generic over the
            // target's name (`impl T for S`, `impl[X: Eq] T for B[X]`) or
            // both on the same concrete arguments, with the same trait
            // arguments. A library source re-stating a baked impl replaces
            // it instead (`env_add_impl`).
            // `From` and `TryFrom` take their source from the method rather
            // than a trait argument (`impl From for Out { fn from(a: A) }`),
            // so their impls are told apart by that parameter.
            let source_differs = match trait_name.as_deref() {
                Some(t @ ("From" | "TryFrom")) if trait_args.is_empty() => {
                    let m = if t == "From" { "from" } else { "try_from" };
                    let src = |ms: &HashMap<String, FunctionSig>| {
                        ms.get(m).and_then(|f| f.params.first().cloned())
                    };
                    let (a, b) = (src(&existing.methods), src(new_methods));
                    a.is_none() || b.is_none() || a != b
                }
                _ => false,
            };
            if trait_name.is_some()
                && !source_differs
                && existing.target_args == target_args
                && existing.trait_args == trait_args
                && !(self.library_methods_from_source
                    && self.baked_impls.contains(&i)
                    && !self.overlap_from_program)
            {
                let assoc = self
                    .env
                    .impl_own_assoc_types
                    .get(&i)
                    .cloned()
                    .unwrap_or_default();
                return Some((ImplOverlap::Duplicate(assoc), i));
            }
            let existing_empty = existing.target_args.is_empty();
            let new_empty = target_args.is_empty();
            // Two trait impls for one type whose trait arguments differ as
            // written but unify, together with the targets (`impl[R]
            // Mul2[R] for i64` and `impl Mul2[Col] for i64`): one header
            // covers the other's (design.md § Coherence, B-2026-11-24-18).
            let trait_args_unify = trait_name.is_some()
                && !source_differs
                && existing_empty
                && new_empty
                && existing.trait_args != trait_args
                && existing.trait_args.len() == trait_args.len()
                && impl_headers_unify_jointly(existing, (written, trait_args), params);
            let overlaps = if trait_args_unify {
                true
            } else if existing_empty != new_empty {
                // generic-on-name + specialized
                true
            } else {
                // two specialized impls on the same concrete instantiation
                !existing_empty && existing.target_args == target_args
            };
            if !overlaps {
                continue;
            }
            // Method-granular overlap admission (S6c-12 final): an *inherent*
            // specialized impl (`impl Column[i64] { .. }`, `trait_name == None`)
            // is admitted to coexist with a generic-on-name inherent impl
            // (`impl[T] Column[T] { .. }`, e.g. the baked container methods) as
            // long as it only ADDS new method names. Every method still has
            // exactly one definition for a given concrete type, so this is not
            // specialization — it sidesteps the soundness potholes the v1
            // whole-impl rejection guards against (see design.md § generic-vs-
            // specialized, phase-4-interpreter.md `impl Option[Ordering]`).
            //
            // A *trait* impl is a whole-trait commitment; two overlapping trait
            // impls are a coherence violation regardless of method names, so the
            // v1 rejection is kept unchanged for `trait_name.is_some()`.
            if trait_name.is_none() {
                let mut clashing: Vec<String> = new_methods
                    .keys()
                    .filter(|k| existing.methods.contains_key(*k))
                    .cloned()
                    .collect();
                if clashing.is_empty() {
                    // Adds only new method names — no method defined twice. Admit.
                    continue;
                }
                clashing.sort();
                return Some((ImplOverlap::MethodRedefinition(clashing), i));
            }
            return Some((ImplOverlap::WholeImpl, i));
        }
        None
    }

    /// Whether a type named `name` is declared by the program (or a package
    /// it depends on), not by the library: a builtin, or an item past
    /// `library_start`, is the library's.
    pub(super) fn program_declares_type(&self, name: &str) -> bool {
        let library = self.program.library_start.unwrap_or(usize::MAX);
        self.program.items.iter().any(|item| {
            let (n, span) = match item {
                Item::StructDef(s) => (s.name.as_str(), s.span),
                Item::EnumDef(e) => (e.name.as_str(), e.span),
                Item::UnionDef(u) => (u.name.as_str(), u.span),
                Item::DistinctType(d) => (d.name.as_str(), d.span),
                Item::TypeAlias(a) => (a.name.as_str(), a.span),
                _ => return false,
            };
            n == name && span.offset < library
        })
    }

    /// Whether a baked impl of `trait_name` for this target already stands:
    /// the one a library source's restatement duplicates.
    fn restates_baked(
        &self,
        trait_name: &Option<String>,
        target_type: &str,
        target_args: &[Type],
        trait_args: &[Type],
    ) -> bool {
        self.env.impls.iter().enumerate().any(|(i, e)| {
            self.baked_impls.contains(&i)
                && e.trait_name == *trait_name
                && e.target_type == target_type
                && e.target_args == target_args
                && e.trait_args == trait_args
        })
    }

    /// Register a built-in stdlib impl programmatically (no AST source).
    /// Used by `register_stdlib_impls` to seed primitive operator impls.
    /// Compiler-internal stdlib impls are unconditional and registered
    /// with empty `target_args` (generic-on-name) so primitive operator
    /// dispatch (`1 + 2` etc.) continues to apply uniformly.
    #[allow(dead_code)]
    fn register_builtin_impl(
        &mut self,
        trait_name: &str,
        target_type: &str,
        methods: Vec<(&str, FunctionSig)>,
    ) {
        let methods = methods
            .into_iter()
            .map(|(n, sig)| (n.to_string(), sig))
            .collect();
        self.env.add_impl(ImplInfo {
            target_type: target_type.to_string(),
            do_not_recommend: false,
            target_args: Vec::new(),
            trait_name: Some(trait_name.to_string()),
            trait_args: Vec::new(),
            target_generic_args: Vec::new(),
            methods,
            // Compiler-internal stdlib impls are unconditional —
            // primitive operator dispatch isn't generic over a bound.
            generic_params: None,
            where_clause: None,
            // Compiler-internal: no source impl block, so nothing to
            // disambiguate and no span to key it by.
            target_span: None,
            assoc_fns: Default::default(),
        });
    }

    fn env_add_const(&mut self, c: &ConstDecl) {
        let ty = self.lower_type_expr(&c.ty, &[]);
        self.env.constants.insert(c.name.clone(), ty);
    }

    /// Slice 5 of design.md § Module-Level Bindings. Module bindings
    /// participate in identifier resolution through the same
    /// `env.constants` map that `Item::ConstDecl` populates (slice 3
    /// already registered them in the resolver's Const-class
    /// namespace). When the binding carries an explicit `: TYPE`
    /// annotation the declared type lowers here; when it does not,
    /// the inference is deferred to the pass-2 `check_module_binding`
    /// step, which calls `infer_expr` on the value and inserts the
    /// inferred type at that point.
    fn env_add_module_binding(&mut self, b: &ModuleBinding) {
        if let Some(ref ty_expr) = b.ty {
            let ty = self.lower_type_expr(ty_expr, &[]);
            self.env.constants.insert(b.name.clone(), ty);
        }
    }

    fn env_add_trait(&mut self, t: &TraitDef) {
        let assoc_type_decls: Vec<crate::ast::AssocTypeDecl> = t
            .items
            .iter()
            .filter_map(|item| match item {
                TraitItem::AssocType(decl) => Some((**decl).clone()),
                _ => None,
            })
            .collect();
        let assoc_types: Vec<String> = assoc_type_decls.iter().map(|d| d.name.clone()).collect();
        let supertraits: Vec<String> = t
            .supertraits
            .iter()
            .map(|b| b.path.last().cloned().unwrap_or_default())
            .collect();
        let generic_param_names: Vec<String> = t
            .generic_params
            .as_ref()
            .map(|gp| gp.params.iter().map(|p| p.name.clone()).collect())
            .unwrap_or_default();
        self.env.traits.insert(
            t.name.clone(),
            TraitInfo {
                assoc_types,
                assoc_type_decls,
                supertraits,
                generic_param_names,
                on_unimplemented: t.on_unimplemented.clone(),
            },
        );
    }

    fn env_add_trait_alias(&mut self, t: &TraitAliasDef) {
        // v1 stub registration — record the name so use sites can emit
        // `E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET`. Bound substitution + the
        // matching `TraitInfo` shape land in P1.
        self.env.trait_aliases.insert(t.name.clone());
    }

    fn env_add_marker_trait(&mut self, t: &MarkerTraitDef) {
        // Register in `traits` so bound resolution treats the marker
        // identically to an ordinary trait. The companion entry in
        // `marker_traits` records the marker-ness for impl-body checks.
        let supertraits: Vec<String> = t
            .supertraits
            .iter()
            .map(|b| b.path.last().cloned().unwrap_or_default())
            .collect();
        self.env.traits.insert(
            t.name.clone(),
            TraitInfo {
                assoc_types: Vec::new(),
                assoc_type_decls: Vec::new(),
                supertraits,
                generic_param_names: Vec::new(),
                on_unimplemented: None,
            },
        );
        self.env.marker_traits.insert(t.name.clone());
    }

    fn env_add_type_alias(&mut self, t: &TypeAliasDef) {
        let gp = Self::generic_param_names(&t.generic_params);
        // Inside its own right-hand side the alias's name means the type
        // outside it (`type Result[T] = Result[T, DbError]`, design.md
        // § Type aliases), so an earlier registration of it is out of sight.
        let own = self.env.type_aliases.remove(&t.name);
        let own_params = self.env.type_alias_params.remove(&t.name);
        let mut ty = self.lower_type_expr(&t.ty, &gp);
        if let Some(o) = own {
            self.env.type_aliases.insert(t.name.clone(), o);
        }
        if let Some(o) = own_params {
            self.env.type_alias_params.insert(t.name.clone(), o);
        }
        // `impl Trait` slice 6 — propagate the TAIT alias name into
        // the lowered `Type::Existential` when the alias RHS is
        // `type X = impl Trait;`. The marker drives the slice-6
        // `E_TAIT_NOT_IMPLEMENTED_YET` diagnostic at witness-required
        // use sites; without it the existential would be
        // indistinguishable from a return-position one (slice 3) and
        // the user would get a generic "no method found" / opacity
        // diagnostic instead of the TAIT-specific stub.
        if matches!(t.ty.kind, TypeKind::ImplTrait { .. }) {
            if let Type::Existential {
                ref mut tait_alias, ..
            } = ty
            {
                *tait_alias = Some(t.name.clone());
            }
        }
        // Refinement type (`type Name = Base where <pred>`). Previously the
        // predicate was dropped on the floor and the alias lowered to its
        // transparent base, so `Positive` was indistinguishable from `i64`.
        // Step 1 (phase-9 line 25): validate the predicate against the
        // allowed constraint language and, on success, wrap the base in a
        // `Type::Refinement` so the nominal identity survives inference. The
        // predicate is stashed in `refinement_predicates` (not embedded in
        // the `Type`) for the later elision / `try_from` / `as` steps.
        if let Some(pred) = &t.refinement {
            match validate_refinement_predicate(pred) {
                Ok(()) => {
                    self.env
                        .refinement_predicates
                        .insert(t.name.clone(), RefinementPred { expr: pred.clone() });
                    let base_ty = ty.clone();
                    let refined = Type::Refinement {
                        name: t.name.clone(),
                        base: Box::new(base_ty.clone()),
                    };
                    // Synthetic `impl TryFrom[base] for Name` — the
                    // construction path for refined values (design.md §
                    // Refinement Types: "Refinement types use TryFrom").
                    // `Name.try_from(base) -> Result[Name, String]`; the
                    // `Err` arm carries the predicate-failure message at
                    // runtime. Registered directly (not via `env_add_impl`)
                    // because it has no AST body — the runtime predicate
                    // check is emitted by codegen / the interpreter, not
                    // from a user-written method, so the coherence-checked
                    // user-impl registration path does not apply.
                    let mut methods = HashMap::new();
                    methods.insert(
                        "try_from".to_string(),
                        FunctionSig {
                            // A generic refinement's `try_from` is generic in
                            // the alias's parameters, so `NonEmpty.try_from(v)`
                            // of a `Vec[i64]` makes a `NonEmpty` over
                            // `Vec[i64]`, not over `Vec[T]` (B-2026-10-31-14).
                            generic_params: t
                                .generic_params
                                .as_ref()
                                .map(|gp| {
                                    gp.params
                                        .iter()
                                        .filter(|p| !p.is_const)
                                        .map(|p| p.name.clone())
                                        .collect()
                                })
                                .unwrap_or_default(),
                            param_names: vec![Some("value".to_string())],
                            params: vec![base_ty],
                            return_type: Type::Named {
                                name: "Result".to_string(),
                                args: vec![refined.clone(), Type::Str],
                            },
                            where_clause: None,
                        },
                    );
                    self.env.add_impl(ImplInfo {
                        target_type: t.name.clone(),
                        do_not_recommend: false,
                        target_args: Vec::new(),
                        trait_name: Some("TryFrom".to_string()),
                        trait_args: Vec::new(),
                        target_generic_args: Vec::new(),
                        methods,
                        generic_params: None,
                        where_clause: None,
                        // Synthesized `TryFrom` impl — no source impl block.
                        target_span: None,
                        assoc_fns: Default::default(),
                    });
                    ty = refined;
                }
                Err((msg, span)) => {
                    // Leave `ty` as the transparent base — building a nominal
                    // identity on an invalid predicate would only cascade
                    // confusing downstream errors.
                    self.type_error(msg, span, TypeErrorKind::InvalidRefinementPredicate);
                }
            }
        }
        self.env.type_aliases.insert(t.name.clone(), ty);
        // Record the alias's generic parameters so use sites can substitute
        // the supplied args into the body, arity-check, and enforce the
        // declared bounds (design.md § Type Aliases). Only generic aliases
        // get an entry — a non-generic `type UserId = i64` keeps the
        // transparent-resolution fast path in `lower_path_type`.
        if let Some(gp) = &t.generic_params {
            if !gp.params.is_empty() {
                self.env
                    .type_alias_params
                    .insert(t.name.clone(), gp.clone());
            }
        }
    }

    fn env_add_distinct_type(&mut self, d: &crate::ast::DistinctTypeDef) {
        let derived = extract_derived_traits(&d.attributes);
        self.env
            .distinct_types
            .insert(d.name.clone(), derived.into_iter().collect());
        // Record the lowered base type so the `Name(value)` constructor,
        // `.raw()`, and the no-deref method rule can recover it (the distinct
        // type itself flows as a nominal `Type::Named { name }`). v1 handles
        // non-generic distinct types; a base referencing the decl's own
        // generic params lowers with them in scope but the constructor /
        // `.raw()` surface treats the head name non-generically.
        let generics = Self::generic_param_names(&d.generic_params);
        let base = self.lower_type_expr(&d.base_type, &generics);
        self.env.distinct_bases.insert(d.name.clone(), base.clone());
        if !generics.is_empty() {
            self.env
                .distinct_params
                .insert(d.name.clone(), generics.clone());
        }

        // Combined form: `distinct type T = Base where <pred>` layers a
        // refinement predicate over the distinct wrapper (design.md
        // § Distinct Types — "Construction semantics"). Validate the
        // predicate against the allowed constraint language and, on success,
        // store it in `refinement_predicates` (keyed by the distinct name) so
        // the `T(value)` constructor enforces it — compile-time for a
        // const-evaluable argument, runtime assertion otherwise — and
        // register the synthetic `T.try_from(value) -> Result[T, String]`.
        // Unlike a plain refinement, the *result* type is the nominal
        // `Type::Named { T }`, not a `Type::Refinement`: the distinct
        // identity (no widening to base) is preserved, the predicate is the
        // construction-time guarantee.
        if let Some(pred) = &d.refinement {
            match validate_refinement_predicate(pred) {
                Ok(()) => {
                    self.env
                        .refinement_predicates
                        .insert(d.name.clone(), RefinementPred { expr: pred.clone() });
                    let distinct_ty = Type::Named {
                        name: d.name.clone(),
                        args: Vec::new(),
                    };
                    let mut methods = HashMap::new();
                    methods.insert(
                        "try_from".to_string(),
                        FunctionSig {
                            generic_params: Vec::new(),
                            param_names: vec![Some("value".to_string())],
                            params: vec![base],
                            return_type: Type::Named {
                                name: "Result".to_string(),
                                args: vec![distinct_ty, Type::Str],
                            },
                            where_clause: None,
                        },
                    );
                    self.env.add_impl(ImplInfo {
                        target_type: d.name.clone(),
                        do_not_recommend: false,
                        target_args: Vec::new(),
                        trait_name: Some("TryFrom".to_string()),
                        trait_args: Vec::new(),
                        target_generic_args: Vec::new(),
                        methods,
                        generic_params: None,
                        where_clause: None,
                        // Synthesized `TryFrom` impl — no source impl block.
                        target_span: None,
                        assoc_fns: Default::default(),
                    });
                }
                Err((msg, span)) => {
                    self.type_error(msg, span, TypeErrorKind::InvalidRefinementPredicate);
                }
            }
        }
    }

    fn env_add_opaque_foreign_type(&mut self, o: &crate::ast::OpaqueTypeDecl) {
        // Register the name so downstream type-resolution sees the
        // identifier as a known type (not an unknown-symbol error). Slice
        // 1b's use-site precision diagnostics (`E_OPAQUE_TYPE_REQUIRES_INDIRECTION`,
        // `E_OPAQUE_TYPE_NO_FIELDS`, `E_OPAQUE_TYPE_NO_INHERENT_OR_TRAIT_IMPLS`)
        // consult this set at `lower_type_expr_inner`, `infer_field_access`,
        // and `env_add_impl` respectively. The fourth code from
        // `design.md § Opaque Foreign Types` —
        // `E_OPAQUE_TYPE_NO_KNOWN_SIZE` (`size_of[Foo]()` /
        // `align_of[Foo]()`) — lands with the `offset_of[T](field)`
        // intrinsic family per `design.md § Field Offsets`; the
        // intrinsic surface does not exist in user code today.
        self.env.opaque_foreign_types.insert(o.name.clone());
        // B-2026-11-25-13 — design.md §15 (6813): a derive is a trait impl,
        // and an opaque type takes none.
        for attr in o.attributes.iter().filter(|a| a.is_bare("derive")) {
            let name = &o.name;
            self.type_error(
                format!(
                    "error[E_OPAQUE_TYPE_NO_INHERENT_OR_TRAIT_IMPLS]: cannot write \
                     `#[derive(..)]` on opaque foreign type '{name}': a derive is a \
                     trait implementation, and an opaque type has no Kāra-visible methods \
                     or trait implementations. Wrap '{name}' in a Kāra-side newtype (e.g. \
                     `shared struct {name}Handle {{ p: ref {name} }}`) and derive or impl \
                     on the wrapper instead"
                ),
                attr.span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    fn env_add_extern_function(&mut self, e: &ExternFunction) {
        let param_names: Vec<Option<String>> = e
            .params
            .iter()
            .map(|p| p.name().map(|s| s.to_string()))
            .collect();
        let params: Vec<Type> = e
            .params
            .iter()
            .map(|p| self.lower_type_expr(&p.ty, &[]))
            .collect();
        let return_type = e
            .return_type
            .as_ref()
            .map(|t| self.lower_type_expr(t, &[]))
            .unwrap_or(Type::Unit);
        self.env.functions.insert(
            e.name.clone(),
            FunctionSig {
                generic_params: Vec::new(),
                param_names,
                params,
                return_type,
                where_clause: None,
            },
        );
    }
}

/// Validate a refinement `where` predicate against the allowed constraint
/// language (design.md § Refinement Types > "Refinement constraint
/// language"). Returns `Err((message, span))` at the first disallowed
/// construct; `Ok(())` when the whole expression is a pure predicate over
/// `self`, its fields, zero-arg `self` methods, constant leaves, and
/// arithmetic / bitwise / comparison / boolean operators.
///
/// Step 1 validates *structure* only. It rejects method calls with
/// arguments, free-function calls, and any control-flow / block / closure
/// shape, but it does **not** yet verify that a zero-arg `self.method()`
/// is effect-free or that field / method receivers are rooted at `self` —
/// those are the effect-checker's and a later step's concern. Const-ness
/// of bare identifier / path leaves is likewise deferred.
fn validate_refinement_predicate(expr: &Expr) -> Result<(), (String, crate::token::Span)> {
    const PREFIX: &str = "error[E_INVALID_REFINEMENT_PREDICATE]:";
    match &expr.kind {
        // `self` and constant leaves.
        ExprKind::SelfValue
        | ExprKind::Integer(..)
        | ExprKind::Float(..)
        | ExprKind::Bool(_)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_) | ExprKind::ByteStringLit(_)
        | ExprKind::StringLit(_)
        // A bare identifier is treated as a module-level constant
        // reference (`MAX`). Whether the name actually resolves to a
        // `const` is left to ordinary name resolution; the grammar only
        // requires that it *shape* like a constant leaf here.
        | ExprKind::Identifier(_) => Ok(()),
        // A qualified constant path (`module.MAX`). Generic arguments on
        // the path are never a constant leaf — reject them.
        ExprKind::Path { generic_args, .. } => {
            if generic_args.is_some() {
                Err((
                    format!(
                        "{PREFIX} generic arguments are not allowed in a refinement \
                         predicate — reference a plain constant"
                    ),
                    expr.span,
                ))
            } else {
                Ok(())
            }
        }
        // Arithmetic / bitwise / comparison / boolean operators. Range
        // operators (`..`, `..=`) are not predicates and fall through to
        // the rejection arm below.
        ExprKind::Binary { op, left, right } => {
            if refinement_binop_allowed(op) {
                validate_refinement_predicate(left)?;
                validate_refinement_predicate(right)
            } else {
                Err((
                    format!(
                        "{PREFIX} operator `{}` is not allowed in a refinement \
                         predicate",
                        super::const_eval::binop_glyph(op)
                    ),
                    expr.span,
                ))
            }
        }
        // `not e`, `-e`, `~e`. Dereference (`*e`) is not a pure predicate.
        ExprKind::Unary { op, operand } => match op {
            UnaryOp::Not | UnaryOp::Neg | UnaryOp::BitNot => {
                validate_refinement_predicate(operand)
            }
            UnaryOp::Deref => Err((
                format!("{PREFIX} dereference (`*`) is not allowed in a refinement predicate"),
                expr.span,
            )),
            UnaryOp::Ref | UnaryOp::MutRef => Err((
                format!("{PREFIX} borrow (`ref`) is not allowed in a refinement predicate"),
                expr.span,
            )),
        },
        // `self.field` — and nested field chains rooted at an allowed
        // sub-expression (`self.lo`, `self.inner.x`).
        ExprKind::FieldAccess { object, .. } => validate_refinement_predicate(object),
        // Zero-argument method call on an allowed receiver (`self.len()`,
        // `self.is_empty()`). Arguments and turbofish are disallowed per
        // design.md ("Method calls with arguments ... is disallowed").
        ExprKind::MethodCall {
            object,
            method,
            turbofish,
            args,
            ..
        } => {
            if !args.is_empty() {
                Err((
                    format!(
                        "{PREFIX} method call `{method}(...)` with arguments is not \
                         allowed in a refinement predicate — only zero-argument \
                         methods on `self` (e.g. `self.len()`) are permitted"
                    ),
                    expr.span,
                ))
            } else if turbofish.is_some() {
                Err((
                    format!(
                        "{PREFIX} generic arguments on method `{method}` are not \
                         allowed in a refinement predicate"
                    ),
                    expr.span,
                ))
            } else {
                validate_refinement_predicate(object)
            }
        }
        // Free-function call (`hash(self)`) — disallowed.
        ExprKind::Call { .. } => Err((
            format!(
                "{PREFIX} function calls are not allowed in a refinement predicate — \
                 only zero-argument methods on `self` are permitted"
            ),
            expr.span,
        )),
        _ => Err((
            format!(
                "{PREFIX} this expression is not allowed in a refinement predicate — \
                 predicates must be pure expressions over `self`, its fields, \
                 zero-argument `self` methods, constants, and arithmetic / \
                 comparison / boolean operators"
            ),
            expr.span,
        )),
    }
}

/// Operators permitted inside a refinement predicate: arithmetic, bitwise,
/// comparison, and the `and` / `or` boolean combinators. Range operators
/// are excluded — a range is not a boolean predicate.
fn refinement_binop_allowed(op: &BinOp) -> bool {
    matches!(
        op,
        BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Mod
            | BinOp::Eq
            | BinOp::NotEq
            | BinOp::Lt
            | BinOp::LtEq
            | BinOp::Gt
            | BinOp::GtEq
            | BinOp::And
            | BinOp::Or
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor
            | BinOp::Shl
            | BinOp::Shr
    )
}

/// Resolve the concrete provider-type name of a `with_provider` provider
/// argument during the override pre-scan: a struct literal gives its
/// type directly; an identifier resolves through the in-scope `let p =
/// <provider>` bindings; a constructor call (`makeFoo()` / `Type.new()`)
/// resolves through the declared-return-type map. Mirrors codegen's
/// `ambient_provider_type` — other shapes return `None` and the
/// resource stays on the permissive fallthrough.
fn provider_type_name(
    expr: &Expr,
    bindings: &HashMap<String, String>,
    ctor_returns: &HashMap<String, String>,
) -> Option<String> {
    match &expr.kind {
        ExprKind::StructLiteral { path, .. } => path.last().cloned(),
        ExprKind::Identifier(n) => bindings.get(n).cloned(),
        ExprKind::Call { callee, .. } => {
            ctor_call_key(callee).and_then(|k| ctor_returns.get(&k).cloned())
        }
        _ => None,
    }
}

/// Callee → constructor key for [`provider_type_name`]'s call arm: a
/// bare `Identifier(name)` keys as `"name"` (free fn); a two-segment
/// `Path([Type, method])` keys as `"Type.method"` (associated fn).
fn ctor_call_key(callee: &Expr) -> Option<String> {
    match &callee.kind {
        ExprKind::Identifier(n) => Some(n.clone()),
        ExprKind::Path { segments, .. } if segments.len() == 2 => {
            Some(format!("{}.{}", segments[0], segments[1]))
        }
        _ => None,
    }
}

/// Map every free function and inherent (non-trait) impl method to the
/// name of its declared return type, when that return type is a plain
/// named type. Keyed `"name"` / `"Type.method"` — the keyspace
/// [`ctor_call_key`] produces. Mirrors codegen's
/// `collect_ctor_return_types`.
fn collect_ctor_return_type_names(items: &[Item]) -> HashMap<String, String> {
    fn named_return(te: &TypeExpr) -> Option<String> {
        match &te.kind {
            TypeKind::Path(p) => p.segments.last().cloned(),
            _ => None,
        }
    }
    let mut out: HashMap<String, String> = HashMap::new();
    for item in items {
        match item {
            Item::Function(f) => {
                if let Some(ret) = f.return_type.as_ref().and_then(named_return) {
                    out.insert(f.name.clone(), ret);
                }
            }
            Item::ImplBlock(imp) if imp.trait_name.is_none() => {
                let Some(target) = (match &imp.target_type.kind {
                    TypeKind::Path(p) => p.segments.last().cloned(),
                    _ => None,
                }) else {
                    continue;
                };
                for ii in &imp.items {
                    if let ImplItem::Method(m) = ii {
                        if let Some(ret) = m.return_type.as_ref().and_then(named_return) {
                            out.insert(format!("{target}.{}", m.name), ret);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Recognize the `with_provider[R](provider, closure)` call shape at AST
/// level for the override pre-scan. Sibling of codegen's
/// `match_with_provider_call` and the interpreter's
/// `match_with_provider`. Returns `(R, provider_expr, closure_expr)`
/// when the callee is `Index(Ident("with_provider") |
/// Path(["with_provider"]), R)` with exactly two args, else `None`.
fn match_with_provider_call_shape<'e>(
    callee: &'e Expr,
    args: &'e [CallArg],
) -> Option<(String, &'e Expr, &'e Expr)> {
    let ExprKind::Index { object, index } = &callee.kind else {
        return None;
    };
    let is_with_provider = match &object.kind {
        ExprKind::Identifier(n) => n == "with_provider",
        ExprKind::Path { segments, .. } => segments.as_slice() == ["with_provider"],
        _ => false,
    };
    if !is_with_provider {
        return None;
    }
    let resource = match &index.kind {
        ExprKind::Identifier(n) => n.clone(),
        ExprKind::Path { segments, .. } => segments.last().cloned()?,
        _ => return None,
    };
    if args.len() != 2 {
        return None;
    }
    Some((resource, &args[0].value, &args[1].value))
}

/// Collect the last-segment name of every `Path` type that appears in a type
/// expression, descending through tuples, arrays, pointers, references,
/// slices, weak refs, function types, and generic arguments. Used to find the
/// types an imported aggregate's fields / variant payloads transitively
/// depend on (see [`super::TypeChecker::register_transitive_type_deps`]).
fn collect_type_names(ty: &TypeExpr, out: &mut Vec<String>) {
    match &ty.kind {
        TypeKind::Path(p) => {
            if let Some(last) = p.segments.last() {
                out.push(last.clone());
            }
            if let Some(args) = &p.generic_args {
                for a in args {
                    if let GenericArg::Type(t) = a {
                        collect_type_names(t, out);
                    }
                }
            }
        }
        TypeKind::Tuple(ts) => {
            for t in ts {
                collect_type_names(t, out);
            }
        }
        TypeKind::Array { element, .. } => collect_type_names(element, out),
        TypeKind::Pointer { inner, .. }
        | TypeKind::Ref(inner)
        | TypeKind::MutRef(inner)
        | TypeKind::MutSlice(inner)
        | TypeKind::Weak(inner) => collect_type_names(inner, out),
        TypeKind::FnType {
            params,
            return_type,
            ..
        } => {
            for p in params {
                collect_type_names(p, out);
            }
            if let Some(r) = return_type {
                collect_type_names(r, out);
            }
        }
        _ => {}
    }
}

fn struct_referenced_names(s: &StructDef) -> Vec<String> {
    let mut out = Vec::new();
    for f in &s.fields {
        collect_type_names(&f.ty, &mut out);
    }
    out
}

/// Type names an imported function's signature references, less its own
/// generic parameters.
fn fn_referenced_names(f: &Function) -> Vec<String> {
    let mut out = Vec::new();
    for p in &f.params {
        collect_type_names(&p.ty, &mut out);
    }
    if let Some(r) = &f.return_type {
        collect_type_names(r, &mut out);
    }
    let generics: Vec<&str> = f
        .generic_params
        .iter()
        .flat_map(|g| g.params.iter().map(|p| p.name.as_str()))
        .collect();
    out.retain(|n| !generics.contains(&n.as_str()));
    out
}

/// Type names referenced by a type alias's body — the alias twin of
/// [`struct_referenced_names`]. Used to register an imported alias's
/// transitive type dependencies from its DEFINING module (B-2026-07-29-25).
fn type_alias_referenced_names(t: &TypeAliasDef) -> Vec<String> {
    let mut out = Vec::new();
    collect_type_names(&t.ty, &mut out);
    out
}

fn enum_referenced_names(e: &EnumDef) -> Vec<String> {
    let mut out = Vec::new();
    for v in &e.variants {
        match &v.kind {
            VariantKind::Tuple(ts) => {
                for t in ts {
                    collect_type_names(t, &mut out);
                }
            }
            VariantKind::Struct(fs) => {
                for f in fs {
                    collect_type_names(&f.ty, &mut out);
                }
            }
            VariantKind::Unit => {}
        }
    }
    out
}

/// Resolve a type name as seen from *inside* `module_path` to the module that
/// defines it and its canonical name -- following that module's own imports of
/// any visibility, unlike `module::canonical_origin` which only walks `pub`
/// re-export chains. Returns `None` for primitives / generic params / names the
/// module neither defines nor imports. The `depth` guard bounds the walk over
/// the (acyclic, cycle-checked) module import graph.
fn resolve_type_origin_in_module(
    tree: &crate::module::ProgramTree,
    module_path: &[String],
    name: &str,
    depth: u32,
) -> Option<(Vec<String>, String)> {
    if depth > 64 {
        return None;
    }
    let mid = tree.graph.by_path.get::<[String]>(module_path).copied()?;
    let module = tree.module(mid);
    for it in &module.items {
        match it {
            Item::StructDef(s) if s.name == name => {
                return Some((module_path.to_vec(), name.to_string()));
            }
            Item::EnumDef(e) if e.name == name => {
                return Some((module_path.to_vec(), name.to_string()));
            }
            _ => {}
        }
    }
    for it in &module.items {
        if let Item::Import(imp) = it {
            for ii in &imp.items {
                let bound = ii.alias.as_deref().unwrap_or(&ii.name);
                if bound == name {
                    return resolve_type_origin_in_module(tree, &imp.path, &ii.name, depth + 1);
                }
            }
        }
    }
    None
}

/// Whether an impl written for `written` (generic over `params`) and the
/// registered `existing` could apply to one type: their targets' arguments
/// unify, each impl's own parameters standing for any type. Conservative:
/// a parameter used twice is not required to bind one type, and a form it
/// cannot compare (a projection) unifies, so a doubtful pair still overlaps.
/// Whether `a` (generic over `ours`) and `b` (generic over `theirs`) could
/// name one type: a parameter unifies with anything.
fn types_could_unify(a: &Type, b: &Type, ours: &[String], theirs: &[String]) -> bool {
    match (a, b) {
        (Type::TypeParam(p), _) if ours.contains(p) => true,
        (_, Type::TypeParam(p)) if theirs.contains(p) => true,
        (Type::Named { name: an, args: aa }, Type::Named { name: bn, args: ba }) => {
            an == bn
                && aa.len() == ba.len()
                && aa
                    .iter()
                    .zip(ba)
                    .all(|(x, y)| types_could_unify(x, y, ours, theirs))
        }
        (Type::Ref(x), Type::Ref(y))
        | (Type::MutRef(x), Type::MutRef(y))
        | (Type::Weak(x), Type::Weak(y)) => types_could_unify(x, y, ours, theirs),
        (Type::Tuple(xs), Type::Tuple(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys)
                    .all(|(x, y)| types_could_unify(x, y, ours, theirs))
        }
        (Type::Array { element: x, .. }, Type::Array { element: y, .. })
        | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => {
            types_could_unify(x, y, ours, theirs)
        }
        (Type::AssocProjection { .. }, _) | (_, Type::AssocProjection { .. }) => true,
        _ => a == b,
    }
}

/// `: Display + Clone` for a blanket impl's parameter, from its inline
/// bounds and its `where` clause; empty when it has none.
fn blanket_bounds_display(imp: &ImplInfo, param: &str) -> String {
    let mut names: Vec<String> = Vec::new();
    if let Some(gp) = &imp.generic_params {
        for p in gp.params.iter().filter(|p| p.name == param) {
            names.extend(p.bounds.iter().filter_map(|b| b.path.last().cloned()));
        }
    }
    if let Some(wc) = &imp.where_clause {
        for c in &wc.constraints {
            if let WhereConstraint::TypeBound {
                type_name, bounds, ..
            } = c
            {
                if type_name == param {
                    names.extend(bounds.iter().filter_map(|b| b.path.last().cloned()));
                }
            }
        }
    }
    if names.is_empty() {
        String::new()
    } else {
        format!(": {}", names.join(" + "))
    }
}

fn headers_unify(existing: &ImplInfo, written: &[Type], params: &[String]) -> bool {
    let theirs: Vec<&str> = existing
        .generic_params
        .iter()
        .flat_map(|gp| gp.params.iter().map(|p| p.name.as_str()))
        .collect();
    let ours: Vec<&str> = params.iter().map(String::as_str).collect();
    fn unify(a: &Type, b: &Type, theirs: &[&str], ours: &[&str]) -> bool {
        match (a, b) {
            (Type::TypeParam(p), _) if theirs.contains(&p.as_str()) => true,
            (_, Type::TypeParam(p)) if ours.contains(&p.as_str()) => true,
            (Type::Named { name: an, args: aa }, Type::Named { name: bn, args: ba }) => {
                an == bn
                    && aa.len() == ba.len()
                    && aa.iter().zip(ba).all(|(x, y)| unify(x, y, theirs, ours))
            }
            (Type::Ref(x), Type::Ref(y))
            | (Type::MutRef(x), Type::MutRef(y))
            | (Type::Weak(x), Type::Weak(y)) => unify(x, y, theirs, ours),
            (Type::Tuple(xs), Type::Tuple(ys)) => {
                xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| unify(x, y, theirs, ours))
            }
            (Type::Array { element: x, .. }, Type::Array { element: y, .. })
            | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => {
                unify(x, y, theirs, ours)
            }
            (Type::AssocProjection { .. }, _) | (_, Type::AssocProjection { .. }) => true,
            _ => a == b,
        }
    }
    let mine = &existing.target_generic_args;
    if mine.len() != written.len() {
        // Tuples of two arities are two types: `(A, B)` and `(A, B, C)`.
        return existing.target_type != "Tuple";
    }
    mine.iter()
        .zip(written)
        .all(|(a, b)| unify(a, b, &theirs, &ours))
}

/// Whether two impls' targets and trait arguments unify at once, each
/// impl's params free and bound consistently across both (`impl[R]
/// Mul2[R] for i64` and `impl Mul2[Col] for i64` do, at `R = Col`;
/// `impl[T] Ext[T] for V[T]` and `impl[U] Ext[ref U] for V[U]` do not,
/// as `T = U` and `T = ref U` cannot both hold). B-2026-11-24-18.
fn impl_headers_unify_jointly(
    existing: &ImplInfo,
    (written, trait_args): (&[Type], &[Type]),
    params: &[String],
) -> bool {
    let theirs: Vec<String> = existing
        .generic_params
        .iter()
        .flat_map(|gp| gp.params.iter().map(|p| p.name.clone()))
        .collect();
    // Each side's params as variables of their own.
    fn rename(t: &Type, params: &[String], tag: char) -> Type {
        match t {
            Type::TypeParam(p) if params.contains(p) => Type::TypeParam(format!("{tag}{p}")),
            Type::Named { name, args } => Type::Named {
                name: name.clone(),
                args: args.iter().map(|a| rename(a, params, tag)).collect(),
            },
            Type::Ref(i) => Type::Ref(Box::new(rename(i, params, tag))),
            Type::MutRef(i) => Type::MutRef(Box::new(rename(i, params, tag))),
            Type::Weak(i) => Type::Weak(Box::new(rename(i, params, tag))),
            Type::Tuple(ts) => Type::Tuple(ts.iter().map(|a| rename(a, params, tag)).collect()),
            Type::Array { element, size } => Type::Array {
                element: Box::new(rename(element, params, tag)),
                size: size.clone(),
            },
            Type::Slice { element, mutable } => Type::Slice {
                element: Box::new(rename(element, params, tag)),
                mutable: *mutable,
            },
            other => other.clone(),
        }
    }
    fn is_var(t: &Type) -> Option<&str> {
        match t {
            Type::TypeParam(p) if p.starts_with(['\u{1}', '\u{2}']) => Some(p),
            _ => None,
        }
    }
    fn walk(t: &Type, sub: &HashMap<String, Type>) -> Type {
        let mut t = t.clone();
        while let Some(v) = is_var(&t) {
            match sub.get(v) {
                Some(b) => t = b.clone(),
                None => break,
            }
        }
        t
    }
    fn unify(a: &Type, b: &Type, sub: &mut HashMap<String, Type>) -> bool {
        let (a, b) = (walk(a, sub), walk(b, sub));
        if a == b {
            return true;
        }
        // A variable never stands for a type that holds it: `T = ref T`
        // has no solution.
        fn occurs(v: &str, t: &Type, sub: &HashMap<String, Type>) -> bool {
            let t = walk(t, sub);
            match &t {
                Type::TypeParam(p) => p == v,
                Type::Named { args, .. } => args.iter().any(|a| occurs(v, a, sub)),
                Type::Ref(i) | Type::MutRef(i) | Type::Weak(i) => occurs(v, i, sub),
                Type::Tuple(ts) => ts.iter().any(|a| occurs(v, a, sub)),
                Type::Array { element, .. } | Type::Slice { element, .. } => {
                    occurs(v, element, sub)
                }
                _ => false,
            }
        }
        if let Some(v) = is_var(&a) {
            if occurs(v, &b, sub) {
                return false;
            }
            sub.insert(v.to_string(), b);
            return true;
        }
        if let Some(v) = is_var(&b) {
            if occurs(v, &a, sub) {
                return false;
            }
            sub.insert(v.to_string(), a);
            return true;
        }
        match (&a, &b) {
            (Type::Named { name: an, args: aa }, Type::Named { name: bn, args: ba }) => {
                an == bn && aa.len() == ba.len() && aa.iter().zip(ba).all(|(x, y)| unify(x, y, sub))
            }
            (Type::Ref(x), Type::Ref(y))
            | (Type::MutRef(x), Type::MutRef(y))
            | (Type::Weak(x), Type::Weak(y)) => unify(x, y, sub),
            (Type::Tuple(xs), Type::Tuple(ys)) => {
                xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| unify(x, y, sub))
            }
            (Type::Array { element: x, .. }, Type::Array { element: y, .. })
            | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => unify(x, y, sub),
            // A projection (`I.Item`) is decided by bounds, not here: it
            // may be anything.
            (Type::AssocProjection { .. }, _) | (_, Type::AssocProjection { .. }) => true,
            _ => false,
        }
    }
    let mut sub = HashMap::new();
    let mine = &existing.target_generic_args;
    if mine.len() == written.len()
        && !mine.iter().zip(written).all(|(a, b)| {
            unify(
                &rename(a, &theirs, '\u{1}'),
                &rename(b, params, '\u{2}'),
                &mut sub,
            )
        })
    {
        return false;
    }
    existing.trait_args.iter().zip(trait_args).all(|(a, b)| {
        unify(
            &rename(a, &theirs, '\u{1}'),
            &rename(b, params, '\u{2}'),
            &mut sub,
        )
    })
}

/// Which instance of its trait an impl is, beyond the trait and target
/// names: the trait's arguments, or for `From` / `TryFrom` the source type,
/// read from the method because the baked form leaves the trait bare
/// (`impl From for IoError { fn from(e: own VarError) }`). The method's
/// parameter is the same type under either spelling, so it is compared
/// even when the trait argument is written.
fn trait_instance_source(info: &ImplInfo) -> Vec<Type> {
    let method = match info.trait_name.as_deref() {
        Some("From") => "from",
        Some("TryFrom") => "try_from",
        _ => return info.trait_args.clone(),
    };
    match info.methods.get(method).and_then(|f| f.params.first()) {
        Some(p) => vec![p.clone()],
        None => info.trait_args.clone(),
    }
}
