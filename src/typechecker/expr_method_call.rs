//! Method-call typechecking dispatch.
//!
//! Houses the `infer_method_call` receiver-shape match and the trait-
//! dispatch arms it relies on: `find_trait_method`,
//! `dispatch_typeparam_receiver_method`, `dispatch_self_receiver_method`,
//! `try_dispatch_typeparam_assoc_fn`, `dispatch_trait_assoc_fn`, and the
//! `is_unresolvable_trait_assoc_fn` lookup used by call-position
//! diagnostics. This is the biggest sub-cluster of expression
//! inference.
//!
//! `infer_method_call` is a **first-match-wins chain** of receiver/method
//! guards, and it is being decomposed one family at a time into sibling
//! `method_*.rs` modules — see
//! [`docs/spikes/state-decomposition-codegen-methodcall.md`]. Each extracted
//! family is called from the exact position in the chain its blocks
//! occupied, so **both** the position of those calls and the block order
//! inside each extracted module are load-bearing. Already moved out:
//! `method_numeric.rs` (scalar primitives), `method_vec_mutation.rs`
//! (`Vec`/`VecDeque` mutators).
//!
//! Lives in a sibling `impl<'a> super::TypeChecker<'a>` block.

use crate::ast::*;

/// Every method name `infer_str_method` answers — the builtin `String` surface.
/// B-2026-08-12-32.
///
/// Exists so a user trait impl on `String` can be consulted for the names the
/// builtin surface does NOT have, while every name it DOES have keeps resolving
/// to the builtin. That ordering is what makes the fix purely additive: a
/// program compiling today resolves all of its String calls through this
/// surface and continues to, so a user impl that happens to define `len` cannot
/// hijack `s.len()`.
///
/// `test_string_builtin_surface_still_wins` guards the direction that matters:
/// every name here must still resolve to the builtin when a user impl defines
/// the same name. The opposite direction — the dispatcher answering a name
/// absent from this list — is not mechanically checked, and its cost is only
/// that such a name becomes shadowable by a user impl.
/// Every method name `infer_map_method` answers — the builtin `Map` surface.
/// B-2026-08-12-34, the `Map` peer of `STRING_BUILTIN_METHODS` and used the
/// same way: the impl table is consulted only for a name this list does not
/// contain, so a user impl cannot shadow `get`/`insert`/`len`.
/// Every method name `infer_set_method` answers — the builtin `Set` surface.
/// B-2026-08-12-34, the `Set` peer of `MAP_BUILTIN_METHODS`.
pub(crate) const SET_BUILTIN_METHODS: &[&str] = &[
    "clear",
    "contains",
    "difference",
    "insert",
    "intersection",
    "is_disjoint",
    "is_empty",
    "is_subset",
    "is_superset",
    "iter",
    "len",
    "remove",
    "reserve",
    "to_string",
    "union",
];

/// Every method name `infer_sorted_set_method` answers. Used like
/// `SET_BUILTIN_METHODS`: a user trait impl on `SortedSet` (the library's
/// `Serialize`) is consulted only for a name outside this list.
pub(crate) const SORTED_SET_BUILTIN_METHODS: &[&str] = &[
    "contains",
    "difference",
    "insert",
    "intersection",
    "is_disjoint",
    "is_empty",
    "is_subset",
    "is_superset",
    "len",
    "max",
    "min",
    "range",
    "range_inclusive",
    "remove",
    "union",
];

/// Every method name `infer_sorted_map_method` answers; the `SortedMap` peer
/// of `MAP_BUILTIN_METHODS`.
pub(crate) const SORTED_MAP_BUILTIN_METHODS: &[&str] = &[
    "ceiling",
    "clear",
    "contains_key",
    "entries",
    "entry",
    "floor",
    "get",
    "get_or",
    "higher",
    "insert",
    "is_empty",
    "keys",
    "len",
    "lower",
    "max",
    "merge",
    "min",
    "range",
    "range_inclusive",
    "remove",
    "values",
];

pub(crate) const MAP_BUILTIN_METHODS: &[&str] = &[
    "clear",
    "contains_key",
    "entries",
    "entry",
    "get",
    "get_or",
    "insert",
    "is_empty",
    "keys",
    "len",
    "merge",
    "remove",
    "reserve",
    "to_string",
    "values",
];

/// The `Vec` methods a misspelled one is compared against, for the
/// did-you-mean only (B-2026-10-19-12): the `Vec` surface is answered by
/// guarded arms in several files, so no dispatch reads this list.
/// src/typechecker/tests.rs `every_listed_vec_method_checks` calls each.
pub(crate) const VEC_METHOD_NAMES: &[&str] = &[
    "as_slice",
    "as_slice_mut",
    "binary_search",
    "capacity",
    "chunks",
    "clear",
    "clone",
    "concat",
    "contains",
    "dedup",
    "drain",
    "extend",
    "extend_from_slice",
    "fill",
    "first",
    "get",
    "insert",
    "into_iter",
    "is_empty",
    "is_sorted",
    "iter",
    "iter_mut",
    "join",
    "last",
    "len",
    "max",
    "min",
    "pop",
    "product",
    "push",
    "remove",
    "reserve",
    "reserve_exact",
    "resize",
    "retain",
    "reverse",
    "sort",
    "sort_by",
    "sort_desc",
    "sort_by_key",
    "sorted",
    "sorted_by",
    "split_at",
    "split_off",
    "sum",
    "swap",
    "swap_remove",
    "to_string",
    "truncate",
    "try_extend_from_slice",
    "try_insert",
    "try_push",
    "try_reserve",
    "try_resize",
    "windows",
];

pub(crate) const STRING_BUILTIN_METHODS: &[&str] = &[
    "as_str",
    "bytes",
    "char_at",
    "char_count",
    "chars",
    "clear",
    "clone",
    "cmp",
    "contains",
    "count",
    "ends_with",
    "eq_ignore_ascii_case",
    "find",
    "find_from",
    "index_of",
    "is_empty",
    "len",
    "lines",
    "pop",
    "push",
    "push_str",
    "repeat",
    "replace",
    "replacen",
    "reserve",
    "slice",
    "sorted",
    "sorted_by",
    "split",
    "split_whitespace",
    "windows",
    "starts_with",
    "strip_prefix",
    "strip_suffix",
    "substring",
    "to_cstring",
    "to_lowercase",
    "capitalize",
    "to_ascii_lowercase",
    "to_ascii_uppercase",
    "to_string",
    "to_uppercase",
    "trim",
    "trim_end",
    "trim_start",
    "truncate",
];

/// Every method name `infer_slice_method` answers — the builtin `Slice`
/// surface. B-2026-08-13-7, the `Slice` peer of `STRING_BUILTIN_METHODS` and
/// used the same way: the impl table is consulted only for a name this list
/// does not contain, so a user impl defining `len` cannot hijack `s.len()`.
///
/// Keeping this complete matters more here than for the `Map`/`Set` peers,
/// because the fall-through it guards is what routes a slice receiver to the
/// generic dispatch at the bottom of `infer_method_call`. A name MISSING from
/// this list is merely shadowable; a name here that `infer_slice_method`
/// does not actually answer would be unreachable.
pub(crate) const SLICE_BUILTIN_METHODS: &[&str] = &[
    "binary_search",
    "chunks",
    "cmp",
    "contains",
    "fill",
    "first",
    "get",
    "get_unchecked",
    "into_iter",
    "is_empty",
    "is_sorted",
    "iter",
    "last",
    "len",
    "reverse",
    "sort",
    "sort_by",
    "sort_by_key",
    "sort_desc",
    "split_at",
    "split_at_mut",
    "swap",
    "to_vec",
    "try_into_array",
    "windows",
];

/// The `Slice` methods that take `mut ref self` (`infer_slice_method` refuses
/// each on a read-only slice). A range-indexed receiver of one of these is a
/// place where a mutable view is needed, so `v[a..b].reverse()` types the view
/// as `mut Slice[T]` exactly as `flip(mut v[a..b])` does (B-2026-10-12-24),
/// and `v[a..b].iter_mut()` hands out its elements to change in place
/// (B-2026-11-06-37).
pub(crate) const SLICE_MUTATING_METHODS: &[&str] = &[
    "clone_from_slice",
    // Rust's spelling, refused with a fix to a range assignment
    // (`method_copy_from_slice.rs`); listed so the view it writes through
    // lives for the call alone (B-2026-11-13-15).
    "copy_from_slice",
    "fill",
    "iter_mut",
    "reverse",
    // Library methods of `impl[T] Slice[T]` (B-2026-11-15-35).
    "rotate_left",
    "rotate_right",
    "sort",
    "sort_by",
    "sort_by_key",
    "sort_desc",
    "split_at_mut",
    "swap",
];
use crate::reduce_kernel::ReduceOp;
use crate::resolver::{SpanKey, SymbolKind};
use crate::token::Span;
use std::collections::HashMap;

use super::inference::{resolve_type_var_top, substitute_type_params};

/// Which field of which struct a resident GPU reduction targets, and whether
/// the buffer it came from has an owner.
///
/// Bundled rather than passed loose because the three travel together and mean
/// nothing apart: `temporary` is only interpretable against the buffer the
/// other two name. `temporary` is the one bit codegen cannot re-derive — the
/// `{i64, i64}` handle carries no provenance — so it rides down with them.
struct ResidentField<'a> {
    struct_name: &'a str,
    field: &'a str,
    /// The receiver was a call, not a binding: nothing else will free this
    /// buffer, so the reduction site must.
    temporary: bool,
}
use super::types::{
    impl_table_key, method_callee_type_name, receiver_for_method_lookup,
    substitute_existential_assoc_bindings, type_display, type_mentions_assoc_projection_on,
    ConstArg, FloatSize, IntSize, SubstValue, Type, UIntSize,
};
use super::TypeErrorKind;

impl<'a> super::TypeChecker<'a> {
    // ── Method Calls ────────────────────────────────────────────

    /// B-2026-08-02-12 — overwrite an inference-driven collection
    /// constructor argument's `expr_types` entry with its post-unify
    /// RESOLVED type. Container-method args (`v.push(Map.new())`,
    /// `v.insert(0, Set.new())`, `dq.push_back(Map.new())`) are INFERRED,
    /// so the ctor's entry is recorded while its K/V are still fresh
    /// typevars; lowering renders those as `Error` TypeExprs, and
    /// codegen's expression-position `Map.new()` handle construction —
    /// which reads this span-keyed table — then falls back to i64
    /// key/value defaults. For a `Map[String, _]` that means the wrong
    /// key size and a header-shaped hash: inserts appear to work, value
    /// lookups silently MISS, and the map's free skips the key buffers
    /// (leak). Narrowly scoped to the `X.new()` ctor shape (the same
    /// scoping as every expected-type short-circuit in `check_expr`);
    /// other arg shapes keep their original entry.
    pub(super) fn rerecord_resolved_ctor_arg(&mut self, arg: &crate::ast::Expr, resolved: &Type) {
        let is_ctor = matches!(
            &arg.kind,
            ExprKind::Call { callee, args }
                if args.is_empty()
                    && matches!(
                        &callee.kind,
                        ExprKind::Path { segments, .. }
                            if segments.len() == 2 && segments[1] == "new"
                    )
        );
        if is_ctor {
            self.record_expr_type(&arg.span, resolved);
        }
    }

    /// True when `name` is unresolvable as a value (no local, function,
    /// constant, or builtin), but at least one visible trait declares it as
    /// an associated function. Mirrors the resolver's `is_trait_assoc_fn_name`
    /// suppression rule — used by `infer_call` to surface a "cannot infer"
    /// error in synthesis position rather than silently returning `Type::Error`.
    pub(super) fn is_unresolvable_trait_assoc_fn(&self, name: &str) -> bool {
        if self.local_scope.lookup(name).is_some()
            || self.env.functions.contains_key(name)
            || self.env.constants.contains_key(name)
            || matches!(
                name,
                "todo" | "unreachable" | "println" | "print" | "eprint" | "eprintln" | "panic"
            )
        {
            return false;
        }
        // Also skip if the name resolves as an enum variant constructor.
        for enum_info in self.env.enums.values() {
            if enum_info.variants.iter().any(|(v, _)| v == name) {
                return false;
            }
        }
        for item in &self.program.items {
            if let Item::TraitDef(t) = item {
                for ti in &t.items {
                    if let TraitItem::Method(m) = ti {
                        if m.name == name && m.self_param.is_none() {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Locate the AST `TraitMethod` declaration for `trait_name.method_name`.
    /// Walks `program.items` looking for a matching `Item::TraitDef`. Returns
    /// `None` if the trait is not declared in the current program (stdlib /
    /// derive-only / built-in traits do not have AST nodes here, so callers
    /// must treat absence as "trait does not declare this method via AST").
    pub(super) fn find_trait_method<'p>(
        &'p self,
        trait_name: &str,
        method_name: &str,
    ) -> Option<&'p crate::ast::TraitMethod> {
        // User program first (so user-defined traits with the same name
        // shadow stdlib if such a case ever arises — though stdlib trait
        // names are reserved per design.md).
        for item in &self.program.items {
            if let Item::TraitDef(t) = item {
                if t.name == trait_name {
                    for ti in &t.items {
                        if let TraitItem::Method(m) = ti {
                            if m.name == method_name {
                                return Some(m);
                            }
                        }
                    }
                }
            }
        }
        // A trait IMPORTED from another module of this package. Registered in
        // `env.traits` (so the bound resolves) but its method list is not,
        // hence this walk to the defining module — see
        // [`Self::find_imported_trait_def`]. Placed before the stdlib sweep so
        // a user trait shadows a same-named baked one, matching the
        // local-program-first rule above.
        if let Some(t) = self.find_imported_trait_def(trait_name) {
            for ti in &t.items {
                if let TraitItem::Method(m) = ti {
                    if m.name == method_name {
                        return Some(m);
                    }
                }
            }
        }
        // Baked stdlib (`STDLIB_PROGRAMS`): trait declarations like
        // `Display`, `Iterator`, `Ord`, etc. live here. Walking the
        // baked surface lets `T: Display`-bounded type params resolve
        // their `.to_string()` etc. without requiring user redeclaration.
        // Slice 2 of the method-resolution CR — the receiver-form
        // dispatch path needs this for `T: Display` to find Display's
        // `to_string` method, and the same fix benefits the existing
        // type-prefixed dispatch.
        for (_, program) in crate::prelude::STDLIB_PROGRAMS.iter() {
            for item in &program.items {
                if let Item::TraitDef(t) = item {
                    if t.name == trait_name {
                        for ti in &t.items {
                            if let TraitItem::Method(m) = ti {
                                if m.name == method_name {
                                    return Some(m);
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Locate the AST `TraitDef` for a trait IMPORTED from another module,
    /// by walking to its defining module through the program tree.
    ///
    /// `build_type_env` registers an imported trait in `env.traits`, but
    /// `TraitInfo` carries only assoc types / supertraits / generic params —
    /// not the method list. That is enough for bound RESOLUTION (which is why
    /// `S: Doer` on an imported `Doer` reports no "unknown trait") but leaves
    /// method LOOKUP with no AST to search, so every call through the bound
    /// failed with `E0200 no method '…' on type parameter` (B-2026-07-29-9).
    /// Reaching through the tree here mirrors `infer_imported_field_access`'s
    /// canonical-origin walk rather than widening `TraitInfo`.
    ///
    /// `trait_name` is the LOCALLY bound name; `type_origins` maps it to the
    /// canonical `(module path, item name)`, so an aliased import
    /// (`import m.Doer as D`) resolves through `D` to `Doer`.
    pub(super) fn find_imported_trait_def<'p>(
        &'p self,
        trait_name: &str,
    ) -> Option<&'p crate::ast::TraitDef> {
        let tree = self.tree?;
        let (origin_path, canonical_name, _vis) = self.type_origins.get(trait_name)?;
        let &origin_id = tree.graph.by_path.get::<[String]>(origin_path.as_slice())?;
        tree.module(origin_id)
            .items
            .iter()
            .find_map(|item| match item {
                Item::TraitDef(t) if t.name == *canonical_name => Some(t),
                _ => None,
            })
    }

    /// Locate the AST `TraitDef` for `trait_name` — user program first, then
    /// imported traits, then the baked stdlib, mirroring
    /// [`Self::find_trait_method`]'s lookup order. Needed to read the trait's
    /// own `generic_params` when binding a bound's generic args
    /// (`C: Reduce[i64]` → `T := i64`).
    pub(super) fn find_trait_def<'p>(
        &'p self,
        trait_name: &str,
    ) -> Option<&'p crate::ast::TraitDef> {
        for item in &self.program.items {
            if let Item::TraitDef(t) = item {
                if t.name == trait_name {
                    return Some(t);
                }
            }
        }
        if let Some(t) = self.find_imported_trait_def(trait_name) {
            return Some(t);
        }
        for (_, program) in crate::prelude::STDLIB_PROGRAMS.iter() {
            for item in &program.items {
                if let Item::TraitDef(t) = item {
                    if t.name == trait_name {
                        return Some(t);
                    }
                }
            }
        }
        None
    }

    /// Bind a trait bound's generic args to the trait's declared generic
    /// params: `C: Reduce[i64]` on `trait Reduce[T]` yields `[("T", i64)]`.
    /// Bound args are lowered in the enclosing generic scope (they may name
    /// sibling type params — `C: Reduce[U]`). Returns an empty vec when the
    /// bound has no args, the trait is unknown (built-in / derive-only), or
    /// the trait declares no generic params — the pre-existing Self-only
    /// substitution then applies unchanged.
    fn trait_bound_arg_subs(&mut self, bound: &crate::ast::TraitBound) -> Vec<(String, Type)> {
        let Some(args) = &bound.generic_args else {
            return Vec::new();
        };
        let Some(trait_name) = bound.path.last() else {
            return Vec::new();
        };
        let param_names: Vec<String> = match self
            .find_trait_def(trait_name)
            .and_then(|t| t.generic_params.as_ref())
        {
            Some(gp) => gp.params.iter().map(|p| p.name.clone()).collect(),
            None => return Vec::new(),
        };
        let arg_tes: Vec<crate::ast::TypeExpr> = args
            .iter()
            .filter_map(|a| match a {
                crate::ast::GenericArg::Type(te) => Some(te.clone()),
                _ => None,
            })
            .collect();
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        param_names
            .into_iter()
            .zip(arg_tes)
            .map(|(name, te)| {
                let ty = self.lower_type_expr(&te, &scope);
                (name, ty)
            })
            .collect()
    }

    /// The element type of a `Trait[T]` bound (named `trait_name`) carried by a
    /// generic type parameter — `C` under `C: Reduce[i64]` → `i64`, or `C`
    /// under `C: ElementwiseMap[i64]` → `i64` — or `None` if `C` has no such
    /// bound. Lets the closure-primitive intercepts (`fold` on `Reduce`,
    /// `map`/`zip_with` on `ElementwiseMap`) type a BOUND-GENERIC receiver: the
    /// element is the trait bound's argument, the same value `trait_bound_arg_
    /// subs` binds for the trait-level `T` in the method signature, and the
    /// closure's element parameter IS this type.
    pub(super) fn bound_element_for_trait(
        &mut self,
        type_param_name: &str,
        trait_name: &str,
    ) -> Option<Type> {
        let bounds = self.enclosing_bounds.get(type_param_name)?.clone();
        for b in &bounds {
            if b.path.last().map(String::as_str) == Some(trait_name) {
                if let Some((_, elem)) = self.trait_bound_arg_subs(b).into_iter().next() {
                    return Some(elem);
                }
            }
        }
        None
    }

    /// The `Type::TypeParam` name of a receiver expression's type, peeling one
    /// `ref`/`mut ref`. Used by the closure-primitive intercepts to recognize a
    /// bound-generic receiver (`c: ref C`) and consult its trait bound.
    pub(super) fn receiver_type_param_name(obj_ty: &Type) -> Option<String> {
        match obj_ty {
            Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                Type::TypeParam(p) => Some(p.clone()),
                _ => None,
            },
            Type::TypeParam(p) => Some(p.clone()),
            _ => None,
        }
    }

    /// Attempt to dispatch `T.method(args)` where `T` is a generic type
    /// parameter (resolver records its bounds under the receiver's SymbolId).
    /// `callee_span` is the span of the `Path(["T", "method"])` expression
    /// — the resolver records `T`'s SymbolId there. Returns `Some(return_type)`
    /// when dispatch succeeds, `None` to fall through to the existing
    /// concrete-type / value-receiver paths.
    ///
    /// Multiple bound traits declaring the same method name → ambiguity error
    /// plus `Type::Error`. Exactly one match → lower the trait method's
    /// signature with `Self → Type::TypeParam(type_name)` substitution and
    /// validate args.
    /// Receiver-form complement to [`Self::try_dispatch_typeparam_assoc_fn`].
    /// Slice 2 of the method-resolution CR (see `phase-4-interpreter.md` item
    /// 8). Called from `infer_method_call`'s receiver-type match when the
    /// receiver is `Type::TypeParam(name)`. Looks up `name`'s bounds in
    /// `enclosing_bounds` (populated by `collect_param_bounds`), finds bound
    /// traits that declare a *method* (with `self_param`) of the requested
    /// name, and dispatches.
    ///
    /// Branch on candidate count:
    /// - zero → emit `NoMethodFound` diagnostic, return `Type::Error`.
    /// - one → dispatch via `dispatch_trait_assoc_fn` (which substitutes
    ///   `Self → Type::TypeParam(name)` in the method's signature). The
    ///   trait method's `params` already excludes `self_param` per the
    ///   AST shape, so `args.len()` matches `method.params.len()` — no
    ///   off-by-one for the implicit receiver.
    /// - more → emit `AmbiguousAssocFn` (E0233) listing each candidate
    ///   trait with a UFCS-disambiguation hint.
    ///
    /// Self-mode compatibility (calling a `mut ref self` method on a `ref`
    /// receiver) is the param-binding layer's concern, not this dispatcher's.
    pub(super) fn dispatch_typeparam_receiver_method(
        &mut self,
        type_param_name: &str,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let mut bounds = match self.enclosing_bounds.get(type_param_name) {
            Some(b) => b.clone(),
            None => Vec::new(),
        };
        if let Some((p, b)) = &self.blanket_impl_bound {
            if p == type_param_name {
                bounds.push(b.clone());
            }
        }
        // `(1..100).collect().iter()`: a generic call with nothing to say
        // what its type parameter is, `collect`'s `C` above all, leaves the
        // receiver that bare parameter. It is not one of this function's,
        // so a bound here is not what the program lacks (kata 2855).
        let in_scope = self
            .node_generic_frames
            .get(self.current_generic_frame as usize)
            .is_some_and(|frame| frame.iter().any(|g| g == type_param_name));
        if bounds.is_empty() && !in_scope {
            for arg in args {
                self.infer_expr(&arg.value);
            }
            self.type_error(
                format!(
                    "no method '{method}' here: the value it is called on still has the \
                     open type '{type_param_name}' of a generic call with nothing to settle \
                     it, such as a `collect()` with no target type. Bind the value with its \
                     type first, `let v: Vec[T] = ...collect();`, and call `{method}` on `v` \
                     (library/iterators.md, `collect` and `FromIterator`)"
                ),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            return Type::Error;
        }
        let self_ty = Type::TypeParam(type_param_name.to_string());
        self.dispatch_bounded_receiver_method(type_param_name, self_ty, bounds, method, args, span)
    }

    /// A method on a receiver of type `self_ty`, `type_param_name` in
    /// messages, through its `bounds`: a type parameter's, or a projection's
    /// (`x.clone()` with `x: I.Item` under `where I.Item: Clone`,
    /// B-2026-10-19-8).
    pub(super) fn dispatch_bounded_receiver_method(
        &mut self,
        type_param_name: &str,
        self_ty: Type,
        bounds: Vec<crate::ast::TraitBound>,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let refused_alias_bound = bounds.iter().any(|b| {
            b.path
                .last()
                .is_some_and(|n| self.refused_deferred.contains(n))
        });
        let candidates: Vec<(crate::ast::TraitBound, crate::ast::TraitMethod)> = bounds
            .iter()
            .filter_map(|b| {
                let trait_name = b.path.last()?;
                if let Some(m) = self.find_trait_method(trait_name, method) {
                    // Only methods (with self_param) are receiver-form
                    // candidates. Associated functions (no self_param) reach
                    // the dispatch only through type-prefixed `T.method()`.
                    m.self_param.as_ref()?;
                    return Some((b.clone(), m.clone()));
                }
                // A supertrait's method: `I: DoubleEndedIterator` has
                // `Iterator`'s `next`.
                for st in self
                    .env
                    .supertrait_closure_traits(trait_name)
                    .into_iter()
                    .skip(1)
                {
                    if let Some(m) = self.find_trait_method(&st, method) {
                        m.self_param.as_ref()?;
                        let mut sb = b.clone();
                        sb.path = vec![st];
                        sb.generic_args = None;
                        return Some((sb, m.clone()));
                    }
                }
                None
            })
            .collect();
        // Two bounds can reach one trait (`I: Iterator + DoubleEndedIterator`),
        // while two instances of one generic trait are two candidates
        // (`X: Conv[String] + Conv[f64]`, B-2026-11-13-47).
        let instance_args: Vec<Vec<Type>> = candidates
            .iter()
            .map(|(b, _)| {
                self.trait_bound_arg_subs(b)
                    .into_iter()
                    .map(|(_, t)| t)
                    .collect()
            })
            .collect();
        let mut seen: Vec<(Option<String>, Vec<Type>)> = Vec::new();
        let mut keep = Vec::with_capacity(candidates.len());
        for ((b, _), args) in candidates.iter().zip(&instance_args) {
            let key = (b.path.last().cloned(), args.clone());
            keep.push(!seen.contains(&key));
            if !seen.contains(&key) {
                seen.push(key);
            }
        }
        let mut candidates: Vec<_> = candidates
            .into_iter()
            .zip(instance_args)
            .zip(keep)
            .filter_map(|(c, k)| k.then_some(c))
            .collect();
        // `A.m(x)` names the trait: of `T: A + B`, only `A`'s `m`
        // (B-2026-11-04-8), and `Conv[f64].m(x)` names its instance.
        if let Some((t, m)) = &self.env.ufcs_trait {
            if m == method {
                let ufcs_args = self.env.ufcs_trait_args.clone();
                candidates.retain(|((b, _), args)| {
                    b.path.last() == Some(t)
                        && ufcs_args
                            .as_ref()
                            .is_none_or(|u| args.is_empty() || args == u)
                });
                // Of `T: Tr + Tr[i64]`, `Tr[i64].m(t, 1)` names the bound
                // that writes `i64`, not the bare one, whose arguments are
                // the trait's defaults (B-2026-11-19-98).
                if let Some(u) = ufcs_args.as_ref().filter(|u| !u.is_empty()) {
                    if candidates.iter().any(|(_, args)| args == u) {
                        candidates.retain(|(_, args)| args == u);
                    }
                }
            }
        }
        let instance_names: Vec<String> = candidates
            .iter()
            .map(|((b, _), args)| {
                let name = b.path.last().cloned().unwrap_or_default();
                if args.is_empty() {
                    name
                } else {
                    let shown: Vec<String> = args.iter().map(type_display).collect();
                    format!("{name}[{}]", shown.join(", "))
                }
            })
            .collect();
        let candidates: Vec<_> = candidates.into_iter().map(|(c, _)| c).collect();

        match candidates.len() {
            0 => {
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                // A bound naming a refused trait alias was reported once at
                // the alias (B-2026-11-16-298); its methods are not known
                // here, so a call through it says nothing more.
                if refused_alias_bound {
                    return Type::Error;
                }
                self.type_error(
                    format!(
                        "no method '{}' on type parameter '{}'; \
                         add a trait bound declaring it (e.g. `{}: SomeTrait`)",
                        method, type_param_name, type_param_name,
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
                Type::Error
            }
            1 => {
                let (bound, trait_method) = candidates.into_iter().next().unwrap();
                // B-2026-07-08-6 secondary — record the resolved `Trait.method`
                // key so the ownership checker can see this generic trait-method
                // call's PARAMETER modes (a `ref Self` param is a borrow, not a
                // move). `method_callee_types` deliberately skips type-param
                // receivers (it feeds codegen/effect dispatch, which must key on
                // a concrete type), so this dedicated map carries the trait key.
                if let Some(trait_name) = bound.path.last() {
                    self.method_typeparam_trait_key.insert(
                        SpanKey::from_span(span),
                        format!("{}.{}", trait_name, method),
                    );
                }
                // Bind the bound's generic args to the trait's declared
                // params (`C: Reduce[i64]` → `T := i64`) so the method's
                // signature substitutes trait-level `T`s, not just `Self`
                // — without this, `c.sum()` under `C: Reduce[i64]` typed
                // as the raw TypeParam `T` (S6a, expected-i64-found-T).
                let trait_subs = self.trait_bound_arg_subs(&bound);
                if !trait_subs.is_empty() {
                    self.method_typeparam_trait_args.insert(
                        SpanKey::from_span(span),
                        trait_subs.iter().map(|(_, t)| t.clone()).collect(),
                    );
                }
                // `I.Item` names the type a `where I.Item = T` (or an
                // `I: Iterator[Item = T]` bound) fixes, so `next()` under
                // that bound is an `Option[T]`, not an abstract projection
                // nothing can add or compare, and a closure argument of
                // `fold` or `map` takes a `T` (B-2026-10-21-60).
                // Only the equalities of this bound's own associated types
                // (B-2026-10-27-18): `Add[Output = T]` says nothing of a
                // `Mul` method's `Output`.
                let of_bound =
                    |a: &str| self.assoc_declaring_traits(bound.path.last().map(String::as_str), a);
                let eqs: Vec<(String, crate::ast::TypeExpr)> = self
                    .enclosing_assoc_eqs
                    .iter()
                    .filter(|((p, a, of), _)| {
                        p == type_param_name
                            && of.as_ref().is_none_or(|of| of_bound(a).contains(of))
                    })
                    .map(|((_, a, _), te)| (a.clone(), te.clone()))
                    .collect();
                let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
                let bindings: Vec<(String, Type)> = eqs
                    .iter()
                    .map(|(a, te)| (a.clone(), self.lower_assoc_eq(te, &scope)))
                    .collect();
                let trait_name = bound.path.last().cloned().unwrap_or_default();
                let ret = self.dispatch_trait_method_on(
                    self_ty,
                    &trait_method,
                    &trait_subs,
                    None,
                    Some(BoundReceiver {
                        key: type_param_name,
                        trait_name: &trait_name,
                        bindings: &bindings,
                    }),
                    args,
                    span,
                );
                if bindings.is_empty() {
                    return ret;
                }
                // The parameter's bindings reach an `impl Trait` the method
                // returns too: `into_iter` under `C: IntoIterator[Item = i64]`
                // returns an `impl Iterator[Item = i64]`, not one over
                // `C.Item` (B-2026-10-20-32).
                let bind =
                    |t: &Type| substitute_existential_assoc_bindings(t, type_param_name, &bindings);
                match &ret {
                    Type::Existential { .. } => super::inference::map_existential(&ret, bind),
                    _ => bind(&ret),
                }
            }
            _ => {
                let trait_list = instance_names
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                self.type_error(
                    format!(
                        "ambiguous method '{}' on type parameter '{}': declared by {}. \
                         Use UFCS `{}.{}(receiver, ...)` to disambiguate.",
                        method,
                        type_param_name,
                        trait_list,
                        instance_names
                            .iter()
                            .find(|n| n.contains('['))
                            .map_or("Trait", String::as_str),
                        method,
                    ),
                    *span,
                    TypeErrorKind::AmbiguousAssocFn,
                );
                Type::Error
            }
        }
    }

    /// `impl Trait` slice 6 — `existential.method(args)` dispatch for
    /// both return-position existentials (slice 3, `tait_alias = None`)
    /// and TAIT-sourced existentials (`tait_alias = Some(alias)`).
    /// Looks up `method` on the existential's declared `trait_name`
    /// via [`Self::find_trait_method`]; on hit, dispatches through
    /// [`Self::dispatch_trait_assoc_fn`] with `Self → Type::TypeParam(trait_name)`
    /// — the same lowering used by `Type::TypeParam` receivers, which
    /// keeps the trait-surface call path uniform with slice 3's
    /// `type_satisfies_bound` story.
    ///
    /// On miss, the diagnostic depends on the existential's origin:
    /// - **TAIT-sourced** (`tait_alias = Some(alias)`): emit
    ///   `error[E_TAIT_NOT_IMPLEMENTED_YET]` naming the alias and the
    ///   missing method — the witness might declare the method but
    ///   resolving against the witness requires the P1 witness-inference
    ///   pipeline, so v1 routes through the trait surface only.
    /// - **Return-position** (`tait_alias = None`): emit the generic
    ///   `NoMethodFound` naming the trait — slice 3 caller-side opacity
    ///   already covers the rest of the diagnostic surface.
    ///
    /// B-2026-08-22-15 widened this from three destructured fields
    /// (`trait_name` / `tait_alias` / `assoc_bindings`) to the WHOLE receiver
    /// existential, because `-> Self` has to come back as that same
    /// existential — `origin` and `trait_args` are part of its identity, and
    /// an equal-looking rebuild is not the same type. Taking the receiver
    /// whole also keeps the parameter count down; the three fields are read
    /// back out below.
    pub(super) fn dispatch_existential_receiver_method(
        &mut self,
        receiver: &Type,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let (trait_name, tait_alias, assoc_bindings, origin) = match receiver {
            Type::Existential {
                trait_name,
                tait_alias,
                assoc_bindings,
                origin,
                ..
            } => (
                trait_name.clone(),
                tait_alias.clone(),
                assoc_bindings.clone(),
                *origin,
            ),
            // Only an existential reaches this dispatcher (its single caller
            // matches on `Type::Existential`); anything else is a caller bug,
            // not a user error, so decline rather than invent a diagnostic.
            _ => return Type::Error,
        };
        let trait_name = trait_name.as_str();
        let tait_alias = tait_alias.as_deref();
        let assoc_bindings = assoc_bindings.as_slice();
        // Trait-surface lookup: the existential's only callable methods
        // are those declared on `trait_name`. `find_trait_method`
        // walks `program.items` for the trait def and returns the
        // matching method; receiver-form requires `self_param`.
        // A supertrait's methods are the trait's too: `impl
        // DoubleEndedIterator[Item = char]` has `Iterator`'s `next`
        // (B-2026-12-03-41). The declaring trait stands in for the named
        // one below, so its `Self.Item` takes the inline binding.
        let found = self
            .env
            .supertrait_closure_traits(trait_name)
            .into_iter()
            .find_map(|t| {
                let m = self.find_trait_method(&t, method)?;
                // Only methods (with self_param) are receiver-form
                // candidates; associated functions reach dispatch only
                // through type-prefixed `Trait.fn()`.
                m.self_param.as_ref()?;
                Some((t, m.clone()))
            });
        let named_trait = trait_name;
        let (trait_name, trait_method) = match &found {
            Some((t, m)) => (t.as_str(), Some(m.clone())),
            None => (named_trait, None),
        };
        if let Some(m) = trait_method {
            // The ownership check reads the trait method's modes here, as
            // for a `dyn` receiver: a `mut ref self` method needs a `let
            // mut` binding (B-2026-11-20-119).
            self.method_typeparam_trait_key
                .insert(SpanKey::from_span(span), format!("{trait_name}.{method}"));
            if self.library_methods_from_source {
                let key = SpanKey::from_span(span);
                if let Some((node, _)) = self.current_call_node.filter(|(_, k)| *k == key) {
                    let scope = match receiver {
                        Type::Existential { scope, .. } => scope
                            .iter()
                            .map(|(n, t)| (n.clone(), self.resolved_now(t)))
                            .collect(),
                        _ => Vec::new(),
                    };
                    self.pending_existential_method_callees.push((
                        node,
                        method.to_string(),
                        origin,
                        scope,
                    ));
                }
            }
            let ret = self.dispatch_trait_method_on(
                Type::TypeParam(trait_name.to_string()),
                &m,
                &[],
                Some(receiver),
                None,
                args,
                span,
            );
            // `dispatch_trait_assoc_fn` substitutes `Self -> TypeParam(target)`,
            // so a method declared `-> Self.Item` comes back as the projection
            // `<trait_name>.Item`. On a concrete receiver that param names a
            // type and `resolve_assoc_projections` finishes the job; on an
            // existential it names the TRAIT, which resolves to nothing — the
            // caller saw "cannot infer type parameter 'Src'" and had to write
            // an annotation. An inline binding is exactly the missing fact, so
            // apply it here (B-2026-08-22-4). Without a binding the projection
            // is left intact and the old behaviour stands.
            let ret = substitute_existential_assoc_bindings(&ret, trait_name, assoc_bindings);
            // With no inline binding the projection stays opaque to the
            // caller, but the typed HIR needs the type the value really has:
            // the witness's own binding (`fn bare() -> impl Named` returning a
            // `Holder` whose `Label` is `String`), as an existential lowers to
            // its witness there. Every witness is known at export.
            if type_mentions_assoc_projection_on(&ret, trait_name) {
                let key = SpanKey::from_span(span);
                if let Some((node, _)) = self.current_call_node.filter(|(_, k)| *k == key) {
                    self.pending_existential_projections.push((
                        node,
                        trait_name.to_string(),
                        origin,
                    ));
                }
            }
            // B-2026-08-22-15 — `-> Self` ON AN EXISTENTIAL RECEIVER IS THAT
            // EXISTENTIAL. `dispatch_trait_assoc_fn` substituted
            // `Self -> TypeParam(trait_name)`, which is right for a type
            // PARAMETER receiver (the param carries its bounds) and wrong
            // here: it hands back a BARE `TypeParam("Counter")` with no bounds
            // attached, so the value loses the one thing the existential
            // guaranteed — that it implements the trait. The ordinary builder
            // shape `make().bumped().value()` was then rejected with "cannot
            // infer type parameter 'Counter'" and "no method 'value' on type
            // parameter 'Counter'; add a trait bound" — diagnostics that point
            // at the caller's correct code and name a spelling the source
            // never contains.
            //
            // Substituting the receiver back in is the exact inverse of that
            // `Self` substitution, so it also covers nested positions
            // (`-> Vec[Self]`, `-> Option[Self]`) rather than just the bare
            // case. The result keeps the receiver's `origin`, so it stays the
            // same opaque existential and the trait surface remains callable.
            //
            // SKIPPED when an unresolved `Self.Assoc` projection on this trait
            // survives. `substitute_type_params` rewrites an
            // `AssocProjection`'s receiver whenever the map has an entry for
            // it, and for a receiver that is not `Named`/`Shared`/`Rc`/`Arc`
            // it falls to `other => (type_display(other), vec![])` — so the
            // projection's `param` would become the DISPLAY STRING of an
            // existential (`"impl Src"`), which then fails the bare-name
            // lookup in `resolve_assoc_projections` and reads worse than the
            // `"Src"` it replaced. Those projections are B-2026-08-22-4's
            // inline-binding channel, not this one.
            //
            // HONEST NOTE: no test reaches this guard today, and it is kept on
            // the reading above rather than on a repro. A return-position
            // `impl Trait` has exactly ONE witness by construction, so its
            // projections always resolve; the guard is here for the shapes
            // that do not have that property (a TAIT whose witness inference
            // is still deferred) rather than for anything reproducible now.
            // Deleting it should be paired with a case that proves it dead.
            if type_mentions_assoc_projection_on(&ret, trait_name) {
                return ret;
            }
            let mut self_sub: HashMap<String, SubstValue> = HashMap::new();
            self_sub.insert(trait_name.to_string(), SubstValue::Type(receiver.clone()));
            return substitute_type_params(&ret, &self_sub);
        }
        // No trait-surface method — surface the focused diagnostic.
        for arg in args {
            self.infer_expr(&arg.value);
        }
        match tait_alias {
            // The declaration is refused already (B-2026-11-16-298).
            Some(alias) if self.refused_deferred.contains(alias) => {}
            Some(alias) => {
                self.type_error(
                    format!(
                        "type alias `impl Trait` '{alias}' is not available: TAIT is deferred \
                         (deferred.md § Type Alias `impl Trait`) and not in 0.8; method \
                         '{method}' is not declared on trait '{trait_name}', and reaching the \
                         alias's concrete type needs the deferred witness inference"
                    ),
                    *span,
                    TypeErrorKind::DeferredTait,
                );
            }
            None => {
                self.type_error(
                    format!(
                        "no method '{method}' on `impl {trait_name}` value; only methods \
                         declared on trait '{trait_name}' are callable through the \
                         existential"
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
            }
        }
        Type::Error
    }

    /// `ty` with each `trait_name.Assoc` projection replaced by `witness`'s
    /// binding of `Assoc`, where its impl gives one.
    pub(super) fn project_through_witness(
        &mut self,
        ty: &Type,
        trait_name: &str,
        witness: &Type,
    ) -> Type {
        let Some((name, args)) = impl_table_key(witness) else {
            return ty.clone();
        };
        let assocs = self
            .env
            .traits
            .get(trait_name)
            .map(|t| t.assoc_types.clone())
            .unwrap_or_default();
        let bindings: Vec<(String, Type)> = assocs
            .into_iter()
            .filter_map(|assoc| {
                let p = Type::AssocProjection {
                    param: name.clone(),
                    assoc: assoc.clone(),
                    args: Vec::new(),
                    receiver_args: args.clone(),
                    trait_name: None,
                };
                let t = self.resolve_assoc_projections(&p);
                (!matches!(t, Type::AssocProjection { .. })).then_some((assoc, t))
            })
            .collect();
        substitute_existential_assoc_bindings(ty, trait_name, &bindings)
    }

    /// Receiver-form `self.method(args)` dispatch inside a trait default
    /// body. Slice 3.5 of the method-resolution CR — see
    /// `phase-4-interpreter.md` item 8. Closes the explicit `name == "Self"`
    /// silent-fallthrough that slice 2 left in place when wiring the
    /// receiver-form `Type::TypeParam` arm.
    ///
    /// Candidates are gathered from the enclosing trait's *own* methods plus
    /// every method on traits in the supertrait closure (filtered to those
    /// declaring a `self_param`, since associated functions reach the
    /// dispatch only through type-prefixed `Type.method()`).
    ///
    /// Branch on candidate count:
    /// - zero → `NoMethodFound` (E0236).
    /// - one → dispatch via `dispatch_trait_assoc_fn` with `target = "Self"`.
    /// - more → `AmbiguousAssocFn` (E0233) listing each declarer with a UFCS
    ///   hint. (Slice 3's `AmbiguousMethod` is for cross-impl ambiguity at
    ///   concrete-receiver sites; the Self-receiver path is closer in shape
    ///   to the type-parameter dispatcher's multi-bound case.)
    ///
    /// Returns `Type::Error` outside a trait body (when `enclosing_trait` is
    /// `None`) so the caller's silent-fallthrough behavior is preserved for
    /// non-trait `Self` cases (impl-method bodies bind `Self` to the impl's
    /// target type via `current_self_type`, a different mechanism).
    ///
    /// `type_receiver` is `Self.f(..)`, the type itself as the receiver
    /// (B-2026-11-18-40): in a default body it reaches the trait's
    /// associated functions as `T.f(..)` does under `T: Trait`, and in an
    /// `impl` the desugar has already written the type's name, so one that
    /// reaches here is in an `impl` for a type no path names.
    pub(super) fn dispatch_self_receiver_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        span: &Span,
        type_receiver: bool,
    ) -> Type {
        let trait_name = match self.enclosing_trait.clone() {
            Some(name) => name,
            None => {
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                if type_receiver {
                    self.type_error(
                        format!(
                            "`Self.{method}(..)` names the type an `impl` is for, and this \
                             `impl`'s type is not one a path can name; call the function \
                             through the trait, `Trait.{method}(..)`"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                }
                return Type::Error;
            }
        };

        // Candidate traits: enclosing trait first, then its supertrait closure.
        let candidate_traits = self.env.supertrait_closure_traits(&trait_name);
        let candidates: Vec<(String, crate::ast::TraitMethod)> = candidate_traits
            .iter()
            .filter_map(|t| {
                let m = self.find_trait_method(t, method)?;
                // Receiver-form requires a self_param; `Self.f(..)` takes
                // the associated functions, which have none.
                if m.self_param.is_some() == type_receiver {
                    return None;
                }
                Some((t.clone(), m.clone()))
            })
            .collect();

        match candidates.len() {
            0 => {
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                self.type_error(
                    format!(
                        "no method '{}' found on `Self` in trait '{}'; \
                         declare it on the trait or a supertrait",
                        method, trait_name,
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
                Type::Error
            }
            1 => {
                let (_t, trait_method) = candidates.into_iter().next().unwrap();
                self.dispatch_trait_assoc_fn("Self", &trait_method, &[], args, span)
            }
            _ => {
                let trait_list = candidates
                    .iter()
                    .map(|(t, _)| format!("`{}`", t))
                    .collect::<Vec<_>>()
                    .join(", ");
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                self.type_error(
                    format!(
                        "ambiguous method '{}' on `Self` in trait '{}': declared by {}. \
                         Use UFCS `Trait.{}(self, ...)` to disambiguate.",
                        method, trait_name, trait_list, method,
                    ),
                    *span,
                    TypeErrorKind::AmbiguousAssocFn,
                );
                Type::Error
            }
        }
    }

    /// `I.Item.default()`: an associated function of a projection, through
    /// the trait a `where I.Item: Default` bound names, with `Self` the
    /// projection (B-2026-11-19-15). The call typed as an error with no
    /// diagnostic, and lowering failed with E0516 "a type that failed to
    /// check is not lowered yet". A projection no bound gives the function
    /// is refused here, naming the bound to add.
    pub(super) fn try_dispatch_projection_assoc_fn(
        &mut self,
        param: &str,
        assoc: &str,
        method: &str,
        args: &[CallArg],
        call_span: &Span,
    ) -> Option<Type> {
        if self.local_scope.lookup(param).is_some() || !self.enclosing_bounds.contains_key(param) {
            return None;
        }
        let trait_name = self.written_assoc_trait(param, assoc, *call_span)?;
        let self_ty = Type::AssocProjection {
            param: param.to_string(),
            assoc: assoc.to_string(),
            args: Vec::new(),
            receiver_args: Vec::new(),
            trait_name: Some(trait_name.clone()),
        };
        // `I.Item.default()` under `I: Iterator[Item = i64]` is `i64`'s.
        let fixed = self
            .enclosing_assoc_eqs
            .get(&(param.to_string(), assoc.to_string(), Some(trait_name)))
            .cloned()
            .map(|te| {
                let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
                self.lower_assoc_eq(&te, &scope)
            });
        let bounds = self
            .enclosing_proj_bounds
            .get(&(param.to_string(), assoc.to_string()))
            .cloned()
            .unwrap_or_default();
        let found: Vec<(crate::ast::TraitBound, crate::ast::TraitMethod)> = bounds
            .iter()
            .filter_map(|b| {
                let m = self.find_trait_method(b.path.last()?, method)?;
                m.self_param.is_none().then(|| (b.clone(), m.clone()))
            })
            .collect();
        let shown = format!("{param}.{assoc}");
        // `Default` is a derive-only builtin with no trait declaration, so
        // its `default` is found by name (design.md § `Default`).
        if found.is_empty() && method == "default" && args.is_empty() {
            let bounded = bounds
                .iter()
                .any(|b| b.path.last().is_some_and(|t| t == "Default"));
            let ty = match fixed {
                Some(t) if bounded || self.type_supports_default(&t) => Some(t),
                _ => bounded.then(|| self_ty.clone()),
            };
            if let Some(ty) = ty {
                self.method_typeparam_trait_key
                    .insert(SpanKey::from_span(call_span), "Default.default".to_string());
                return Some(ty);
            }
        }
        match found.as_slice() {
            [(bound, trait_method)] => {
                let trait_name = bound.path.last().cloned().unwrap_or_default();
                let trait_subs = self.trait_bound_arg_subs(bound);
                if !trait_subs.is_empty() {
                    self.method_typeparam_trait_args.insert(
                        SpanKey::from_span(call_span),
                        trait_subs.iter().map(|(_, t)| t.clone()).collect(),
                    );
                }
                self.method_typeparam_trait_key.insert(
                    SpanKey::from_span(call_span),
                    format!("{trait_name}.{method}"),
                );
                let trait_method = trait_method.clone();
                Some(self.dispatch_trait_method_as(
                    self_ty,
                    &trait_method,
                    &trait_subs,
                    args,
                    call_span,
                ))
            }
            [] => {
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                let wanted = if method == "default" {
                    "Default"
                } else {
                    "Trait"
                };
                self.type_error(
                    format!(
                        "no associated function '{method}' on '{shown}': no bound on \
                         '{shown}' declares it. Add the trait that does as a bound, \
                         `where {shown}: {wanted}` (design.md § Associated types)"
                    ),
                    *call_span,
                    TypeErrorKind::NoMethodFound,
                );
                Some(Type::Error)
            }
            _ => {
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                let traits: Vec<String> = found
                    .iter()
                    .filter_map(|(b, _)| b.path.last().map(|t| format!("`{t}`")))
                    .collect();
                self.type_error(
                    format!(
                        "ambiguous associated function '{method}' on '{shown}': declared by \
                         {}. Use UFCS `Trait.{method}(...)` to disambiguate.",
                        traits.join(", ")
                    ),
                    *call_span,
                    TypeErrorKind::AmbiguousAssocFn,
                );
                Some(Type::Error)
            }
        }
    }

    pub(super) fn try_dispatch_typeparam_assoc_fn(
        &mut self,
        type_name: &str,
        method: &str,
        callee_span: &Span,
        args: &[CallArg],
        call_span: &Span,
    ) -> Option<Type> {
        let span_key = SpanKey::from_span(callee_span);
        let sym_id = self.resolve_result.resolutions.get(&span_key).copied()?;
        let sym = self.resolve_result.symbol_table.get_symbol(sym_id);
        if !matches!(sym.kind, SymbolKind::TypeParam) {
            return None;
        }
        let bounds = self.resolve_result.symbol_table.get_generic_bounds(sym_id);
        let found: Vec<&crate::ast::TraitBound> = bounds
            .iter()
            .filter(|b| {
                b.path
                    .last()
                    .is_some_and(|t| self.find_trait_method(t, method).is_some())
            })
            .collect();
        let candidates: Vec<String> = found
            .iter()
            .filter_map(|b| b.path.last().cloned())
            .collect();
        match candidates.len() {
            0 => None,
            1 => {
                let trait_name = candidates[0].clone();
                // `T.make(5)` under `T: Make[i64]`: the trait's `T` is `i64`
                // (B-2026-11-04-54).
                let bound = found[0].clone();
                let trait_subs = self.trait_bound_arg_subs(&bound);
                if !trait_subs.is_empty() {
                    self.method_typeparam_trait_args.insert(
                        SpanKey::from_span(call_span),
                        trait_subs.iter().map(|(_, t)| t.clone()).collect(),
                    );
                }
                let trait_method = self.find_trait_method(&trait_name, method)?.clone();
                // The trait the bound names, which picks the impl's function
                // over an inherent one of the same name once `T` is known
                // (B-2026-11-04-9).
                self.method_typeparam_trait_key.insert(
                    SpanKey::from_span(call_span),
                    format!("{trait_name}.{method}"),
                );
                Some(self.dispatch_trait_assoc_fn(
                    type_name,
                    &trait_method,
                    &trait_subs,
                    args,
                    call_span,
                ))
            }
            _ => {
                let trait_list = candidates
                    .iter()
                    .map(|c| format!("`{}`", c))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.type_error(
                    format!(
                        "ambiguous associated function '{}' on type parameter '{}': declared by {}. \
                         Use UFCS `Trait.{}(...)` to disambiguate.",
                        method, type_name, trait_list, method,
                    ),
                    *call_span,
                    TypeErrorKind::AmbiguousAssocFn,
                );
                Some(Type::Error)
            }
        }
    }

    /// Lower a trait method's signature with `Self → Type::TypeParam(target)`
    /// substitution, then validate `args` against it. Used for type-parameter
    /// dispatch (`T.method()` where `T: Trait`). The returned type is the
    /// substituted return type; `Unit` for methods with no return.
    ///
    /// `trait_subs` binds the trait's own generic params from the bound's
    /// args (`C: Reduce[i64]` → `[("T", i64)]`, via
    /// [`Self::trait_bound_arg_subs`]); pass `&[]` at call sites without a
    /// parameterized bound in hand — the Self-only substitution then
    /// applies as before.
    pub(super) fn dispatch_trait_assoc_fn(
        &mut self,
        target: &str,
        method: &crate::ast::TraitMethod,
        trait_subs: &[(String, Type)],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let self_ty = Type::TypeParam(target.to_string());
        self.dispatch_trait_method_as(self_ty, method, trait_subs, args, span)
    }

    /// [`Self::dispatch_trait_assoc_fn`] with `Self` standing for `self_ty`
    /// (a projection `I.Item` under `where I.Item: Clone`, B-2026-10-19-8).
    pub(super) fn dispatch_trait_method_as(
        &mut self,
        self_ty: Type,
        method: &crate::ast::TraitMethod,
        trait_subs: &[(String, Type)],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        self.dispatch_trait_method_on(self_ty, method, trait_subs, None, None, args, span)
    }

    /// `ty` with each `P.A` that an enclosing `where P.A = T` (or a
    /// `P: Trait[A = T]` bound) fixes replaced by that `T`
    /// (B-2026-10-21-60, B-2026-10-24-16).
    pub(super) fn resolve_enclosing_assoc_eqs(&mut self, ty: &Type) -> Type {
        if self.enclosing_assoc_eqs.is_empty() {
            return ty.clone();
        }
        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
        let mut eqs: Vec<(super::AssocEqKey, crate::ast::TypeExpr)> = self
            .enclosing_assoc_eqs
            .iter()
            .map(|(k, te)| (k.clone(), te.clone()))
            .collect();
        eqs.sort_by(|x, y| x.0.cmp(&y.0));
        let mut out = ty.clone();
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

    /// [`Self::dispatch_trait_method_as`], where the receiver may be an
    /// `impl Trait` value (`existential`). Its inline bindings name the
    /// trait's associated types in the signature, and a method with type
    /// parameters or a where clause has them solved and checked as on a
    /// named receiver: `adder(1).collect()`, `adder(1).map(|x| x + 1)`
    /// (B-2026-10-20-35).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_trait_method_on(
        &mut self,
        self_ty: Type,
        method: &crate::ast::TraitMethod,
        trait_subs: &[(String, Type)],
        existential: Option<&Type>,
        bound_receiver: Option<BoundReceiver<'_>>,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let mut subs: HashMap<String, SubstValue> = HashMap::new();
        subs.insert("Self".to_string(), SubstValue::Type(self_ty.clone()));
        for (name, ty) in trait_subs {
            subs.insert(name.clone(), SubstValue::Type(ty.clone()));
        }

        let mut scope = vec!["Self".to_string()];
        // Trait-level generic params are in scope for the method signature
        // (`fn sum(ref self) -> T` inside `trait Reduce[T]`) — without
        // them, `lower_type_expr` treats `T` as an unknown named type.
        scope.extend(trait_subs.iter().map(|(name, _)| name.clone()));
        if let Some(ref gp) = method.generic_params {
            scope.extend(gp.params.iter().map(|p| p.name.clone()));
        }

        // The receiver whose associated types the signature names: an
        // `impl Trait` value's inline bindings, or a type parameter's
        // `I: Iterator[Item = i64]` bound (B-2026-10-21-60), where `Self`
        // stands for the parameter itself.
        let (ex_trait, ex_bindings, ex_self, iterator) = match (existential, bound_receiver) {
            (
                Some(
                    ex @ Type::Existential {
                        trait_name,
                        assoc_bindings,
                        ..
                    },
                ),
                _,
            ) => (
                trait_name.clone(),
                assoc_bindings.clone(),
                Some(ex.clone()),
                trait_name == "Iterator",
            ),
            (_, Some(b)) => (
                b.key.to_string(),
                b.bindings.to_vec(),
                Some(self_ty),
                b.trait_name == "Iterator",
            ),
            // A generic method on `Self` or a type parameter instantiates
            // its own parameters from the arguments too: a supertrait's
            // `tag[T](self, t: own T)` called from a subtrait's default
            // (B-2026-10-29-27).
            _ => (
                String::new(),
                Vec::new(),
                method
                    .generic_params
                    .as_ref()
                    .is_some_and(|gp| !gp.params.is_empty())
                    .then(|| self_ty.clone()),
                false,
            ),
        };
        let bind = |t: Type| substitute_existential_assoc_bindings(&t, &ex_trait, &ex_bindings);
        let mut param_types: Vec<Type> = method
            .params
            .iter()
            .map(|p| {
                let lowered = self.lower_type_expr(&p.ty, &scope);
                bind(substitute_type_params(&lowered, &subs))
            })
            .collect();

        let generic_names: Vec<String> = method
            .generic_params
            .iter()
            .flat_map(|gp| gp.params.iter().map(|p| p.name.clone()))
            .collect();
        if let Some(ex) =
            ex_self.filter(|_| !generic_names.is_empty() || method.where_clause.is_some())
        {
            let mut ret = method
                .return_type
                .as_ref()
                .map(|rt| self.lower_type_expr(rt, &scope))
                .unwrap_or(Type::Unit);
            ret = bind(substitute_type_params(&ret, &subs));
            let mut receiver: HashMap<String, SubstValue> =
                std::iter::once(("Self".to_string(), SubstValue::Type(ex.clone()))).collect();
            // The trait's own parameters as the bound binds them (`T` of
            // `C: Extend[i64]`), which a method's bound names too
            // (`fn extend[I: IntoIterator[Item = T]]`).
            for (name, ty) in trait_subs {
                receiver.insert(name.clone(), SubstValue::Type(ty.clone()));
            }
            let mut generic_names = generic_names;
            // `sum`, `product`, `reduce`, `collect` and `cloned` read their
            // items as values, as on a named receiver (iterators.md).
            if iterator
                && generic_names.iter().any(|g| g == "ItemV")
                && matches!(
                    method.name.as_str(),
                    "sum" | "product" | "reduce" | "collect" | "cloned"
                )
            {
                if let Some((_, item)) = ex_bindings.iter().find(|(n, _)| n == "Item") {
                    let value = match item {
                        Type::Ref(t) | Type::MutRef(t)
                            if method.name == "cloned" || self.is_copy_type_during_check(t) =>
                        {
                            (**t).clone()
                        }
                        // A `ref` handle, alone or as a tuple's part, reads
                        // as the handle (§6.1, B-2026-10-26-3).
                        other if method.name != "cloned" => self.read_as_value(other),
                        other => other.clone(),
                    };
                    let v: HashMap<String, SubstValue> =
                        std::iter::once(("ItemV".to_string(), SubstValue::Type(value))).collect();
                    self.record_node_impl_subs(span, &v);
                    param_types = param_types
                        .iter()
                        .map(|p| substitute_type_params(p, &v))
                        .collect();
                    ret = substitute_type_params(&ret, &v);
                    // The where clause names `ItemV` too (`C: FromIterator[ItemV]`):
                    // it is bound, as on a named receiver, not inferred.
                    generic_names.retain(|g| g != "ItemV");
                    receiver.extend(v);
                }
            }
            let where_clause = super::normalize_bounds_into_where_clause(
                &method.generic_params,
                &method.where_clause,
            );
            let saved = self.call_bound_receiver_subs.replace(receiver);
            if bound_receiver.is_some() {
                let mut rigid = Vec::new();
                collect_type_param_names(&ex, &mut rigid);
                for (_, t) in trait_subs {
                    collect_type_param_names(t, &mut rigid);
                }
                rigid.retain(|n| !generic_names.contains(n));
                self.call_rigid_params = rigid;
            }
            let ret = self.check_call_args_with_substitution_full(
                args,
                &param_types,
                &ret,
                span,
                /* apply_call_site_marker = */ false,
                None,
                Some(&generic_names),
                where_clause.as_ref(),
                span,
            );
            self.call_bound_receiver_subs = saved;
            self.call_rigid_params.clear();
            return ret;
        }

        if args.len() != param_types.len() {
            self.type_error(
                format!(
                    "method '{}' expects {} argument(s), found {}",
                    method.name,
                    param_types.len(),
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
        } else {
            for (i, (arg, param)) in args.iter().zip(param_types.iter()).enumerate() {
                // An `own` function parameter calls what it is given; a
                // borrowed `MutFn` handed to it is refused by the ownership
                // pass (B-2026-11-20-9).
                if method.params.get(i).is_some_and(|p| p.is_own) {
                    self.note_owned_fn_slot_arg(&arg.value, param, false);
                }
                // A closure takes its parameters' types from the slot
                // (`it.any(|x| x == 2)` through a `dyn Iterator[Item = i64]`).
                //
                // Every other argument is checked against its slot, as a
                // plain function's is, so a literal takes the slot's types:
                // `("abc", 0.5)` for a `(Str, f32)` parameter through a
                // `dyn` or a bounded `T` (B-2026-11-20-3).
                let str_slot = super::exprs::is_str_view(match param {
                    Type::Ref(inner) | Type::MutRef(inner) => inner,
                    t => t,
                });
                match (&arg.value.kind, param) {
                    (
                        ExprKind::Closure { .. },
                        Type::Function { .. } | Type::OnceFunction { .. },
                    ) => {
                        let arg_ty = self.check_expr(&arg.value, param);
                        self.check_assignable(param, &arg_ty, arg.value.span);
                    }
                    // A `Str` slot, or a borrowed one (a bare `x: X` at
                    // `dyn Cv[Str]`), checks its argument against the view,
                    // so a literal, or one in an `if`'s arms, is a `Str`;
                    // a `String` passes as a `Str` here as it does on the
                    // concrete type (B-2026-10-15-19). MIR passes either
                    // as the slot takes it, by the argument's own type
                    // (`dyn_param_ty`, B-2026-11-20-13).
                    _ if str_slot => {
                        let view = match param {
                            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                            t => t,
                        };
                        // A literal, or a branch or block that yields
                        // one, takes the view from the slot; anything else
                        // is inferred, so a `String` stays one.
                        let from_slot = matches!(
                            arg.value.kind,
                            ExprKind::StringLit(_)
                                | ExprKind::If { .. }
                                | ExprKind::IfLet { .. }
                                | ExprKind::Match { .. }
                                | ExprKind::Block(_)
                        );
                        let arg_ty = if from_slot {
                            self.check_expr(&arg.value, view)
                        } else {
                            self.infer_expr(&arg.value)
                        };
                        if !super::exprs::is_string_place_type(&arg_ty) {
                            self.check_assignable(param, &arg_ty, arg.value.span);
                        }
                    }
                    // A value built at the call and lent to a `ref T`
                    // parameter takes its type from `T`.
                    (_, Type::Ref(inner)) if self.builds_a_value(&arg.value) => {
                        self.check_expr(&arg.value, inner);
                    }
                    _ => {
                        self.check_expr(&arg.value, param);
                    }
                }
                self.warn_partial_move_of_drop_struct(&arg.value, param);
                // B-2026-09-06-31 — the borrowed-root twin.
                //
                // B-2026-09-14-10 — THE RATIONALE THAT USED TO SIT HERE WAS
                // WRONG TWICE OVER, and is corrected in place because the call
                // itself is still right for this path. It read "A METHOD
                // argument copies (`v.push(w.r)`, measured two bodies) where a
                // FREE-function argument does not (`consume(w.r)`, measured
                // one) ... which is why only this arm gets it".
                //
                // First, the free/method split is not the mechanism: measured
                // on four surfaces, a free function that STORES its argument
                // copies exactly as `Vec.push` does, and an associated function
                // that DISCARDS it copies no more than `consume` does. Whether
                // the callee keeps the value is the variable.
                //
                // Second, `v.push(w.r)` is not this arm's example at all — it
                // is the BUILTIN container arm's
                // (`method_vec_mutation.rs`'s own call). This function is
                // `dispatch_trait_assoc_fn`, so an ordinary inherent
                // `impl K { fn put(mut ref self, x: R) }` call never reaches
                // here: measured, no USER method argument warns today, storing
                // or discarding, on any of the three receiver modes. The call
                // stays because a trait assoc-fn argument is a value position
                // like any other; it just does not cover what the old comment
                // claimed it covered.
                self.warn_borrow_projection_copy_at(&arg.value, param, false);
            }
            // A trait method called through `dyn` or a bound borrows a bare
            // parameter as a concrete method does, so a clone into it
            // copies for nothing there too (B-2026-11-20-87).
            self.lint_redundant_clones(args, &param_types);
        }

        let ret = method
            .return_type
            .as_ref()
            .map(|rt| self.lower_type_expr(rt, &scope))
            .unwrap_or(Type::Unit);
        substitute_type_params(&ret, &subs)
    }

    /// True if `name` is a struct / enum / union known to the env — i.e. a
    /// name that denotes a `Type` pseudovalue for comptime reflection.
    pub(super) fn is_type_name(&self, name: &str) -> bool {
        self.env.structs.contains_key(name)
            || self.env.enums.contains_key(name)
            || self.env.unions.contains_key(name)
    }

    /// The fixed set of comptime `Type`-reflection method names (substrate 2).
    /// `size_of` / `align_of` / `methods` / `attributes` / `generic_args` are
    /// later slices — they need the layout pass / impl-table threading.
    pub(super) fn is_reflection_method(method: &str) -> bool {
        matches!(
            method,
            "name"
                | "is_struct"
                | "is_enum"
                | "is_union"
                | "is_distinct"
                | "is_generic"
                | "fields"
                | "variants"
                | "derives"
                | "element_type"
                | "key_type"
                | "value_type"
                | "attributes"
                | "generic_params"
        )
    }

    /// The `Iterator[T]` adaptor/terminal surface — the exact method set
    /// `infer_iterator_method` (src/typechecker/stdlib_iter.rs) accepts on an
    /// `Iterator` receiver. A direct call of one of these on a `Vec`/`VecDeque`
    /// (no `.iter()` hop) is rejected with an actionable `.iter()` hint rather
    /// than an edit-distance neighbour (B-2026-07-17-12). Keep in sync with the
    /// `require_known_method` list at the tail of `infer_iterator_method`.
    /// Two names on that list are left out because a sequence owns them:
    /// `last` (`Vec`, `Array`, `Slice`; a `VecDeque` names it `back` and says
    /// so) and `peek`, which is `Peekable`'s alone. `find`, `flatten`, `nth`,
    /// `position` and `rev` had drifted out, so `v.windows(2).find(..)` drew
    /// "did you mean 'fill'?" with no fix (B-2026-11-04-51).
    pub(super) fn is_iterator_surface_method(method: &str) -> bool {
        matches!(
            method,
            "all"
                | "any"
                | "chain"
                | "chunk_by"
                | "chunks"
                | "cloned"
                | "collect"
                | "count"
                | "cycle"
                | "enumerate"
                | "filter"
                | "filter_map"
                | "find"
                | "find_map"
                | "flat_map"
                | "flatten"
                | "fold"
                | "for_each"
                | "inspect"
                | "map"
                | "max"
                | "min"
                | "next"
                | "nth"
                | "partition"
                | "peekable"
                | "position"
                | "product"
                | "reduce"
                | "rev"
                | "scan"
                | "skip"
                | "skip_while"
                | "step_by"
                | "sum"
                | "take"
                | "take_while"
                | "windows"
                | "zip"
        )
    }

    /// Result type of a comptime `Type`-reflection method. The caller has
    /// already established the receiver is the `Type` pseudotype and the
    /// method is in [`Self::is_reflection_method`]. Reflection methods take
    /// no arguments — any supplied are inferred (for diagnostics) and an
    /// arity error is emitted. `fields()` → `Vec[Field]`, `variants()` →
    /// `Vec[Variant]` (the built-in record structs registered in
    /// `register_compiler_intrinsic_env`). Spec: deferred.md § Comptime —
    /// Reflection API.
    pub(super) fn infer_type_reflection_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let arg_tys: Vec<Type> = args.iter().map(|arg| self.infer_expr(&arg.value)).collect();
        // `derives(trait_name)` is the one reflection method that takes an
        // argument — a single `String` naming the trait. Every other method
        // is nullary.
        if method == "derives" {
            if arg_tys.len() != 1 {
                self.type_error(
                    "reflection method `derives` takes exactly one argument (the trait name)"
                        .to_string(),
                    *span,
                    TypeErrorKind::WrongNumberOfArgs,
                );
            } else if !matches!(arg_tys[0], Type::Str | Type::Error) {
                self.type_error(
                    "reflection method `derives` expects a `String` trait name".to_string(),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            }
            return Type::Bool;
        }
        if !args.is_empty() {
            self.type_error(
                format!("reflection method `{method}` takes no arguments"),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
        }
        let named = |n: &str| Type::Named {
            name: n.to_string(),
            args: vec![],
        };
        let vec_of = |el: Type| Type::Named {
            name: "Vec".to_string(),
            args: vec![el],
        };
        match method {
            "name" => Type::Str,
            "is_struct" | "is_enum" | "is_union" | "is_distinct" | "is_generic" => Type::Bool,
            "fields" => vec_of(named("Field")),
            "variants" => vec_of(named("Variant")),
            // The type's own `#[...]` attributes, rendered as `Field.attrs`
            // renders a field's (`serde(tag: "type")`).
            "attributes" => vec_of(Type::Str),
            // The type's own type parameters, by name.
            "generic_params" => vec_of(Type::Str),
            // `element_type()` peels one generic argument (e.g. `Vec[T]` → `T`)
            // and yields it as a `Type` pseudovalue, so a derive can reflect on
            // a repeated field's element. A non-generic type returns itself.
            // `key_type()` / `value_type()` peel the 1st / 2nd argument of a
            // two-parameter type like `Map[K, V]`.
            "element_type" | "key_type" | "value_type" => named("Type"),
            // A `Type` is a name, so its copy is itself (a derive copies one
            // out of a borrowed `Field` / `Variant`, v2 core §3.7).
            "clone" => named("Type"),
            // Unreachable: caller gates on `is_reflection_method`.
            _ => Type::Error,
        }
    }

    /// B-2026-08-08-2 — strip the parser's `Ref` from a `frozen` PARAMETER used
    /// as a container element.
    ///
    /// `frozen T` is spelled `ref T` after parsing (see
    /// `current_fn_frozen_params` for why), so `work.push(root)` with `root:
    /// frozen Node` reports `expected 'Node', found 'ref Node'` — a mismatch
    /// against a type the author did not write, at a site the OWNERSHIP pass
    /// already admits (B-2026-08-01-33 stage 3c proves the container is
    /// contained, uniformly frozen, and outlived by the element's owner).
    ///
    /// DELIBERATELY NOT A GENERAL COERCION. It fires only when the argument is
    /// a bare identifier naming a `frozen` parameter of the function being
    /// checked, and only strips one `Ref` whose inner type matches what the
    /// slot wants. An ordinary `ref` parameter is untouched: storing a plain
    /// borrow in a container is the double-free `types_compatible`'s `Ref` rule
    /// exists to stop (B-2026-07-18-31), and nothing here relaxes it.
    ///
    /// Admitting the TYPE is not admitting the STORE. Every position this
    /// unblocks is still judged by the frozen-escape walk, which reports the
    /// ones it does not model — a `Map` insert and a `VecDeque` push both still
    /// fail there, and this only stops them failing twice with one of the two
    /// messages naming a type nobody wrote.
    pub(super) fn deref_frozen_param_arg(&self, arg: &Expr, arg_ty: Type, slot: &Type) -> Type {
        let ExprKind::Identifier(name) = &arg.kind else {
            return arg_ty;
        };
        if !self.current_fn_frozen_params.contains(name.as_str()) {
            return arg_ty;
        }
        match &arg_ty {
            Type::Ref(inner) if crate::typechecker::types_compatible(inner, slot) => {
                (**inner).clone()
            }
            _ => arg_ty,
        }
    }

    /// A receiver whose numbers no use has fixed yet (`v` after
    /// `let mut v = Vec.new(); v.push(1);`) takes their defaults before a
    /// method only an impl for one instantiation has is looked up
    /// (`impl Redu for Vec[i64]`): picking that impl needs the type now
    /// (design.md § Type inference, B-2026-11-07-3).
    fn settle_receiver_for_specialized_impl(&mut self, object: &Expr, method: &str) {
        // A binding's read is idempotent, so reading it here first is free.
        if !matches!(object.kind, ExprKind::Identifier(_)) {
            return;
        }
        let specialized =
            |i: &super::env::ImplInfo| !i.target_args.is_empty() && i.methods.contains_key(method);
        if !self.env.impls.iter().any(specialized) {
            return;
        }
        let t = self.infer_expr_open(object);
        let t = self.resolved_now(&t);
        let mut ids = Vec::new();
        super::exprs::type_var_ids(&t, &mut ids);
        if !ids
            .iter()
            .any(|id| super::inference::literal_var_kind(*id).is_some())
        {
            return;
        }
        let head = match Self::peel_borrow(&t) {
            Type::Named { name, .. } => name.clone(),
            _ => return,
        };
        if self
            .env
            .impls
            .iter()
            .any(|i| i.target_type == head && specialized(i))
        {
            self.settle_literals(&t);
        }
    }

    /// `Identity.of(x)` keys a handle by identity (design.md § Shared
    /// types "Identity keys", B-2026-11-21-55): `x` must be a `shared` or
    /// `sync` handle. A value has no identity to key by, so any other `T`
    /// is refused here, where the key is made. A program's own `Identity`
    /// replaces the library's, and keeps its own rules.
    pub(super) fn refuse_identity_of_value(&mut self, args: &[CallArg], ty: &Type) {
        let Type::Named { name, args: targs } = self.resolved_now(ty) else {
            return;
        };
        let ([t], [arg]) = (targs.as_slice(), args) else {
            return;
        };
        // The library's: one private field `handle` of its one parameter.
        let library = self.env.structs.get("Identity").is_some_and(|s| {
            matches!(s.fields.as_slice(), [(f, _, false)] if f == "handle")
                && s.generic_params.len() == 1
        });
        if name != "Identity" || !library {
            return;
        }
        let t = match t {
            Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
            t => t.clone(),
        };
        if matches!(t, Type::Shared(_) | Type::Error | Type::TypeVar(_)) {
            return;
        }
        self.type_error(
            format!(
                "`Identity[T]` keys a `shared` or `sync` handle by identity; `{}` is not a \
                 handle, so it has no identity to key by. Key the table by the value itself \
                 (`Map[{}, V]`), which compares with `==`",
                type_display(&t),
                type_display(&t)
            ),
            arg.value.span,
            TypeErrorKind::TraitBoundNotSatisfied,
        );
    }

    /// `v.windows(k).into_iter()` and `v.chunks(k).into_iter()` on a `Vec`
    /// or a `Slice` are the library's lazy `SliceRuns[T]` rather than a walk
    /// of the collected `Vec[Slice[T]]` (B-2026-11-20-109): the runs are
    /// cut as they are asked for, and a chain over them allocates nothing.
    /// The items are the same views, front to back, and the iterator has the
    /// same `DoubleEndedIterator` and `ExactSizeIterator` surface. A stored
    /// `windows(k)` keeps its documented `Vec` type.
    fn note_lazy_runs(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        args_close_span: &Span,
        ty: Type,
        errors_before: usize,
    ) -> Type {
        if self.errors.len() > errors_before {
            return ty;
        }
        match method {
            "windows" | "chunks" if args.len() == 1 => {
                let recv = self
                    .expr_types
                    .get(&SpanKey::from_span(&object.span))
                    .map(|t| self.resolved_now(t));
                let mut recv = match recv {
                    Some(t) => t,
                    None => return ty,
                };
                while let Type::Ref(inner) | Type::MutRef(inner) = recv {
                    recv = *inner;
                }
                let builtin = match &recv {
                    Type::Slice { .. } => true,
                    Type::Named { name, args } => name == "Vec" && args.len() == 1,
                    _ => false,
                };
                if builtin {
                    self.builtin_run_calls
                        .insert(SpanKey::from_span(args_close_span));
                }
                ty
            }
            "into_iter" if args.is_empty() => {
                let ExprKind::MethodCall {
                    method: m,
                    args: a,
                    args_close_span: c,
                    ..
                } = &object.kind
                else {
                    return ty;
                };
                if !matches!(m.as_str(), "windows" | "chunks")
                    || a.len() != 1
                    || !self.builtin_run_calls.contains(&SpanKey::from_span(c))
                    || !self.env.structs.contains_key("SliceRuns")
                {
                    return ty;
                }
                let element = match self.resolved_now(&ty) {
                    Type::Named { name, args } if name == "VecIntoIter" && args.len() == 1 => {
                        match &args[0] {
                            Type::Slice {
                                element,
                                mutable: false,
                            } => (**element).clone(),
                            _ => return ty,
                        }
                    }
                    _ => return ty,
                };
                self.lazy_run_calls.insert(object.id);
                Type::Named {
                    name: "SliceRuns".to_string(),
                    args: vec![element],
                }
            }
            _ => ty,
        }
    }

    pub(super) fn infer_method_call(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        args_close_span: &Span,
    ) -> Type {
        if method == "split"
            && args.is_empty()
            && matches!(
                object.kind,
                ExprKind::Identifier(_) | ExprKind::StringLit(_)
            )
        {
            if let Some(t) = self.python_split_without_separator(object, args_close_span) {
                return t;
            }
        }
        // `v.position(|x| ...)` is the iterator predicate form; the
        // sequence method takes a value (B-2026-12-25-11).
        if method == "position"
            && args.len() == 1
            && matches!(args[0].value.kind, ExprKind::Closure { .. })
            && {
                let recv_ty = self.infer_expr(object);
                matches!(recv_ty, Type::Array { .. } | Type::Slice { .. })
                    || matches!(&recv_ty, Type::Named { name, .. } if matches!(name.as_str(), "Vec" | "Slice" | "VecDeque"))
            }
        {
            let recv = Self::iter_hint_receiver(object);
            self.iter_hint_error(
                object,
                format!(
                    "no method 'position' taking a predicate: iterator terminals require an explicit `.iter()` — write `{recv}.iter().position(...)`"
                ),
                *span,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }
        if method == super::py_go_habits::PYTHON_IN || method == super::py_go_habits::PYTHON_NOT_IN
        {
            let negated = method == super::py_go_habits::PYTHON_NOT_IN;
            return self.check_python_membership(object, negated, args, span);
        }
        let ends = (
            super::expr_ops::appended_cast_end_offset(object),
            args.iter()
                .map(|a| super::expr_ops::appended_cast_end_offset(&a.value))
                .collect(),
        );
        self.method_call_ends.push(ends);
        self.note_literal_push(object, method, args);
        self.note_literal_map_value(object, method, args);
        self.note_d5_ref_fill(object, method, args);
        self.note_last_mut_receiver(object, args);
        // The dependency traits the file this call is written in does not
        // import supply none of its methods (B-2026-11-16-180).
        if !self.trait_scopes.is_empty() {
            self.env.hidden_traits = self.trait_scopes.at(span.offset);
        }
        let errors_before = self.errors.len();
        self.call_receiver_roots
            .push(super::exprs::clone_place_root(object).map(str::to_string));
        let fold = self.enter_fold_seed(method, args);
        let ranges = self.enter_range_closures(object, method, args);
        let item_params = self.enter_item_literal_params(object, method, args);
        if method == "collect" && args.is_empty() {
            // Before the call is checked: its `FromIterator` bound is
            // refused inside.
            let end = args_close_span.offset + args_close_span.length;
            let whole = Span {
                length: end.saturating_sub(object.span.offset),
                ..object.span
            };
            self.note_range_collect(object, &[*span, whole]);
        }
        let ty = self.infer_method_call_inner(object, method, args, span, args_close_span);
        let ty = self.note_lazy_runs(object, method, args, args_close_span, ty, errors_before);
        if method == "ct_eq" && self.errors.len() == errors_before {
            self.refuse_ct_eq_payload(object, span);
        }
        self.range_param_sources.truncate(ranges);
        self.leave_item_literal_params(item_params);
        self.leave_fold_seed(fold);
        self.note_open_receiver_call(object, method, &ty, errors_before);
        self.call_receiver_roots.pop();
        self.method_call_ends.pop();
        if method == "collect" && args.is_empty() {
            let item = self
                .expr_types
                .get(&SpanKey::from_span(&object.span))
                .map(|t| self.resolved_now(t))
                .and_then(|t| self.library_iter_item_type(&t));
            if let Some(item) = item {
                // `v.iter().map(|x| Some(x)).collect()` into an
                // `Option[Vec[i64]]` is refused (iterators.md § collect):
                // only the item is read as a value, not the `ref i64`
                // inside the `Some`. Inference solves that payload from
                // the collect target and reads the scalar as its value,
                // so the recorded item spells the payload as the closure
                // yields it, for the bound check to refuse.
                let item = self.wrapped_ref_payload_item(object, item);
                let end = args_close_span.offset + args_close_span.length;
                let whole = Span {
                    length: end.saturating_sub(object.span.offset),
                    ..object.span
                };
                self.collect_items.insert(SpanKey::from_span(&whole), item);
            }
        }
        if matches!(method, "min_by_key" | "max_by_key") && args.len() == 1 {
            self.check_key_borrows_item(object, method, &args[0].value);
        }
        self.core_reject_temp_into_view_elements(object, method, args, errors_before);
        self.core_note_lent_into_view_elements(object, method, args);
        if method == "scan" && args.len() == 2 && self.errors.len() > errors_before {
            self.explain_rust_scan(args, errors_before);
        }
        if method == "scan" && args.len() == 2 && self.errors.len() > errors_before {
            self.explain_borrowed_scan_seed(args, errors_before);
        }
        if self.errors.len() > errors_before {
            self.foreign_method_twin(object, method, args, args_close_span, errors_before);
            self.fix_option_map_err(object, method, args, errors_before);
            self.fix_method_typo(object, method, args, args_close_span, errors_before);
            self.drop_unknown_method_cascade(method, args, errors_before);
        }
        if self.errors.len() > errors_before && matches!(method, "body" | "with_body") {
            self.fix_body_bytes(object, method, args, errors_before);
        }
        if self.errors.len() > errors_before {
            let end = args_close_span.offset + args_close_span.length;
            let whole = Span {
                length: end.saturating_sub(object.span.offset),
                ..object.span
            };
            self.explain_rust_binary_search_call(object, method, args, whole, errors_before);
        }
        ty
    }

    /// `Secret[T].ct_eq` compares bytes in constant time, so it is defined
    /// only where `T` is bytes: `Secret[String]` and `Secret[Vec[u8]]`
    /// (secret.md). Any other `T` would compare by its `Eq`, which exits at
    /// the first difference and leaks where it was. The receiver is judged
    /// at the end of `check`, once an inferred `T` is settled.
    fn refuse_ct_eq_payload(&mut self, object: &Expr, span: &Span) {
        if let Some(recv) = self.expr_types.get(&SpanKey::from_span(&object.span)) {
            let recv = recv.clone();
            self.deferred_ct_eq.push((recv, *span));
        }
    }

    pub(super) fn discharge_deferred_ct_eq(&mut self) {
        for (recv, span) in std::mem::take(&mut self.deferred_ct_eq) {
            let mut recv = self.resolved_now(&recv);
            while let Type::Ref(inner) | Type::MutRef(inner) = recv {
                recv = *inner;
            }
            let Type::Named { name, args } = &recv else {
                continue;
            };
            if name != "Secret" || args.len() != 1 {
                continue;
            }
            let payload = self.resolved_now(&args[0]);
            let bytes = match &payload {
                Type::Str => true,
                Type::Named { name, args } if name == "Vec" => match args.as_slice() {
                    [Type::UInt(UIntSize::U8)] => true,
                    [Type::TypeVar(v)] => super::inference::literal_var_kind(*v).is_none(),
                    _ => false,
                },
                Type::TypeVar(v) => super::inference::literal_var_kind(*v).is_none(),
                Type::Error => true,
                _ => false,
            };
            if bytes {
                continue;
            }
            let shown = match &payload {
                Type::TypeVar(v) => match super::inference::literal_var_kind(*v) {
                    Some(super::inference::LiteralKind::Float) => "Secret[f64]".to_string(),
                    _ => "Secret[i64]".to_string(),
                },
                _ => type_display(&recv),
            };
            let msg = format!(
                "no method 'ct_eq' on type '{shown}': the constant-time comparison is defined \
                 only for Secret[String] and Secret[Vec[u8]], since it compares bytes; reveal \
                 the value with `.expose()` and compare it with `==` if its timing need not \
                 be constant"
            );
            self.type_error(msg, span, TypeErrorKind::NoMethodFound);
        }
    }

    /// Kata 2284: `m.into_iter().max_by_key(|(name, total)| (total, name))`.
    /// The key borrows the item it is given, and `min_by_key` /
    /// `max_by_key` keep the best key beside the best item while they move
    /// the item, so a key holding a borrow of an owned item cannot be kept.
    /// It passed check and failed borrowck inside the library's body. A
    /// borrowed part of the key's tail that is a binding of the closure's
    /// parameter gets `.clone()` (B-2026-11-18-84).
    /// The item a `collect` receiver yields when it is a `map` whose
    /// closure tail wraps a borrowed `Copy` value in `Some` / `Ok` /
    /// `Err`: the item with its payload spelled as that `ref`, whatever
    /// inference later solves it to. Any other receiver keeps `item`.
    fn wrapped_ref_payload_item(&self, object: &Expr, item: Type) -> Type {
        let mut recv = object;
        let closure = loop {
            match &recv.kind {
                ExprKind::MethodCall {
                    object: inner,
                    method,
                    args,
                    ..
                } if method == "map" && args.len() == 1 => break &args[0].value,
                ExprKind::MethodCall {
                    object: inner,
                    method,
                    ..
                } if matches!(
                    method.as_str(),
                    "filter" | "inspect" | "take" | "skip" | "rev"
                ) =>
                {
                    recv = inner;
                }
                _ => return item,
            }
        };
        let ExprKind::Closure { body, .. } = &closure.kind else {
            return item;
        };
        let tail = match &body.kind {
            ExprKind::Block(block) => match &block.final_expr {
                Some(e) => e.as_ref(),
                None => return item,
            },
            _ => body.as_ref(),
        };
        let ExprKind::Call { callee, args } = &tail.kind else {
            return item;
        };
        let ExprKind::Identifier(ctor) = &callee.kind else {
            return item;
        };
        let wrapper = match ctor.as_str() {
            "Some" => "Option",
            "Ok" | "Err" => "Result",
            _ => return item,
        };
        if args.len() != 1 {
            return item;
        }
        let Some(payload) = self
            .expr_types
            .get(&SpanKey::from_span(&args[0].value.span))
            .map(|t| self.resolved_now(t))
        else {
            return item;
        };
        let (Type::Ref(inner) | Type::MutRef(inner)) = &payload else {
            return item;
        };
        if !self.is_copy_type_during_check(inner) {
            return item;
        }
        match item {
            Type::Named { name, mut args } if name == wrapper && !args.is_empty() => {
                args[0] = payload;
                Type::Named { name, args }
            }
            other => other,
        }
    }

    fn check_key_borrows_item(&mut self, object: &Expr, method: &str, key: &Expr) {
        let Some(item) = self.library_iter_item(object) else {
            return;
        };
        if matches!(item, Type::Ref(_) | Type::MutRef(_)) {
            return;
        }
        let ExprKind::Closure { params, body, .. } = &key.kind else {
            return;
        };
        let names: Vec<String> = params
            .iter()
            .flat_map(|p| p.pattern.binding_names())
            .collect();
        let mut tail = body.as_ref();
        while let ExprKind::Block(b) = &tail.kind {
            match &b.final_expr {
                Some(e) => tail = e,
                None => return,
            }
        }
        let parts: Vec<&Expr> = match &tail.kind {
            ExprKind::Tuple(items) => items.iter().collect(),
            _ => vec![tail],
        };
        for part in parts {
            let ExprKind::Identifier(n) = &part.kind else {
                continue;
            };
            if !names.contains(n) {
                continue;
            }
            let Some(ty) = self.expr_types.get(&SpanKey::from_span(&part.span)) else {
                continue;
            };
            let (Type::Ref(inner) | Type::MutRef(inner)) =
                resolve_type_var_top(ty, &self.env.substitutions)
            else {
                continue;
            };
            if self.reads_as_value(&inner) {
                continue;
            }
            self.type_error_with_fix_it(
                format!(
                    "`{method}`'s key cannot keep a borrow of the item it is given: `{n}` is a \
                     `ref {}` into an item `{method}` moves while it keeps the best key. \
                     Write `{n}.clone()` to key on a copy",
                    type_display(&inner)
                ),
                part.span,
                TypeErrorKind::TypeMismatch,
                super::FixIt {
                    span: Span {
                        offset: part.span.offset + part.span.length,
                        length: 0,
                        ..part.span
                    },
                    replacement: ".clone()".to_string(),
                },
            );
        }
    }

    /// An unknown method's "did you mean 'len'?" carries the rename, as a
    /// name's or a type's does (B-2026-11-14-8). The edit rewrites `.lenn(` to
    /// `.len(`, and is offered only when the text between the receiver and
    /// the first argument (or the closing `)`) is exactly that, so a call
    /// split over lines or written `?.` keeps its layout and gets no edit.
    /// `rb.body(bytes)` / `req.with_body(bytes)` with a `Vec[u8]`: the
    /// byte twin is `body_bytes` / `with_bytes`, which the fix names; a
    /// `Slice[u8]` or `Array[u8, N]` gets help naming its `.to_vec()`
    /// (review ruling 2026-11-25, B-2026-11-25-80).
    fn fix_body_bytes(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        errors_before: usize,
    ) {
        let [arg] = args else {
            return;
        };
        let recv = self
            .expr_types
            .get(&SpanKey::from_span(&object.span))
            .map(|t| self.resolved_now(t));
        let peeled = match recv {
            Some(Type::Ref(i) | Type::MutRef(i)) => *i,
            Some(t) => t,
            None => return,
        };
        let twin = match (&peeled, method) {
            (Type::Named { name, .. }, "body") if name == "RequestBuilder" => "body_bytes",
            (Type::Named { name, .. }, "with_body") if name == "Request" => "with_bytes",
            _ => return,
        };
        let from = object.span.offset + object.span.length;
        let to = arg.value.span.offset;
        let contiguous = to == from + method.len() + 2;
        for err in &mut self.errors[errors_before..] {
            if err.fix_it.is_some() || err.span != arg.value.span {
                continue;
            }
            let Some(got) = err.got.as_deref() else {
                continue;
            };
            let got = got.strip_prefix("ref ").unwrap_or(got);
            if got == "Vec[u8]" {
                err.message = format!(
                    "`{method}` takes text (a `String`); bytes go in with `{twin}`, which \
                     sends them as they are: write `.{twin}(..)`"
                );
                if contiguous {
                    err.fix_it = Some(super::FixIt {
                        span: Span {
                            offset: from,
                            length: to - from,
                            line: object.span.line,
                            column: object.span.column,
                        },
                        replacement: format!(".{twin}("),
                    });
                }
                return;
            }
            if got.starts_with("Slice[u8]") || got.starts_with("Array[u8,") {
                err.message = format!(
                    "`{method}` takes text (a `String`); bytes go in with `{twin}`, which takes \
                     a `Vec[u8]`: write `.{twin}(x.to_vec())`"
                );
                return;
            }
        }
    }

    /// B-2026-11-26-64 — `.map_err(|_| e)` on an `Option`: Rust's
    /// `u8::from_str_radix(..)` is a `Result`, Kāra's `u8.from_str_radix`
    /// an `Option` (library/core-types.md), so a ported `.map_err(..)?`
    /// lands on an `Option`. The edit-distance suggestion was `map_or`,
    /// which takes two arguments; the error-making closure belongs in
    /// `ok_or_else`. Rewritten only when the closure ignores its one
    /// parameter, so the body reads the same with none.
    fn fix_option_map_err(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        errors_before: usize,
    ) {
        if method != "map_err" || args.len() != 1 {
            return;
        }
        let head = "no method 'map_err' on type 'Option";
        let Some(i) = (errors_before..self.errors.len()).find(|&i| {
            let e = &self.errors[i];
            matches!(e.kind, TypeErrorKind::NoMethodFound) && e.message.starts_with(head)
        }) else {
            return;
        };
        let msg = "no method 'map_err' on type 'Option': `map_err` is a `Result` method, and \
                   this value is an `Option` (Kāra's `from_str_radix` gives one where Rust's \
                   gives a `Result`); `.ok_or_else(|| e)` turns `None` into \
                   `Err(e)`"
            .to_string();
        let fix = match &args[0].value.kind {
            ExprKind::Closure {
                params,
                capture_mode: None,
                body,
                ..
            } if params.len() == 1
                && params[0].ty.is_none()
                && matches!(params[0].pattern.kind, PatternKind::Wildcard) =>
            {
                let from = object.span.offset + object.span.length;
                (body.span.offset > from).then(|| super::FixIt {
                    span: Span {
                        offset: from,
                        length: body.span.offset - from,
                        line: object.span.line,
                        column: object.span.column,
                    },
                    replacement: ".ok_or_else(|| ".to_string(),
                })
            }
            _ => None,
        };
        let err = &mut self.errors[i];
        err.message = msg;
        err.fix_it = fix;
    }

    /// A method that does not exist gives its closure arguments no
    /// parameter types, so an error inside a closure body that names an
    /// unsolved type (`tuple index on non-tuple type '?T7'`) is a cascade
    /// of the unknown method, not a second mistake, and goes
    /// (B-2026-12-02-212).
    fn drop_unknown_method_cascade(
        &mut self,
        method: &str,
        args: &[CallArg],
        errors_before: usize,
    ) {
        let head = format!("no method '{method}' on type '");
        if !self.errors[errors_before..]
            .iter()
            .any(|e| matches!(e.kind, TypeErrorKind::NoMethodFound) && e.message.starts_with(&head))
        {
            return;
        }
        let closures: Vec<(usize, usize)> = args
            .iter()
            .filter(|a| matches!(a.value.kind, ExprKind::Closure { .. }))
            .map(|a| {
                (
                    a.value.span.offset,
                    a.value.span.offset + a.value.span.length,
                )
            })
            .collect();
        if closures.is_empty() {
            return;
        }
        let mut i = errors_before;
        while i < self.errors.len() {
            let e = &self.errors[i];
            let inside = closures
                .iter()
                .any(|&(a, b)| e.span.offset >= a && e.span.offset < b);
            if inside && e.message.contains("'?T") {
                self.errors.remove(i);
            } else {
                i += 1;
            }
        }
    }

    fn fix_method_typo(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        args_close_span: &Span,
        errors_before: usize,
    ) {
        let from = object.span.offset + object.span.length;
        // A parenthesized first argument, `v.psuh((1))`, starts at its `(`
        // (B-2026-11-26-16).
        let to = args
            .first()
            .map_or(args_close_span.offset, |a| self.written_start(&a.value));
        if to != from + method.len() + 2 {
            return;
        }
        let head = format!("no method '{method}' on type '");
        for err in &mut self.errors[errors_before..] {
            if err.fix_it.is_some()
                || !matches!(err.kind, TypeErrorKind::NoMethodFound)
                || !err.message.starts_with(&head)
            {
                continue;
            }
            let Some(rest) = err.message.split("did you mean '").nth(1) else {
                continue;
            };
            let Some(suggestion) = rest.split('\'').next() else {
                continue;
            };
            if suggestion.is_empty() || !suggestion.chars().all(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            err.fix_it = Some(super::FixIt {
                span: Span {
                    offset: from,
                    length: to - from,
                    line: object.span.line,
                    column: object.span.column,
                },
                replacement: format!(".{suggestion}("),
            });
            return;
        }
    }

    /// Where `e` starts in the source: its node's start, or the `(` of
    /// parentheses around it or around its leftmost operand
    /// (`(1 + 2) * 3`), which leave no node ([`crate::ast::Program::paren_starts`]).
    pub(super) fn written_start(&self, e: &Expr) -> usize {
        let own = self
            .program
            .paren_starts
            .get(&SpanKey::from_span(&e.span))
            .copied()
            .unwrap_or(e.span.offset);
        let left = match &e.kind {
            ExprKind::Binary { left, .. } => Some(left),
            ExprKind::MethodCall { object, .. }
            | ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => Some(object),
            ExprKind::Cast { expr, .. } => Some(expr),
            _ => None,
        };
        left.map_or(own, |l| own.min(self.written_start(l)))
    }

    /// `None`, `Some(x)`, `Ok(x)`, `Err(e)`, written bare.
    fn is_bare_constructor(e: &Expr) -> bool {
        fn name(e: &Expr) -> Option<&str> {
            match &e.kind {
                ExprKind::Identifier(n) => Some(n),
                ExprKind::Path {
                    segments,
                    generic_args: None,
                } if segments.len() == 1 => Some(&segments[0]),
                _ => None,
            }
        }
        match &e.kind {
            ExprKind::Call { callee, .. } => {
                matches!(name(callee), Some("Some" | "Ok" | "Err"))
            }
            _ => name(e) == Some("None"),
        }
    }

    fn infer_method_call_inner(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        // The closing-paren span of the call (`)` token). A leaf span that is
        // NEVER aliased by an outer expr — unlike `span`, which the parser sets
        // equal to the receiver's span, so the generic `infer_expr` post-record
        // (and any outer chained `MethodCall`) clobbers `expr_types[span]` with
        // the call's RESULT type. Receiver-width-dependent methods whose result
        // type differs from the receiver (`count_ones`/`leading_zeros`/
        // `trailing_zeros` → i64) stash the receiver type here so the
        // interpreter can recover the exact width. See `pow` / the bit-intrinsic
        // arms below.
        args_close_span: &Span,
    ) -> Type {
        if let Some(t) = self.mend_old_read_to_string(object, method, args, args_close_span) {
            return t;
        }
        if let Some(t) = self.mend_rust_lib_chain(object, method, args, args_close_span) {
            return t;
        }
        if let Some(t) = self.explain_old_ws_recv(object, method, args) {
            return t;
        }
        self.settle_receiver_for_specialized_impl(object, method);
        self.note_timeout_duration_arg(method, args);
        if let ("drain", [arg]) = (method, args) {
            if let Some(t) = self.drain_range_spelling(object, &arg.value) {
                return t;
            }
        }
        // A `std.log` field call the rewrite made (`crate::log_calls`): its
        // key literal is the label, at the call's own start, which no
        // written call can be.
        if let ("field", [key, value]) = (method, args) {
            if let ExprKind::StringLit(label) = &key.value.kind {
                if key.value.span.offset == span.offset && key.value.span.length == label.len() {
                    self.log_fields.insert(
                        SpanKey::from_span(span),
                        (
                            label.clone(),
                            value.value.span,
                            crate::formatter::render_expr_one_line(&value.value),
                        ),
                    );
                }
            }
        }
        if method == "flatten" && args.is_empty() {
            if let Some(end) = Self::receiver_end(object) {
                let close = args_close_span.offset + args_close_span.length;
                if close > end {
                    self.flatten_calls.insert(
                        SpanKey::from_span(span),
                        Span {
                            offset: end,
                            length: close - end,
                            line: args_close_span.line,
                            column: args_close_span.column,
                        },
                    );
                }
            }
        }
        // `Trait.method(x, ..)` / `Type.method(x, ..)`: the receiver form
        // `x.method(..)` (B-2026-10-28-17).
        if let ExprKind::Identifier(name) = &object.kind {
            if let Some(t) = self.try_ufcs_method(name, method, args, span, args_close_span) {
                return t;
            }
        }
        if let Some(t) = self.try_ufcs_trait_instance(object, method, args, span, args_close_span) {
            return t;
        }
        // Comptime stdlib modules (substrate 3): `ast.expr(s)` /
        // `compiler.error(msg)` parse as method calls on the lowercase module
        // identifier. Route them to the comptime-module typing (which gates on
        // comptime context) before the receiver is typed as a value.
        if let ExprKind::Identifier(module) = &object.kind {
            if module == "ast" || module == "compiler" {
                if let Some(ret) = self.comptime_module_call_type(module, method, args, span) {
                    self.record_expr_type(span, &ret);
                    return ret;
                }
            }
        }

        // GPU dispatch (spike slice-0c): `gpu.dispatch(kernel, buffer)` parses
        // as a method call on the lowercase magic module `gpu` (registered by
        // the resolver alongside `ast` / `process`). Type it as the element-wise
        // map it is — validate the `#[gpu]` kernel + `Vec[f32]` buffer, bake the
        // WGSL for codegen — before the receiver is typed as a value. `gpu` is a
        // resolver-reserved module name (like `ast` / `process`), so this never
        // shadows a user binding.
        if let ExprKind::Identifier(module) = &object.kind {
            // B-2026-10-22-21: GPU compute goes to the archive with the
            // legacy backend, so the v2 check names it rather than let a
            // program reach an internal MIR error.
            if module == "gpu" && self.cli_lint_overrides.strict_core {
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                self.type_error(
                    format!(
                        "`gpu.{method}` is not available: GPU compute (`gpu.*` and `#[gpu]` \
                         kernels) is not in 0.8"
                    ),
                    *span,
                    TypeErrorKind::ArchivedWithLegacy,
                );
                return Type::Error;
            }
            if module == "gpu" && method == "dispatch" {
                return self.infer_gpu_dispatch(args, span);
            }
            // GPU-SLIP-4b-2: resident device buffers. `gpu.upload(vec)` moves a
            // SoA `Vec[S]` to the GPU and returns an owned `GpuBuffer[S]` handle;
            // `gpu.download(buf)` moves the handle back to a `Vec[S]`. Both are
            // magic-module method calls whose arg defaults to a move (the buffer
            // is consumed), matching the owner-decided move semantics.
            if module == "gpu" && method == "upload" {
                return self.infer_gpu_upload(args, span);
            }
            if module == "gpu" && method == "download" {
                return self.infer_gpu_download(args, span);
            }
            // B-2026-08-19-10 slice 1: whole-buffer REDUCTIONS. Unlike
            // `dispatch`, these return a SCALAR — the shape that made sum /
            // prod / dot impossible to express while `dispatch` was the entire
            // GPU surface. No kernel argument: the operation is named, so its
            // associativity is ours to guarantee rather than the user's to
            // promise (an arbitrary combiner cannot be checked for it).
            if module == "gpu" && method == "sum" {
                return self.infer_gpu_reduce(args, span, ReduceOp::Sum, "sum");
            }
            if module == "gpu" && method == "prod" {
                return self.infer_gpu_reduce(args, span, ReduceOp::Prod, "prod");
            }
            // `min`/`max` return `Option[f32]`, not `f32` — an empty buffer has
            // no minimum, and `Stats.min` / `Vec.min` already answer `None`
            // there. Matching them keeps "swap `v.min()` for `gpu.min(v)`" an
            // honest refactor rather than a signature change.
            if module == "gpu" && method == "min" {
                return self.infer_gpu_reduce(args, span, ReduceOp::Min, "min");
            }
            if module == "gpu" && method == "max" {
                return self.infer_gpu_reduce(args, span, ReduceOp::Max, "max");
            }
            // `mean` is `sum / n`: same shader, same tree, one host-side
            // divide afterwards. Fallible for the same reason min/max are —
            // the mean of nothing is not a number.
            if module == "gpu" && method == "mean" {
                return self.infer_gpu_reduce(args, span, ReduceOp::Mean, "mean");
            }
            // `dot` is the one reduction that reads TWO buffers, so it has its
            // own inference rather than a wider `infer_gpu_reduce`.
            if module == "gpu" && method == "dot" {
                return self.infer_gpu_dot(args, span);
            }
            // Variance is genuinely TWO PASSES, so it needs its own inference
            // and two shaders — the deviation kernel and the sum kernel that
            // both folds its partials and computes the mean in the first
            // place.
            if module == "gpu" && method == "variance" {
                return self.infer_gpu_variance(args, span, false, "variance");
            }
            if module == "gpu" && method == "stddev" {
                return self.infer_gpu_variance(args, span, true, "stddev");
            }
            // The one GPU op whose result is a BUFFER rather than a scalar,
            // and the only one that is not a fold — so it neither returns
            // `Option` (an empty prefix sum is the empty Vec, not "no
            // answer") nor shares any of the reduce inference.
            if module == "gpu" && method == "prefix_sum" {
                return self.infer_gpu_prefix_sum(args, span);
            }
            // The only GPU op that takes TENSORS rather than `Vec`s, because
            // it is the only one whose meaning depends on a SHAPE — and the
            // shape already lives in `Tensor[f32, [m, k]]`'s type.
            if module == "gpu" && method == "matmul" {
                return self.infer_gpu_matmul(args, span);
            }
            // The Arg family reports an INDEX, so it needs two shaders and a
            // result type unrelated to the element type.
            if module == "gpu" && method == "argmin" {
                return self.infer_gpu_arg(args, span, ReduceOp::Argmin, "argmin");
            }
            if module == "gpu" && method == "argmax" {
                return self.infer_gpu_arg(args, span, ReduceOp::Argmax, "argmax");
            }
        }

        // Critical sections (design.md § Critical sections):
        // `critical_section.acquire()` parses as a method call on the
        // lowercase magic module `critical_section` (registered by the
        // resolver alongside `ptr` / `gpu`). Type it as the RAII guard
        // constructor it is — zero args, returns `CriticalSectionGuard` —
        // before the receiver is typed as a value. Skipped when a local
        // binding shadows `critical_section` (prelude-shadow rule, mirroring
        // the `ptr` guard below).
        if let ExprKind::Identifier(module) = &object.kind {
            if module == "critical_section"
                && method == "acquire"
                && self.local_scope.lookup("critical_section").is_none()
            {
                return self.infer_critical_section_acquire(args, span);
            }
        }

        // Fallible-allocation companions (phase-8-stdlib-floor item 2). A
        // `try_<base>` instance method on a builtin collection types
        // identically to its panicking `<base>` counterpart but returns
        // `Result[<base-ret>, AllocError]`. Recursing into the base method
        // reuses its argument validation + return-type synthesis verbatim;
        // `infer_expr(object)` is idempotent (the property the `spawn` intercept
        // below relies on) so the receiver double-inference is side-effect-free.
        // Gated on a builtin-collection receiver so a user type that happens to
        // define `try_push` / `try_clone` / … is never shadowed.
        if let Some(base) = crate::fallible_alloc::instance_companion_base(method) {
            if self.receiver_is_alloc_collection(object) {
                let outer = std::mem::replace(&mut self.core_try_companion, true);
                let base_ret = self.infer_method_call(object, base, args, span, args_close_span);
                self.core_try_companion = outer;
                if base_ret == Type::Error {
                    return Type::Error;
                }
                let result_ty = self.result_alloc_error_type(base_ret);
                self.record_expr_type(span, &result_ty);
                return result_ty;
            }
        }

        // Phase 6 line 170 slice 3a — cross-task-safe boundary check at
        // `tg.spawn(closure)` call sites. Fires before any other dispatch
        // so the outer-scope snapshot taken inside
        // `check_cross_task_safe_captures` reflects the scope at the
        // call site, before the closure body's typecheck pushes its
        // own params. Gated on `method == "spawn"` + receiver type
        // resolving to `TaskGroup` so the check only fires on the
        // intended call shape. `infer_expr` on the receiver is
        // idempotent for an already-typechecked identifier (the
        // expr_types entry is just re-asserted), so the pre-inference
        // here has no side-effect downstream of the dispatch fallthrough.
        // A group handed in as a parameter is read through its borrow
        // (`g: TaskGroup` is a `ref TaskGroup`), and its tasks are the same
        // boundary (B-2026-11-19-86).
        if method == "spawn" && args.len() == 1 {
            if let ExprKind::Closure { .. } = &args[0].value.kind {
                let recv_ty = self.infer_expr(object);
                if let Type::Named { name, .. } = Self::peel_borrow(&recv_ty) {
                    if name == "TaskGroup" || name == "IsolatingGroup" {
                        let what = format!("{name}.spawn");
                        self.check_cross_task_safe_captures(&args[0].value, span, &what);
                    }
                }
            } else {
                let recv_ty = self.infer_expr(object);
                if let Type::Named { name, .. } = Self::peel_borrow(&recv_ty) {
                    if name == "TaskGroup" || name == "IsolatingGroup" {
                        let what = format!("{name}.spawn");
                        self.check_spawned_fn_value(&args[0].value, span, &what);
                    }
                }
            }
        }

        // `slot.upgrade()` on a `weak` slot is the slot's read, which already
        // upgrades it to an `Option` (design.md § Cycles and `weak`:
        // "`.upgrade()` does the same as reading the field";
        // B-2026-10-26-4). The receiver must be the slot itself, not a value
        // computed from one.
        if method == "upgrade"
            && args.is_empty()
            && matches!(
                object.kind,
                ExprKind::Identifier(_) | ExprKind::FieldAccess { .. } | ExprKind::Index { .. }
            )
        {
            let recv_ty = self.infer_expr(object);
            if self
                .weak_slot_reads
                .contains(&SpanKey::from_span(&object.span))
            {
                self.record_expr_type(span, &recv_ty);
                return recv_ty;
            }
        }

        // Record the result type `T` of a `TaskHandle[T].join()` so codegen
        // sizes the cross-task result transfer for a NON-scalar `T` (a
        // `Vec`/`String`/struct spawn return). Without this the join lowering
        // reads `i64`-shaped bytes from the runtime result buffer, so a heap
        // return comes back as garbage and traps. `infer_expr(object)` is
        // idempotent for an already-typechecked receiver (re-asserts its
        // expr_types entry), so this read has no downstream side effect; the
        // normal generic-impl dispatch below still computes the call's type.
        // Mirrors the `spawn` intercept above and the channel-elem recording
        // in `stdlib_io.rs`.
        if method == "join" && args.is_empty() {
            let recv_ty = self.infer_expr(object);
            let handle_inner = match &recv_ty {
                Type::Named { name, args: targs } if name == "TaskHandle" && targs.len() == 1 => {
                    Some(targs[0].clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Named { name, args: targs }
                        if name == "TaskHandle" && targs.len() == 1 =>
                    {
                        Some(targs[0].clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(t) = handle_inner {
                let resolved = resolve_type_var_top(&t, &self.env.substitutions);
                let te = Self::type_to_type_expr(&resolved);
                self.task_join_return_types
                    .insert(SpanKey::from_span(span), te);
            }
        }

        // SIMD static constructors — `Vector[T, N].splat(x)` and
        // `Vector[T, N].from_array([..])` (design.md § Portable SIMD). The
        // receiver is the bare vector type-path (`Path { segments: ["Vector"],
        // generic_args: Some([T, N]) }`), not a value, so it must be
        // intercepted before the normal receiver-type inference below tries to
        // evaluate `Vector[T, N]` as a value and rejects it. Mirrors the
        // `Vector[T,N](...)` construction intercept in
        // `infer_explicit_generic_args_call`.
        if method == "splat"
            || method == "from_array"
            || method == "from_slice"
            || method == "load_masked"
            || method == "gather"
            || method == "cast_from"
        {
            if let ExprKind::Path {
                segments,
                generic_args: Some(ga),
            } = &object.kind
            {
                if segments.len() == 1 && segments[0] == "Vector" {
                    return match method {
                        "splat" => self.infer_vector_splat(ga, args, span),
                        "from_array" => self.infer_vector_from_array(ga, args, span),
                        "load_masked" => self.infer_vector_load_masked(ga, args, span),
                        "gather" => self.infer_vector_gather(ga, args, span),
                        "cast_from" => self.infer_vector_cast_from(ga, args, span),
                        _ => self.infer_vector_from_slice(ga, args, span),
                    };
                }
            }
        }

        // Identifier-receiver calls — the `ptr` provenance module, the other
        // prelude module paths, and type-receiver associated calls
        // (`T.method(..)`, including `From` disambiguation). Extracted to
        // `method_identifier_receiver.rs`; it keeps this position in the
        // first-match-wins chain and the block order within it.
        if let Some(t) = self.try_identifier_receiver_method(object, method, args, span) {
            return t;
        }

        // Concrete-type UFCS dispatch — `TypeName[T1, T2, ...].method(args)`.
        // Concrete-type UFCS — `TypeName[Args].method(..)`, which the
        // parser gives us as a single-segment `Path` receiver with explicit
        // generic args. Extracted to `method_identifier_receiver.rs`; it
        // keeps this position in the first-match-wins chain.
        if let Some(t) = self.try_path_receiver_method(object, method, args, span) {
            return t;
        }

        // B-2026-08-08-7 — `let v: Vec[i64] = Vec.try_with_capacity(0).unwrap()`.
        // `check_expr` publishes the binding's expected type here (see the
        // `pending_unwrap_receiver_expectation` set-site in `exprs.rs`) so the
        // fallible constructor can be CHECKED against `Result[Vec[i64], _]`
        // rather than inferred into `Result[Vec[?T], _]` — the element typevar
        // otherwise has no source and is rejected downstream.
        //
        // Pinned HERE, at the receiver, rather than by short-circuiting the
        // whole method call in `check_expr`: an early return skips the rest of
        // this function, which is what populates `method_unwrap_inner_types`.
        // A first cut did short-circuit, and the program then typechecked but
        // died in codegen with "no handler for method 'unwrap' on
        // non-identifier receiver" — the dispatcher reads exactly that table.
        // The typechecker must admit only what codegen can lower.
        let pinned_receiver = self.pending_unwrap_receiver_expectation.take();
        // The range may be a bound one, `let r = self.range(a, n)?;
        // self.bytes[r].iter_mut()` (example:rv32).
        let range_view_mutates = SLICE_MUTATING_METHODS.contains(&method)
            && matches!(&object.kind, ExprKind::Index { index, .. }
                if matches!(index.kind, ExprKind::Range { .. })
                    || matches!(self.place_type_now(index).as_ref().map(Self::peel_borrow),
                        Some(Type::Named { name, .. })
                            if matches!(name.as_str(), "Range" | "RangeInclusive" | "RangeFrom" | "RangeTo" | "RangeToInclusive")));
        let saved_mut_through = self.mut_through_param_arg;
        if range_view_mutates {
            self.mut_through_param_arg = true;
        }
        let mut obj_ty = match &pinned_receiver {
            Some(wrapped) => self.check_expr(object, wrapped),
            // A list literal iterated where it is written, `[0].into_iter()`,
            // keeps its number literals open, as `let v = [0];` does, for
            // the chain's end to fix (`.collect()` into a `Vec[i32]`;
            // design.md §8 Literals, B-2026-11-11-41).
            // Only `into_iter`: `iter`'s `ref` items of an open literal are
            // not read as values where a by-value `i64` is wanted
            // (`m.insert(k, ..)` over `[50, 10].iter()`).
            // The literal of `[..].into_iter().collect()` is checked against
            // the collected items (`TypeChecker::pinned_into_iter_literal`).
            None if method == "into_iter"
                && self
                    .pinned_into_iter_literal
                    .as_ref()
                    .is_some_and(|(id, _)| *id == object.id) =>
            {
                let (_, want) = self.pinned_into_iter_literal.take().unwrap();
                self.check_expr(object, &want)
            }
            // `iter` too when the call is itself an adapter's receiver
            // (`[1, 2].iter().map(|x| *x)`), where its items are read
            // through the chain, as `let v = [1, 2]; v.iter().map(..)` reads
            // them (B-2026-11-18-71). And `to_vec`: `[0].to_vec()` is the
            // list literal itself (design.md § Collection literals), so
            // its numbers stay open for a later use to fix and default
            // last, as `[0].into_iter()` and `Vec.filled(1, 0)` do
            // (B-2026-12-04-23).
            None if matches!(object.kind, ExprKind::ArrayLiteral(_))
                && (matches!(method, "into_iter" | "to_vec")
                    || (method == "iter" && self.iter_literal_chain == Some(object.id))) =>
            {
                let saved = self.open_collection_let.replace(object.id);
                let t = self.infer_expr(object);
                self.open_collection_let = saved;
                t
            }
            None => {
                let chained = match &object.kind {
                    ExprKind::MethodCall {
                        object: inner,
                        method: m,
                        ..
                    } if m == "iter" && matches!(inner.kind, ExprKind::ArrayLiteral(_)) => {
                        Some(inner.id)
                    }
                    _ => None,
                };
                let saved = std::mem::replace(&mut self.iter_literal_chain, chained);
                let t = self.infer_expr(object);
                self.iter_literal_chain = saved;
                t
            }
        };
        // A literal a generic call holds open (a `scan` state) is decided
        // where a method is called on it, as any other literal's read is:
        // the method is looked up on its type (`m.max(x)`, B-2026-11-11-61).
        if self
            .unbound_literal_var(Self::peel_borrow(&obj_ty))
            .is_some_and(|(id, _)| self.literal_held_open(id))
        {
            obj_ty = self.settle_literals(&obj_ty);
        }
        // A bare constructor receiver whose own parameter nothing decided
        // (`None.or(Some(3))`'s `Option[T]`) has it as a variable the
        // method's arguments solve, as a `let` of it would (B-2026-11-19-59).
        if Self::is_bare_constructor(object) {
            let (fresh, made) = self.freshen_open_enum_params(obj_ty.clone());
            if !made.is_empty() {
                self.record_node_type(object.id, &fresh);
                obj_ty = fresh;
            }
        }
        self.mut_through_param_arg = saved_mut_through;
        if obj_ty == Type::Error {
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }
        // Kata 2129: Rust's `c.to_uppercase()` is an iterator, collected into
        // a `String`; here it is a `char` (the one-scalar mapping), and the
        // full mapping Rust collects is `c.to_string().to_uppercase()`
        // (method_numeric.rs), so that rewrite is the fix.
        if method == "collect"
            && args.is_empty()
            && matches!(Self::peel_borrow(&obj_ty), Type::Char)
        {
            if let ExprKind::MethodCall {
                object: letter,
                method: case,
                args: case_args,
                ..
            } = &object.kind
            {
                if case_args.is_empty() && matches!(case.as_str(), "to_uppercase" | "to_lowercase")
                {
                    let rendered = crate::formatter::render_expr(letter);
                    let receiver = match letter.kind {
                        ExprKind::Identifier(_)
                        | ExprKind::Call { .. }
                        | ExprKind::MethodCall { .. }
                        | ExprKind::FieldAccess { .. } => rendered,
                        _ => format!("({rendered})"),
                    };
                    self.type_error_with_fix_it(
                        format!(
                            "no method 'collect' on type 'char': a char's `{case}()` is \
                             a `char` here, and the `String` Rust collects from it is \
                             `c.to_string().{case}()`"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: Span {
                                offset: object.span.offset,
                                length: args_close_span.offset + args_close_span.length
                                    - object.span.offset,
                                ..*args_close_span
                            },
                            replacement: format!("{receiver}.to_string().{case}()"),
                        },
                    );
                    return Type::Str;
                }
            }
        }
        // A call through a `dyn` value is its trait's method.
        if let Some(ty) = self.try_dyn_receiver_method(&obj_ty, method, args, span) {
            return ty;
        }
        // `concat()` over `Vec`s flattens; over `Display` elements it is
        // deprecated for `join("")` (B-2026-11-11-51). Before the library's
        // `impl[T: Display] Slice[T]` is consulted, whose bound a `Vec`
        // element fails.
        if let Some(t) =
            self.try_concat_of_sequences(object, method, args, span, args_close_span, &obj_ty)
        {
            return t;
        }
        // Rust's `copy_from_slice` is a range assignment (B-2026-11-13-15).
        if let Some(t) =
            self.try_copy_from_slice(object, method, args, span, args_close_span, &obj_ty)
        {
            return t;
        }
        // A function value has no methods: it is called. It fell through
        // every arm below to an `Error` with no diagnostic, which MIR then
        // reported as "a type that failed to check is not lowered yet"
        // (B-2026-11-03-5). `clone` gets the move-only rule
        // (design.md § Escaping function values).
        let fn_recv = match &obj_ty {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        if matches!(fn_recv, Type::Function { .. } | Type::OnceFunction { .. }) {
            for arg in args {
                self.infer_expr(&arg.value);
            }
            let shown = type_display(fn_recv);
            if method == "clone" {
                self.type_error(
                    format!(
                        "a value of function type '{shown}' is move-only; it cannot be \
                         cloned (design.md § Escaping function values). A closure literal \
                         whose captures are all `Copy` is copied by assignment \
                         (`let g = f;`); to give one function many holders, wrap it in a \
                         `shared struct`"
                    ),
                    *span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                );
            } else {
                self.type_error(
                    format!(
                        "no method '{method}' on function type '{shown}': a function \
                         value has no methods; call it as `f(..)`"
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
            }
            return Type::Error;
        }
        // Rust's unstable sorts are checked as the stable ones they are
        // refused for (kata 1051).
        let method: &str = self
            .rename_rust_unstable_sort(object, method, args, args_close_span, &obj_ty)
            .unwrap_or(method);
        // `.slice(a, b)` on a sequence is `v[a..b]` (kata 1078).
        if let Some(t) = self.reject_slice_method_on_sequence(
            object,
            method,
            args,
            span,
            args_close_span,
            &obj_ty,
        ) {
            return t;
        }

        // B-2026-11-05-3: the receivers of the builtin `Option.unwrap`, where
        // an editor offers the rewrite to `.expect("…")`. Before the library
        // dispatch below, which types a library-from-source `unwrap`.
        if method == "unwrap"
            && args.is_empty()
            && method_callee_type_name(&obj_ty).as_deref() == Some("Option")
            && object.span.offset < self.program.library_start.unwrap_or(usize::MAX)
        {
            self.option_unwrap_receivers
                .insert(crate::resolver::SpanKey::from_span(&object.span));
        }
        // `s.extend(chars.iter())`: `String`'s `Extend[char]` takes owned
        // `char`s, and an iterator lending them is read out item by item, as
        // a `Vec`'s `extend` reads a `Copy` item (B-2026-11-10-20). The MIR
        // builder knows the call by the impl it does not record.
        if method == "extend"
            && args.len() == 1
            && matches!(receiver_for_method_lookup(&obj_ty), Type::Str)
            && self.extends_by_lent_chars(&args[0].value)
        {
            return Type::Unit;
        }
        // `s.extend(v[a..b])`, Rust's `s.extend(&v[a..b])` once `karac fix`
        // has dropped the `&`: a slice is not `IntoIterator`
        // (collections.md), so a `String`'s `Extend[char]` reads it through
        // `.iter()`, which lends the `char`s the case above takes (kata
        // 1694's Rust solution, B-2026-11-20-39).
        if method == "extend"
            && args.len() == 1
            && matches!(receiver_for_method_lookup(&obj_ty), Type::Str)
        {
            if let Some(shown) = self.extends_by_a_char_slice(&args[0].value) {
                let arg = &args[0].value;
                let message = format!(
                    "`extend` on a `String` takes an iterator of `char`s or `String`s, and \
                     `{shown}` is not one: a slice is not `IntoIterator`, so read its `char`s \
                     with `.iter()`"
                );
                if matches!(
                    arg.kind,
                    ExprKind::Index { .. }
                        | ExprKind::Identifier(_)
                        | ExprKind::FieldAccess { .. }
                        | ExprKind::MethodCall { .. }
                        | ExprKind::Call { .. }
                ) {
                    self.type_error_with_fix_it(
                        message,
                        arg.span,
                        TypeErrorKind::TypeMismatch,
                        super::FixIt {
                            span: Span {
                                offset: arg.span.offset + arg.span.length,
                                length: 0,
                                ..arg.span
                            },
                            replacement: ".iter()".to_string(),
                        },
                    );
                } else {
                    self.type_error(message, arg.span, TypeErrorKind::TypeMismatch);
                }
                return Type::Unit;
            }
        }
        // A library type's method with a Kāra body (redesign A2) is typed
        // through that body's signature, so the call records the callee and
        // the method's own type arguments like any other source method.
        if self.library_methods_from_source {
            let receiver = receiver_for_method_lookup(&obj_ty);
            // An array takes a slice's library methods, viewed as one
            // (`mk().iter().count()`; B-2026-10-14-41).
            let receiver = match receiver {
                Type::Array { element, .. } => Type::Slice {
                    element,
                    mutable: false,
                },
                // So does a `Vec`, for a method neither its own impls nor the
                // builtin sequence surface have (collections.md § `Slice[T]`:
                // `v.partition_point(f)`, `v.clone_from_slice(w)`).
                Type::Named { ref name, ref args }
                    if name == "Vec"
                        && args.len() == 1
                        && !VEC_METHOD_NAMES.contains(&method)
                        && !SLICE_BUILTIN_METHODS.contains(&method)
                        && self
                            .library_source_method_owner(&receiver, method)
                            .is_none() =>
                {
                    let slice = Type::Slice {
                        element: Box::new(args[0].clone()),
                        mutable: false,
                    };
                    match self.library_source_method_owner(&slice, method) {
                        Some(_) => slice,
                        None => receiver,
                    }
                }
                other => other,
            };
            if let Some(ty) = self.library_cursor_method(&receiver, method, args, span) {
                return ty;
            }
            if let Some(type_name) = self.library_source_method_owner(&receiver, method) {
                // A library `Slice` method that changes the elements in
                // place (`rotate_left`) takes a `mut Slice[T]`, as the
                // native ones do: a read-only view, `let mut` or not, is
                // refused the same way. The receiver of a `mut ref self`
                // method of `Slice` is the mutable one (B-2026-11-15-35).
                if SLICE_MUTATING_METHODS.contains(&method)
                    && matches!(
                        Self::peel_borrow(&obj_ty),
                        Type::Slice { mutable: false, .. }
                    )
                    && !(self.current_fn_mut_self && matches!(object.kind, ExprKind::SelfValue))
                {
                    self.read_only_slice_method_error(method, object, span);
                }
                self.record_method_callee(
                    SpanKey::from_span(span),
                    format!("{type_name}.{method}"),
                );
                let recv_ty = if matches!(receiver, Type::Slice { .. }) {
                    &receiver
                } else {
                    &obj_ty
                };
                self.record_node_receiver_impl_subs(span, recv_ty, &type_name, method);
                return self.dispatch_user_impl_method(object, method, args, span, &receiver);
            }
        }

        // Raw-pointer instance methods (design.md § raw pointers).
        // Extracted to `method_pointer.rs`; it keeps this position in the
        // first-match-wins chain and the block order within it. A UFCS call
        // that names a trait (`Show.is_null(p)`) skips them: the pointer's own
        // methods come first only for `p.is_null()` (design.md §9 Raw
        // pointers, B-2026-11-24-21).
        let names_trait = self
            .env
            .ufcs_trait
            .as_ref()
            .is_some_and(|(_, m)| m == method);
        if !names_trait {
            if let Some(t) = self.try_pointer_receiver_method(object, method, args, span, &obj_ty) {
                return t;
            }
        }

        // Comptime `Type` reflection on a `Type`-typed *value* receiver — a
        // binding or `comptime T: Type` parameter holding a type value
        // (`let t = MyStruct; t.fields()`, or `T.fields()` inside a
        // `comptime fn f(comptime T: Type)`). The bare `TypeName.method()`
        // form is handled by the associated-call intercept above; this arm
        // covers the case where the receiver is a value of the `Type`
        // pseudotype. Substrate 2.
        // A `comptime T: Type` parameter is a borrow under D5.
        let peeled = match &obj_ty {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        if matches!(peeled, Type::Named { name, .. } if name == "Type") {
            let ty = self.infer_type_reflection_method(method, args, span);
            self.record_expr_type(span, &ty);
            return ty;
        }

        // Record the builtin-collection receiver name keyed by the method-call
        // span for the panicking-alloc rejection pass (phase-8-stdlib-floor
        // item 4). Only populated under `panic_on_alloc_failure = false`; the
        // pass cannot recover the receiver type from `expr_types` because the
        // method-call span equals the receiver's span (which then holds the
        // method's return type).
        if !self.profile_config.panics_on_alloc_failure() {
            if let Some(coll) = super::alloc_rejection::builtin_collection_name(&obj_ty) {
                self.method_receiver_collections
                    .insert(SpanKey::from_span(span), coll.to_string());
            }
        }

        // Refinement base-deref (§1C — phase-9 step 2). A method call on a
        // refinement-typed receiver resolves against the refinement's own
        // inherent / trait impls *first* (design.md § Method Resolution:
        // "inherent and trait methods on the refined type win over methods
        // on the base"), then falls through to the base type's methods.
        //
        // The decision is per method name: if the refinement declares no
        // method of this name, strip to the base so every downstream
        // dispatch path — the String / Vec / Option special cases below
        // *and* the generic impl-table search — sees the base receiver.
        // When the refinement *does* declare the method itself, keep the
        // refined receiver; the generic search keys impls by the
        // refinement's nominal name (`impl_table_key` / the
        // `Type::Refinement` arm of the receiver-name match below).
        // A borrowed refinement (`v: ref Big`, the bare parameter of one
        // under borrow-by-default) strips to a borrow of its base the same
        // way (B-2026-10-31-14).
        let refined = match &obj_ty {
            Type::Refinement { base, name } => Some((name, base, None)),
            Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                Type::Refinement { base, name } => {
                    Some((name, base, Some(matches!(obj_ty, Type::MutRef(_)))))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some((name, base, borrow)) = refined {
            let has_own_method = self
                .env
                .impls
                .iter()
                .any(|imp| imp.target_type == *name && imp.methods.contains_key(method));
            if !has_own_method {
                let base = (**base).clone();
                obj_ty = match borrow {
                    None => base,
                    Some(false) => Type::Ref(Box::new(base)),
                    Some(true) => Type::MutRef(Box::new(base)),
                };
            }
        }

        // Cancel-narrowing side-table: record `Type.method` for this call
        // site so codegen can elide the par-branch cancel check when the
        // resolved callee is provably non-effectful. Populated here once so
        // it covers every dispatch path below (Slice, String, Map, named
        // types, etc.) — the parser sets `MethodCall.span == receiver.span`,
        // so we use `method_callee_types` rather than `expr_types` (which
        // would race with the return-type insertion at the same key).
        //
        // Chained-call span collision: because `MethodCall.span ==
        // receiver.span`, in `recv.inner().outer()` the inner and outer
        // calls share one span key, and a later (outer) insert clobbers the
        // inner one. The unwrap-family accessors (`unwrap` / `expect` /
        // `is_*`) are the common outer link — and they are pure built-ins,
        // dispatched by name for effects (`__builtin_unwrap`) and keyed
        // separately for codegen (`method_unwrap_inner_types`), so they
        // never need a `method_callee_types` entry. Skipping them here keeps
        // the inner call's precise key intact, so an effectful inner call
        // (e.g. `listener.accept().unwrap()`) still resolves to
        // `TcpListener.accept` for effect propagation. Skipping a pure outer
        // can never lose an effectful callee, so this is sound for every
        // consumer (effects / cancel-narrowing / must-use / raii / unsafe).
        // Only the BUILTIN Option/Result unwrap-family is skipped — gated on
        // the receiver type being `Option` / `Result`, exactly as the
        // builtin handler below (line ~962) is. A user method that happens to
        // be named `unwrap` / `is_ok` / … on some other receiver (e.g.
        // `impl Inner { fn unwrap(self) -> i64 }`) is a real call that MUST
        // record its `Type.method` key — the use-classifier reads it to see
        // the owned-`self` receiver mode and tag the projection root as
        // Consume (`use_classifier::tests::owned_self_on_field_consumes_root`).
        let callee_type_name = method_callee_type_name(&obj_ty);
        let is_builtin_unwrap_family =
            matches!(
                method,
                "unwrap"
                    | "expect"
                    | "is_some"
                    | "is_none"
                    | "is_ok"
                    | "is_err"
                    | "unwrap_or"
                    | "unwrap_err"
                    | "expect_err"
            ) && matches!(callee_type_name.as_deref(), Some("Option") | Some("Result"));
        // B-2026-09-25-18 — the CONSUMING members of that family take the
        // receiver by value, so on `v[i]` they move the payload out of an
        // element the container still owns. That is the move
        // `E_INDEX_MOVE_NON_COPY` already refuses at `let t = v[i]`: the
        // interpreter improvised a copy and codegen a move, so the compiled
        // program freed the payload at its use and again in the container's
        // drain. The rule's own `.clone()` fix-it keeps today's interpreter
        // meaning. The `is_*` queries borrow and stay legal.
        if is_builtin_unwrap_family
            && matches!(
                method,
                "unwrap" | "expect" | "unwrap_or" | "unwrap_err" | "expect_err"
            )
        {
            self.reject_index_move_non_copy(object, &obj_ty);
        }
        if !is_builtin_unwrap_family {
            if let Some(type_name) = callee_type_name {
                // Phase-8 line 96 — instance-method use-site stability lint.
                // Fires for every named-receiver method call (the hardcoded
                // HTTP / TCP / TLS / WS arms below included, since they share
                // this central resolution point). The skipped case is only the
                // builtin Option/Result unwrap-family, which is never
                // `#[unstable]` / `#[deprecated]`.
                self.check_method_stability(&type_name, method, span);
                self.record_method_callee(
                    SpanKey::from_span(span),
                    format!("{}.{}", type_name, method),
                );
                self.record_node_receiver_impl_subs(span, &obj_ty, &type_name, method);
            }
        }
        // Type-param receiver (`x.m()` where `x: T` inside a generic body):
        // `method_callee_type_name(TypeParam)` is None, so no concrete callee is
        // recorded above. Record the type-param NAME separately so the
        // interpreter can resolve it through its runtime type-subs stack and
        // dispatch a bound-trait method on the concrete instantiation — the
        // width-erased `Value::Int`/`Value::Float` cannot recover the declared
        // primitive width on its own (B-2026-07-03-24).
        if let Type::TypeParam(pname) = &obj_ty {
            self.method_typeparam_receiver
                .insert(SpanKey::from_span(span), pname.clone());
        }

        // Fresh-temporary receiver type recording for codegen — the
        // span-keyed `temp_recv_*` side tables that let codegen reconstruct
        // a temporary receiver's shape (`make_vec().iter()`, `[1,2].iter()`,
        // `make_map().get(k)`, a `TupleIndex` place). Extracted to
        // `method_temp_receiver.rs`; the records must be written before any
        // later arm consumes them, so this keeps its chain position.
        if matches!(method, "is_ok" | "is_err") && args.is_empty() {
            self.warn_option_result_predicate(object, method, &obj_ty, args_close_span);
        }
        if method == "slice" && args.len() == 2 {
            self.warn_string_slice(object, args, &obj_ty, args_close_span);
        }
        if let Some(t) = self.record_temp_receiver_types(object, method, args, span, &obj_ty) {
            return t;
        }

        // Slice views and raw-pointer conversions on sequence receivers —
        // `as_slice` / `as_slice_mut`, `as_ptr` / `as_mut_ptr`. Extracted to
        // `method_sequence_mutation.rs`; it keeps this position in the
        // first-match-wins chain and the block order within it.
        // The fixed-`Array` leg of the close-paren element stash the `Vec` and
        // `Slice` dispatches below do (B-2026-08-21-10). Recorded BEFORE the
        // call because the array surface lives inside `try_slice_view_method`,
        // which takes no `args_close_span`; `record_expr_type` overwrites, so
        // an inner recording at the same leaf would still win if one existed.
        if method == "is_sorted" {
            let array_elem = match &obj_ty {
                Type::Array { element, .. } => Some((**element).clone()),
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Array { element, .. } => Some((**element).clone()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(el) = array_elem {
                self.record_expr_type(args_close_span, &el);
            }
        }
        if let Some(t) = self.try_slice_view_method(method, args, span, &obj_ty) {
            return t;
        }
        // An `Array[T, N]` has every `Slice[T]` method (library/collections.md).
        // Its reads go through the slice surface for every element type, as
        // `.as_slice()` would (B-2026-10-24-23, B-2026-11-21-2).
        if matches!(
            method,
            "get" | "first" | "last" | "contains" | "is_sorted" | "sort_desc"
        ) {
            let array_elem = match &obj_ty {
                Type::Array { element, .. } => Some(element.clone()),
                Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                    Type::Array { element, .. } => Some(element.clone()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(element) = array_elem {
                return self.infer_slice_method(
                    &element,
                    method == "sort_desc",
                    object,
                    method,
                    args,
                    span,
                );
            }
        }

        // `Slice[T]` and `mut Slice[T]` method dispatch. These types are not
        // `Type::Named` so they fall through the generic branch below; handle
        // them here before the named-type extraction.
        //
        // B-2026-08-13-7 — a USER trait impl on `Slice[T]` gets the names the
        // builtin surface does not have, exactly as the `String` gate further
        // down does, and with the same precedence: builtin first, so `s.len()`
        // cannot be hijacked by an impl that happens to define `len`. This
        // return used to be unconditional, which is what made
        // `impl Zero for Slice[i64]` register (see `env_add_impl`) and then
        // report `no method 'zero' on type 'Slice[i64]'` at every call site.
        // A `ref Slice[T]` receiver reaches the same methods (`s.len()` with
        // `s: ref Slice[i64]`), which used to fall through untyped.
        let slice_recv = match &obj_ty {
            // The receiver of a `Slice[T]` method declared `mut ref self` is
            // the `mut Slice[T]` the method needs (library/collections.md's
            // "Changing in place" lists `fn swap(mut ref self, ..)` for it),
            // so its body changes the elements it views: `rotate_left` is
            // three passes of `self.swap` (B-2026-11-15-35).
            t if self.current_fn_mut_self
                && matches!(object.kind, ExprKind::SelfValue)
                && matches!(Self::peel_borrow(t), Type::Slice { .. }) =>
            {
                let Type::Slice { element, .. } = Self::peel_borrow(t) else {
                    unreachable!()
                };
                Type::Slice {
                    element: element.clone(),
                    mutable: true,
                }
            }
            Type::Ref(inner) | Type::MutRef(inner) if matches!(**inner, Type::Slice { .. }) => {
                (**inner).clone()
            }
            other => other.clone(),
        };
        // `m.lock().unwrap()`, `m.into_inner().unwrap()`: Rust's `Mutex`
        // returns a `LockResult` for its poisoning. Kāra's has none, so the
        // call gives the guard or the value itself and the `.unwrap()` goes
        // (B-2026-11-15-75).
        if matches!(method, "unwrap" | "expect")
            && !matches!(&obj_ty, Type::Named { name, .. } if name == "Option" || name == "Result")
            && obj_ty != Type::Error
        {
            if let ExprKind::MethodCall {
                method: inner,
                object: mutex,
                ..
            } = &object.kind
            {
                let recv_name = match self.expr_types.get(&SpanKey::from_span(&mutex.span)) {
                    Some(Type::Named { name, .. }) => Some(name.clone()),
                    Some(Type::Ref(b) | Type::MutRef(b)) => match b.as_ref() {
                        Type::Named { name, .. } => Some(name.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                let on_mutex = recv_name.as_deref() == Some("Mutex")
                    && matches!(inner.as_str(), "lock" | "into_inner");
                // `handle.join().unwrap()`: Rust's `JoinHandle::join` returns
                // a `Result` for the thread's panic. A Kāra task's panic
                // ends the process, so `join()` gives `T` itself
                // (B-2026-11-15-150).
                let on_handle = recv_name.as_deref() == Some("TaskHandle") && inner == "join";
                // `deque.remove(i).unwrap()`: Rust's `VecDeque::remove`
                // returns an `Option`. Kāra's returns the element and panics
                // out of bounds, as `Vec.remove` does (kata 1756, B-2026-11-20-106).
                let on_deque = recv_name.as_deref() == Some("VecDeque") && inner == "remove";
                if on_mutex || on_handle || on_deque {
                    let from = object.span.offset + object.span.length;
                    let end = span.offset + span.length;
                    let why = if on_deque {
                        format!(
                            "no method '{method}' on type '{}': Kāra's `VecDeque.remove` \
                             returns the element itself and panics out of bounds, as \
                             `Vec.remove` does, not an `Option` as Rust's does: drop the \
                             `.{method}(..)` (library/collections.md § `VecDeque[T]`)",
                            type_display(&obj_ty)
                        )
                    } else if on_handle {
                        format!(
                            "no method '{method}' on type '{}': a `TaskHandle`'s `join()` \
                             returns the task's result itself, not a `Result` (a panic in a \
                             task ends the process): drop the `.{method}(..)` \
                             (library/concurrency.md § `TaskGroup`)",
                            type_display(&obj_ty)
                        )
                    } else {
                        format!(
                            "no method '{method}' on type '{}': Kāra's `Mutex` has no poisoning, \
                             so `{inner}()` returns the {} itself, not a `Result`: drop the \
                             `.{method}(..)` (library/concurrency.md § `Mutex[T]`)",
                            type_display(&obj_ty),
                            if inner == "lock" { "guard" } else { "value" }
                        )
                    };
                    self.type_error_with_fix_it(
                        why,
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: Span {
                                offset: from,
                                length: end - from,
                                ..*span
                            },
                            replacement: String::new(),
                        },
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return obj_ty.clone();
                }
            }
        }
        // `e.kind() == io::ErrorKind::NotFound`: Rust's `io::Error` carries
        // its kind, and Kāra's `IoError` is the kind itself, so the fix
        // drops the `.kind()` (B-2026-11-27-94).
        let io_error = matches!(
            &crate::typechecker::peel_probe_ref(&obj_ty),
            Type::Named { name, .. } if name == "IoError"
        );
        if io_error
            && method == "kind"
            && args.is_empty()
            && self
                .env
                .find_methods_with_args("IoError", &[], method)
                .is_empty()
        {
            let from = object.span.offset + object.span.length;
            let end = span.offset + span.length;
            self.type_error_with_fix_it(
                "no method 'kind' on type 'IoError': Kāra's `IoError` is the kind itself \
                 (`IoError.NotFound`), so compare the error: drop the `.kind()` \
                 (library/io.md § Errors)"
                    .to_string(),
                *span,
                TypeErrorKind::NoMethodFound,
                super::FixIt {
                    span: Span {
                        offset: from,
                        length: end - from,
                        ..*span
                    },
                    replacement: String::new(),
                },
            );
            return crate::typechecker::peel_probe_ref(&obj_ty);
        }
        if let Some(t) =
            self.mend_rust_lib_method(object, method, args, span, args_close_span, &obj_ty)
        {
            return t;
        }
        // `b[..2].try_into().unwrap()` for a `u16.from_le_bytes(..)`: Rust's
        // `TryFrom<&[T]> for [T; N]` (B-2026-11-15-76). Kāra's is
        // `try_into_array()`, an `Option` (B-2026-11-15-77), so the fix
        // renames the call and the `.unwrap()` after it stands.
        if let Type::Slice { element, .. } = &slice_recv {
            if method == "try_into"
                && args.is_empty()
                && self
                    .env
                    .find_methods_with_args("Slice", &[(**element).clone()], method)
                    .is_empty()
            {
                let from = object.span.offset + object.span.length;
                let end = span.offset + span.length;
                let element = (**element).clone();
                self.type_error_with_fix_it(
                    format!(
                        "no method 'try_into' on type '{}': Rust's conversion of a slice to \
                         an array (`TryFrom<&[T]> for [T; N]`) is `try_into_array()` in Kāra, \
                         an `Option[Array[T, N]]` that is `None` when the length is not `N` \
                         (library/collections.md § `Slice[T]`)",
                        type_display(&slice_recv)
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                    super::FixIt {
                        span: Span {
                            offset: from,
                            length: end - from,
                            ..*span
                        },
                        replacement: ".try_into_array()".to_string(),
                    },
                );
                return self.infer_try_into_array(&element, args, span);
            }
        }
        if let Type::Slice { element, mutable } = &slice_recv {
            let routes_to_user_impl = !SLICE_BUILTIN_METHODS.contains(&method)
                && !self
                    .env
                    .find_methods_with_args("Slice", &[(**element).clone()], method)
                    .is_empty();
            if !routes_to_user_impl {
                // Same close-paren element stash the `Vec` arm above does, so
                // the interpreter reads a `Slice[u64]` element as unsigned
                // (B-2026-08-21-10). The slice arm had no stash at all before
                // — `is_sorted` is the first slice method whose ANSWER depends
                // on element signedness, where `sort` only reorders in place.
                if matches!(method, "sort" | "sorted" | "is_sorted") {
                    let elem = (**element).clone();
                    self.record_expr_type(args_close_span, &elem);
                }
                return self.infer_slice_method(element, *mutable, object, method, args, span);
            }
        }

        // `Vector[T, N]` portable-SIMD instance methods (design.md
        // § Portable SIMD). Extracted to `method_simd.rs`; it keeps this
        // position in the first-match-wins chain and the block order
        // within it.
        if let Some(t) = self.try_simd_vector_method(method, args, span, &obj_ty) {
            return t;
        }

        // `Column` element-wise surface — `iter` / `iter_valid` / `fillna` /
        // `dropna`, `fold`, and `map` (with its Option/Result and Tensor
        // broadcast forms). Extracted to `method_column_elementwise.rs`; it
        // keeps this position in the first-match-wins chain — before the
        // generic iterator surface — and the block order within it.
        if let Some(t) = self.try_column_elementwise_method(method, args, span, &obj_ty) {
            return t;
        }

        // `Option` / `Result` combinators, closure-free and closure-taking
        // batches (B-2026-07-14-6). Extracted to
        // `method_optres_combinator.rs`; it keeps this position in the
        // first-match-wins chain and the batch order within it.
        if let Some(t) = self.rust_ok_on_option(object, method, args, args_close_span, &obj_ty) {
            return t;
        }
        if let Some(t) = self.try_option_result_combinator(method, args, span, &obj_ty) {
            return t;
        }

        // `Column` / `DataFrame` / `Tensor` analytics — `zip_with`, the
        // index/ordering reductions, the `Column` scalar reductions and the
        // `DataFrame` surface. Extracted to `method_column_analytics.rs`; it
        // keeps this position in the first-match-wins chain and the block
        // order within it.
        if let Some(t) =
            self.try_column_analytics_method(method, args, span, args_close_span, &obj_ty)
        {
            return t;
        }

        // Iterator / collection-aggregation / atomic surfaces — `iter`,
        // `iter_mut`, `into_iter`, collection `clone`, `sum`/`product`/
        // `max`/`min`, `join`/`concat`, the line iterators, and the atomic
        // load/store/compare_exchange/fetch_* family. Extracted to
        // `method_iterator_agg.rs`; it keeps this position in the
        // first-match-wins chain and the block order within it.
        // A `VecDeque` has only collections.md's surface (B-2026-10-26-18).
        if let Some(t) = self.reject_vec_method_on_deque(object, method, args, span, &obj_ty) {
            return t;
        }
        if let Some(t) = self.try_iterator_agg_atomic_method(object, method, args, span, &obj_ty) {
            return t;
        }

        // `Vec` / `VecDeque` mutators that check the element slot (`push`,
        // `insert`, `extend`, `pop`, `remove`, `get_unchecked`, `push_back` /
        // `push_front`). Extracted to `method_vec_mutation.rs`; it keeps this
        // position in the first-match-wins chain and the block order within it.
        if let Some(t) = self.reject_deque_method_on_vec(object, method, args, span, &obj_ty) {
            return t;
        }
        if let Some(t) = self.reject_rust_mut_runs(method, args, span, &obj_ty) {
            return t;
        }
        if let Some(t) = self.try_vec_mutation_method(method, args, &obj_ty) {
            return t;
        }

        // `String` method dispatch. `Type::Str` is not `Type::Named` so it
        // also falls through the generic branch; handle it here.
        //
        // Deref `ref T` / `mut ref T` once when checking the receiver
        // shape against stdlib named types (Map / Set / Entry / Sender /
        // Receiver / Regex / Client / Response / HttpError / String /
        // SortedSet). Without this, `mut ref Map[K,V].get(k)` lands in
        // the impl-block fallback path (which uses
        // `receiver_for_method_lookup` and so does deref), but the
        // map-specific signature — which threads the V into
        // `Option[V]` — is skipped, surfacing the get's return type as
        // `Type::Error`. The subsequent pattern-binding registration
        // misses `pattern_binding_types[Some(x)] = "Node"` and codegen
        // can't reconstitute the shared-struct payload from the i64
        // word, leaving the match-arm value as `i64` while the function
        // return type is `ptr` → LLVM verifier error.
        //
        // Symmetric to the existing deref in `unwrap`/`is_some`/etc.
        // above; the deref-on-named-receiver pattern is what makes a
        // `mut ref Vec[T]` parameter's `.push(x)` typecheck through
        // the existing impl-block-method path (Vec lives in the
        // impl-block surface, not in a stdlib_seq dispatcher) — Map /
        // Set / Entry are the holdouts.
        let obj_ty_for_named = match &obj_ty {
            Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
            _ => obj_ty.clone(),
        };

        // `a.ref_eq(b)`: identity of two handles of one `shared` type, a
        // method the compiler provides on every such type (design.md
        // § Equality, B-2026-10-13-17). A program's own `ref_eq` wins.
        if method == "ref_eq" {
            if let Type::Shared(name) = &obj_ty_for_named {
                if self
                    .env
                    .find_methods_with_args(name, &[], method)
                    .is_empty()
                {
                    let name = name.clone();
                    return self.infer_ref_eq_method(&name, args, span);
                }
            }
        }

        // `h.identity()`: the `Identity[T]` key of a `shared` or `sync`
        // handle (design.md § Shared types "Identity keys", std.hash,
        // B-2026-11-21-55). A program's own `identity` wins, and a program
        // with no `Identity` in scope has none.
        if let ("identity", [], Type::Shared(name)) = (method, args, &obj_ty_for_named) {
            if self
                .env
                .find_methods_with_args(name, &[], method)
                .is_empty()
                && self.env.structs.contains_key("Identity")
            {
                return Type::Named {
                    name: "Identity".to_string(),
                    args: vec![Type::Shared(name.clone())],
                };
            }
        }

        // `x.hash(mut h)` with `h` a `Hasher`: design.md § Hashing's
        // `fn hash[H: Hasher](self, hasher: mut ref H)`, on a type whose
        // `Hash` is derived or built in, which the MIR builder feeds part by
        // part (collections.md § Hashing, B-2026-10-31-25). A hand-written
        // impl's `hash` resolves through the impl table instead.
        if let ("hash", [h]) = (method, args) {
            if self
                .env
                .hash_is_builtin(&self.resolved_now(&obj_ty_for_named))
            {
                let ht = self.infer_expr(&h.value);
                let base = match &ht {
                    Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
                    other => other.clone(),
                };
                // A manual impl's `H: Hasher` is one (B-2026-11-06-25).
                if !matches!(base, Type::Error)
                    && !self.type_satisfies_bound(&base, "Hasher")
                    && !self.type_param_has_trait_bound(&base, "Hasher")
                {
                    self.type_error(
                        format!(
                            "`hash` takes a `Hasher`, but `{}` is not one",
                            type_display(&base)
                        ),
                        h.value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                return Type::Unit;
            }
        }

        // `x.into()` / `x.try_into()` with nothing fixing the target type:
        // the conversion is picked by the expected type, and with none the
        // call asks for an annotation (design.md §9 Conversion traits,
        // "Choosing among several impls"; B-2026-11-07-11). An annotated
        // position never reaches here: `try_apply_into_coercion` and
        // `try_apply_tryinto_coercion` answer it. A receiver with a method
        // of that name of its own, or a type parameter, keeps the ordinary
        // lookup.
        if matches!(method, "into" | "try_into") && args.is_empty() {
            let concrete = !matches!(
                obj_ty_for_named,
                Type::TypeParam(_)
                    | Type::TypeVar(_)
                    | Type::AssocProjection { .. }
                    | Type::Dyn { .. }
                    | Type::Existential { .. }
                    | Type::Error
            );
            let own = method_callee_type_name(&obj_ty_for_named)
                .is_some_and(|n| !self.env.find_methods_with_args(&n, &[], method).is_empty());
            if concrete && !own {
                let trait_name = if method == "into" { "From" } else { "TryFrom" };
                let assoc = if method == "into" { "from" } else { "try_from" };
                let mut targets: Vec<String> = self
                    .env
                    .impls_by_trait
                    .get(trait_name)
                    .into_iter()
                    .flatten()
                    .map(|&i| &self.env.impls[i])
                    .filter(|imp| {
                        imp.methods
                            .get(assoc)
                            .and_then(|sig| sig.params.first())
                            .is_some_and(|p| {
                                super::env::conversion_param_takes(p, &obj_ty_for_named)
                            })
                    })
                    .map(|imp| imp.target_type.clone())
                    .collect();
                targets.sort();
                targets.dedup();
                let shown = type_display(&obj_ty_for_named);
                let candidates = match targets.len() {
                    0 => String::new(),
                    _ => format!(
                        " `{shown}` converts into {}.",
                        targets
                            .iter()
                            .map(|t| format!("`{t}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                // A `try_into` annotation writes the error type out: a type
                // has no `_` placeholder (B-2026-11-26-72). The candidates'
                // one error type when they agree (the integers' `String`),
                // and a named placeholder when they do not.
                let errors: Vec<String> = if method == "try_into" {
                    let mut errs: Vec<String> = self
                        .env
                        .impls_by_trait
                        .get(trait_name)
                        .into_iter()
                        .flatten()
                        .map(|&i| &self.env.impls[i])
                        .filter_map(|imp| imp.methods.get(assoc))
                        .filter(|sig| {
                            sig.params.first().is_some_and(|p| {
                                super::env::conversion_param_takes(p, &obj_ty_for_named)
                            })
                        })
                        .map(|sig| match &sig.return_type {
                            Type::Named { name, args } if name == "Result" && args.len() == 2 => {
                                type_display(&args[1])
                            }
                            _ => String::new(),
                        })
                        .collect();
                    errs.sort();
                    errs.dedup();
                    errs
                } else {
                    Vec::new()
                };
                let annotate = match (method, errors.as_slice()) {
                    ("into", _) => {
                        "`let x: Target = v.into();`, or call `Target.from(v)`".to_string()
                    }
                    (_, [err]) if !err.is_empty() && !err.contains("Self") => format!(
                        "`let r: Result[Target, {err}] = v.try_into();`, or call \
                         `Target.try_from(v)`"
                    ),
                    _ => "`let r: Result[Target, E] = v.try_into();` with `E` the impl's \
                          error type, or call `Target.try_from(v)`"
                        .to_string(),
                };
                self.type_error(
                    format!(
                        "`.{method}()` on '{shown}' cannot pick a conversion: nothing here fixes \
                         the target type, which is what chooses the `{trait_name}` impl \
                         (design.md §9 Conversion traits).{candidates} Annotate the target: \
                         {annotate}"
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
        }

        // `x.fmt_debug()`: the `Debug` text `dbg` shows, on a type that is
        // `Debug` without a `fmt_debug` of its own: a derived one, a number,
        // a collection (design.md § Display and Debug, B-2026-10-31-6). A
        // program's own `fmt_debug` wins, and a type parameter's comes from
        // its bound.
        if method == "fmt_debug"
            && args.is_empty()
            && self.env.debug_text_is_builtin(&obj_ty_for_named)
        {
            return Type::Str;
        }

        // String method dispatch keeps the un-derefed `obj_ty` check
        // intentionally: `ref String` / `mut ref String` are intended
        // to flow through the impl-block-method path (which calls
        // `receiver_for_method_lookup` to deref and then resolves
        // `len` / `contains` / `is_empty` / etc.). `infer_str_method`
        // is the narrow stdlib_seq surface for the small set of
        // String methods that don't live in an impl block (`sorted`,
        // `sorted_by`, `chars`) — routing a derefed `ref String`
        // here would silently fail `len` lookup on those tests.
        // B-2026-08-12-32 — a USER trait impl on `String` gets the method the
        // builtin surface does not have. The comment above ("String has no user
        // impl block, so `infer_str_method` is the complete surface for it") was
        // the assumption this row refutes: `impl Zero for String { .. }` is
        // accepted, and this unconditional early return is what made the first
        // call site report `no method 'describe' on type 'String'`.
        //
        // BUILTIN METHODS KEEP PRECEDENCE — the impl table is consulted only for
        // a name `infer_str_method` does not answer, so `s.len()` cannot be
        // hijacked by a user impl that happens to define `len`. That ordering is
        // deliberate: it makes this purely additive, since a program that
        // compiles today resolves every one of its String calls through the
        // builtin surface and continues to.
        // B-2026-10-24-42: `.as_bytes()` is the Rust spelling of a string's
        // `.bytes()`, the `Slice[u8]` of its UTF-8 bytes (library/strings.md).
        let text = match &obj_ty {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        // `s.min(t)` on a string: the free `min(a, b)`, as on a tuple
        // (kata 2697). Rewritten when the argument is a string too.
        if *text == Type::Str
            && matches!(method, "min" | "max")
            && args.len() == 1
            && self
                .env
                .find_methods_with_args("String", &[], method)
                .is_empty()
        {
            let arg_ty = self.infer_expr(&args[0].value);
            let same = matches!(&arg_ty, Type::Str)
                || matches!(&arg_ty, Type::Ref(t) | Type::MutRef(t) if **t == Type::Str);
            let receiver = text.clone();
            if self.ord_method_on_comparable(object, method, args, span, &receiver, same) {
                return Type::Error;
            }
        }
        if method == "as_bytes"
            && args.is_empty()
            && self
                .env
                .find_methods_with_args("String", &[], method)
                .is_empty()
            && (*text == Type::Str
                || matches!(text, Type::Named { name, args } if name == "StringSlice" && args.is_empty()))
        {
            if let Some(offset) = args_close_span
                .offset
                .checked_sub(1 + method.len())
                .filter(|&o| o > object.span.offset)
            {
                self.type_error_with_fix_it(
                    format!(
                        "no method 'as_bytes' on type '{}': a string's UTF-8 bytes are \
                         `.bytes()`, a `Slice[u8]` (library/strings.md)",
                        type_display(text)
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                    super::FixIt {
                        span: Span {
                            offset,
                            length: method.len(),
                            ..*args_close_span
                        },
                        replacement: "bytes".to_string(),
                    },
                );
                return Type::Error;
            }
        }
        // Kata 1773 (B-2026-12-04-53): `.as_ref()` on a string is Rust's `AsRef<str>`
        // borrow, which Kāra writes `.as_str()`, a `Str` view
        // (library/strings.md); the refusal named no method and had no fix.
        if method == "as_ref"
            && args.is_empty()
            && (*text == Type::Str
                || matches!(text, Type::Named { name, args } if name == "StringSlice" && args.is_empty()))
            && ["String", "StringSlice"]
                .iter()
                .all(|ty| self.env.find_methods_with_args(ty, &[], method).is_empty())
        {
            if let Some(offset) = args_close_span
                .offset
                .checked_sub(1 + method.len())
                .filter(|&o| o > object.span.offset)
            {
                self.type_error_with_fix_it(
                    format!(
                        "no method 'as_ref' on type '{}': a string's borrowed view is \
                         `.as_str()`, a `Str` (library/strings.md)",
                        type_display(text)
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                    super::FixIt {
                        span: Span {
                            offset,
                            length: method.len(),
                            ..*args_close_span
                        },
                        replacement: "as_str".to_string(),
                    },
                );
                return Type::Error;
            }
        }
        // Kata 2343: `a.byte_at(p)`, after `char_at`, is the byte at an
        // index, which Kāra reads as `a.bytes()[p]`; the refusal named
        // neither (B-2026-11-21-38).
        let stringy_text = *text == Type::Str
            || matches!(text, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
        if method == "byte_at"
            && args.len() == 1
            && stringy_text
            && ["String", "StringSlice"]
                .iter()
                .all(|ty| self.env.find_methods_with_args(ty, &[], method).is_empty())
        {
            let replacement = format!(
                "{}.bytes()[{}]",
                crate::formatter::render_expr_one_line(object),
                crate::formatter::render_expr_one_line(&args[0].value)
            );
            self.type_error_with_fix_it(
                format!(
                    "no method 'byte_at' on type '{}': the byte at an index is \
                     `.bytes()[i]`, a `u8`; `char_at(i)` is the `i`-th character, \
                     an `Option[char]` (library/strings.md)",
                    type_display(text)
                ),
                *span,
                TypeErrorKind::NoMethodFound,
                super::FixIt {
                    span: *span,
                    replacement,
                },
            );
            return Type::Error;
        }
        // B-2026-11-20-76: Python's `str` methods, renamed where Kāra's
        // takes the same arguments and returns the same text.
        let py_stringy = *text == Type::Str
            || matches!(text, Type::Named { name, args } if (name == "StringSlice" || name == "String") && args.is_empty());
        let python_twin = match method {
            "strip" => Some("trim"),
            "lstrip" => Some("trim_start"),
            "rstrip" => Some("trim_end"),
            "upper" => Some("to_uppercase"),
            "lower" => Some("to_lowercase"),
            "startswith" => Some("starts_with"),
            "endswith" => Some("ends_with"),
            "split" if args.is_empty() => Some("split_whitespace"),
            _ => None,
        }
        .filter(|_| {
            // Kāra's own `split` takes a separator: one with none is Python's.
            py_stringy
                && (method == "split"
                    || ["String", "StringSlice"]
                        .iter()
                        .all(|ty| self.env.find_methods_with_args(ty, &[], method).is_empty()))
        })
        // `strip(chars)` strips those characters, which `trim()` does not.
        .filter(|_| !matches!(method, "strip" | "lstrip" | "rstrip") || args.is_empty());
        if let Some(to) = python_twin {
            // The name ends at the `(`: just before the `)` with no
            // arguments, else just before the first argument (unspaced).
            let paren_after = match args.first() {
                None => Some(args_close_span.offset),
                Some(a) => Some(a.value.span.offset),
            };
            if let Some(offset) = paren_after
                .and_then(|o| o.checked_sub(1 + method.len()))
                .filter(|&o| o > object.span.offset)
            {
                self.type_error_with_fix_it(
                    format!(
                        "no method '{method}' on type '{}': `{method}` is Python's; Kāra's is \
                         `{to}` (library/strings.md)",
                        type_display(text)
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                    super::FixIt {
                        span: Span {
                            offset,
                            length: method.len(),
                            ..*args_close_span
                        },
                        replacement: to.to_string(),
                    },
                );
                return Type::Error;
            }
            // With arguments the name's offset is not at hand: say it.
            self.type_error(
                format!(
                    "no method '{method}' on type '{}': `{method}` is Python's; Kāra's is \
                     `{to}` (library/strings.md)",
                    type_display(text)
                ),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        }
        // B-2026-12-30-7: `s.sort()` on text (Python's list spelling, or a
        // Vec habit) has no in-place form: `sorted()` / `sorted_by(..)`
        // return a new `String` and leave the receiver unchanged. Help
        // only, no fix-it: renaming the call would silently drop the
        // sorted result where the statement expected a mutation, and the
        // ownership cascade `karac fix` used to apply (mut ref parameter
        // and call sites) still left the call unresolved. Any arity: a
        // wrong-arity `sort_by()` otherwise falls through to the generic
        // did-you-mean rename, and Mend rewrites it to `sorted_by()`,
        // which is still invalid.
        let sort_twin = match method {
            "sort" => Some("sorted"),
            "sort_by" => Some("sorted_by"),
            _ => None,
        };
        if let Some(to) = sort_twin.filter(|_| {
            py_stringy
                && ["String", "StringSlice"]
                    .iter()
                    .all(|ty| self.env.find_methods_with_args(ty, &[], method).is_empty())
        }) {
            self.type_error(
                format!(
                    "no method '{method}' on type '{}': text has no in-place sort; \
                     `{to}` returns a new `String` with the chars sorted and leaves \
                     the receiver unchanged, so bind or use its result \
                     (library/strings.md)",
                    type_display(text)
                ),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        }
        // B-2026-12-30-6: Python's `sep.join(text)` — a separator
        // joining a String's characters. This must not fall into the
        // Path::join rewrite below, which silently changes the output
        // (",/ab" for "a,b"). Help-only: whether the text is a path or a
        // character sequence is the author's call, so no machine edit.
        // A receiver of proven path provenance (`env.temp_dir()`, a name
        // bound to it, a `path.join(..)` chain) is not a separator: it
        // falls through to the Path::join rewrite. The argument may sit
        // behind a `ref` or a `mut ref`.
        if method == "join" && py_stringy && args.len() == 1 && !self.path_proven_expr(object) {
            let errors = self.errors.len();
            let arg = self.infer_expr(&args[0].value);
            self.errors.truncate(errors);
            let arg = self.resolved_now(&arg);
            let text_like = |t: &Type| {
                matches!(t, Type::Str)
                    || matches!(t, Type::Named { name, args } if (name == "StringSlice" || name == "String") && args.is_empty())
            };
            if text_like(&arg)
                || matches!(&arg, Type::Ref(inner) | Type::MutRef(inner) if text_like(inner))
            {
                self.type_error(
                    format!(
                        "no method 'join' on type '{}': Python joins a string's \
                         characters with `sep.join(text)`; in Kāra collect the \
                         characters first, `let chars: Vec[char] = \
                         text.chars().collect(); chars.join(sep)` — for a path, \
                         write `path.join(p, x)` explicitly (library/collections.md)",
                        type_display(text)
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
                self.infer_expr(&args[0].value);
                return Type::Error;
            }
        }
        // B-2026-12-03-26: Rust's `Path` / `PathBuf` methods on a path held
        // as text. Kāra's path is its text, and `std.path` holds the
        // functions (library/path.md): `p.join(x)` is `path.join(p, x)`,
        // `p.file_name()` `path.file_name(p)`, and `p.display()` the text
        // itself. `join` with a list argument is Python's, below.
        if py_stringy
            && ["String", "StringSlice"]
                .iter()
                .all(|ty| self.env.find_methods_with_args(ty, &[], method).is_empty())
        {
            // Edits around the receiver, whose text stays as written: a
            // `std.path.` path inside it is mended by its own fix.
            let recv_end = object.span.offset + object.span.length;
            let close_end = args_close_span.offset + args_close_span.length;
            // (text before the receiver, where the tail starts, its text,
            // what Kāra calls it)
            let plan: Option<(String, usize, String, String)> = match (method, args.len()) {
                ("join", 1) => {
                    let errors = self.errors.len();
                    let arg = self.infer_expr(&args[0].value);
                    self.errors.truncate(errors);
                    let arg = self.resolved_now(&arg);
                    let text_like = |t: &Type| {
                        matches!(t, Type::Str)
                            || matches!(t, Type::Named { name, args } if (name == "StringSlice" || name == "String") && args.is_empty())
                    };
                    let stringy_arg = text_like(&arg)
                        || matches!(&arg, Type::Ref(inner) | Type::MutRef(inner) if text_like(inner));
                    stringy_arg.then(|| {
                        (
                            "std.path.join(".to_string(),
                            args[0].value.span.offset,
                            ", ".to_string(),
                            "`path.join(p, x)`".to_string(),
                        )
                    })
                }
                ("file_name" | "extension" | "parent" | "is_absolute" | "components", 0) => Some((
                    format!("std.path.{method}("),
                    close_end,
                    ")".to_string(),
                    format!("`path.{method}(p)`"),
                )),
                ("file_stem", 0) => Some((
                    "std.path.stem(".to_string(),
                    close_end,
                    ")".to_string(),
                    "`path.stem(p)`".to_string(),
                )),
                ("exists", 0) => Some((
                    "fs.exists(".to_string(),
                    close_end,
                    ")".to_string(),
                    "`fs.exists(p)`".to_string(),
                )),
                // Kāra's paths are UTF-8 text, so the text is always there.
                ("to_str", 0) => Some((
                    "Some(".to_string(),
                    close_end,
                    ")".to_string(),
                    "`Some(p)`, as the text is UTF-8".to_string(),
                )),
                ("display", 0) => Some((
                    String::new(),
                    close_end,
                    String::new(),
                    "the text itself".to_string(),
                )),
                ("to_path_buf" | "to_string_lossy", 0) => Some((
                    String::new(),
                    close_end,
                    ".to_string()".to_string(),
                    "`p.to_string()`".to_string(),
                )),
                _ => None,
            };
            if let Some((prefix, tail_end, tail, kara)) = plan.filter(|_| recv_end <= close_end) {
                let mut edits = Vec::new();
                if !prefix.is_empty() {
                    edits.push(crate::resolver::TextEdit {
                        offset: object.span.offset,
                        length: 0,
                        replacement: prefix,
                    });
                }
                edits.push(crate::resolver::TextEdit {
                    offset: recv_end,
                    length: tail_end - recv_end,
                    replacement: tail,
                });
                self.type_error(
                    format!(
                        "no method '{method}' on type '{}': a path is its text, and Rust's \
                         `Path::{method}` is {kara} in Kāra (library/path.md)",
                        type_display(text)
                    ),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
                self.error_fix_diffs.insert(SpanKey::from_span(span), edits);
                for a in args {
                    self.infer_expr(&a.value);
                }
                return Type::Error;
            }
        }
        // Python's `sep.join(v)` is Kāra's `v.join(sep)` — the swap only
        // for a proven collection argument (a `Vec`, array or slice,
        // whose `join` Kāra has); anything else is help-only, since
        // rewriting `sep.join(x)` to `x.join(sep)` on an unproven `x`
        // (text behind a `mut ref` included, B-2026-12-30-6) changes
        // what the program means or leaves it just as invalid.
        if method == "join" && py_stringy && args.len() == 1 {
            let errors = self.errors.len();
            let arg = self.infer_expr(&args[0].value);
            self.errors.truncate(errors);
            let arg = self.resolved_now(&arg);
            fn proven_collection(t: &Type) -> bool {
                match t {
                    Type::Ref(inner) | Type::MutRef(inner) => proven_collection(inner),
                    Type::Array { .. } | Type::Slice { .. } => true,
                    Type::Named { name, args } => name == "Vec" && args.len() == 1,
                    _ => false,
                }
            }
            let swap = proven_collection(&arg);
            let lit = |e: &Expr| match &e.kind {
                ExprKind::StringLit(s)
                    if !s.contains(['\\', '"', '{', '}']) && !s.contains('\n') =>
                {
                    Some(format!("\"{s}\""))
                }
                ExprKind::Identifier(n) => Some(n.clone()),
                _ => None,
            };
            let message = format!(
                "no method 'join' on type '{}': Python joins with `sep.join(items)`; Kāra \
                 joins the list, `items.join(sep)` (library/collections.md)",
                type_display(text)
            );
            match (lit(object), lit(&args[0].value)) {
                (Some(sep), Some(items)) if swap => self.type_error_with_fix_it(
                    message,
                    *span,
                    TypeErrorKind::NoMethodFound,
                    super::FixIt {
                        span: Span {
                            offset: object.span.offset,
                            length: args_close_span.offset + args_close_span.length
                                - object.span.offset,
                            ..object.span
                        },
                        replacement: format!("{items}.join({sep})"),
                    },
                ),
                _ => self.type_error(message, *span, TypeErrorKind::NoMethodFound),
            }
            self.infer_expr(&args[0].value);
            return Type::Error;
        }
        // B-2026-11-01-9: Rust's `str` methods with a Kāra twin that no edit
        // distance reaches, named instead of a bare "no method". Returning
        // here also skips the arguments, so a closure passed to
        // `trim_matches` is not reported again with an unknown parameter.
        if let Some(twin) = rust_string_method_twin(method) {
            let stringy = *text == Type::Str
                || matches!(text, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
            let defined = ["String", "StringSlice"]
                .iter()
                .any(|ty| !self.env.find_methods_with_args(ty, &[], method).is_empty());
            if stringy && !defined {
                let message = format!(
                    "no method '{method}' on type '{}': {twin} (library/strings.md)",
                    type_display(text)
                );
                // `to_owned()` and `to_string()` are the same owned copy, as
                // is `into_owned()`, and `into_bytes()` and `bytes().to_vec()`
                // the same `Vec[u8]`, so those are renames; the others change
                // what is returned.
                let to = match method {
                    "to_owned" | "into_owned" => "to_string",
                    "into_bytes" => "bytes().to_vec",
                    _ => "",
                };
                let rename = (!to.is_empty() && args.is_empty())
                    .then(|| {
                        args_close_span
                            .offset
                            .checked_sub(1 + method.len())
                            .filter(|&o| o > object.span.offset)
                    })
                    .flatten();
                match rename {
                    Some(offset) => self.type_error_with_fix_it(
                        message,
                        *span,
                        TypeErrorKind::NoMethodFound,
                        super::FixIt {
                            span: Span {
                                offset,
                                length: method.len(),
                                ..*args_close_span
                            },
                            replacement: to.to_string(),
                        },
                    ),
                    None => self.type_error(message, *span, TypeErrorKind::NoMethodFound),
                }
                return Type::Error;
            }
        }
        let str_routes_to_user_impl = matches!(&obj_ty_for_named, Type::Str)
            && !STRING_BUILTIN_METHODS.contains(&method)
            && (!self
                .env
                .find_methods_with_args("String", &[], method)
                .is_empty()
                || !self.blanket_impl_candidates(&Type::Str, method).is_empty());
        if obj_ty == Type::Str && !str_routes_to_user_impl {
            if let Some(ty) = self.find_with_closure(object, method, args, args_close_span) {
                return ty;
            }
            return self.infer_str_method(method, args, span);
        }

        // `ref String` / `mut ref String` also route to the stdlib String
        // surface. Previously only a bare String did, and a borrowed receiver
        // took the impl-block deref path — which resolves the impl-style
        // methods but does NOT type the stdlib-only ones (`find` / `slice` /
        // `sorted` / …), so e.g. `s.find(' ')` on a `ref String` param degraded
        // to `Type::Error` (typecheck-permissive) and the `unwrap_or` inner-type
        // side-table never recorded → codegen fell through. String has no user
        // impl block, so `infer_str_method` is the complete surface for it; the
        // impl-style read-methods (`len`/`contains`/`is_empty`) it already
        // enumerates keep working.
        if matches!(&obj_ty, Type::Ref(i) | Type::MutRef(i) if **i == Type::Str)
            && !str_routes_to_user_impl
        {
            if let Some(ty) = self.find_with_closure(object, method, args, args_close_span) {
                return ty;
            }
            return self.infer_str_method(method, args, span);
        }

        // `StringSlice` (a borrowed view over a `String`'s UTF-8 bytes, same
        // `{ptr,len,cap}` layout with `cap == 0`) shares String's read-method
        // surface — `len`/`is_empty`/`contains`/`split`/`find`/`slice`/
        // `to_string`/… — so route it (and `ref StringSlice`) through the same
        // stdlib dispatch (design.md § StringSlice). No impl block exists for
        // it, so unlike `ref String` the derefed form routes here too.
        // A USER trait impl on `Str` gets a method the view's builtin surface
        // lacks, as one on `String` does above (B-2026-11-20-26: the library's
        // `impl Serialize for Str`); builtin methods keep precedence.
        let view_routes_to_user_impl = !STRING_BUILTIN_METHODS.contains(&method)
            && ["Str", "StringSlice"]
                .iter()
                .any(|ty| !self.env.find_methods_with_args(ty, &[], method).is_empty());
        if matches!(&obj_ty_for_named, Type::Named { name, .. } if name == "StringSlice")
            && !view_routes_to_user_impl
        {
            // `half.find(|c| c != 'a')` over a slice of a `String`
            // (kata 1328, B-2026-11-24-42).
            if let Some(ty) = self.find_with_closure(object, method, args, args_close_span) {
                return ty;
            }
            return self.infer_str_view_method(method, args, span);
        }

        // `to_string()` on a Display-able collection (`Vec`/`VecDeque`/`Map`/
        // `Set`) → `String`. Must precede the per-collection method dispatch
        // below: those (`infer_map_method` / `infer_set_method`) return
        // unconditionally, so an unrecognized `to_string` would surface as
        // `NoMethodFound` rather than falling through to the Display-method
        // intercept. Codegen renders via `try_compile_collection_display`.
        if method == "to_string" && args.is_empty() {
            if let Type::Named { name, .. } = &obj_ty_for_named {
                if matches!(name.as_str(), "Vec" | "VecDeque" | "Map" | "Set")
                    && self.type_supports_display(&obj_ty_for_named)
                {
                    return Type::Str;
                }
            }
        }

        // Named-container dispatch — `Map` / `Entry` / `SortedMap` /
        // `SortedSet` / `Set`, plus the `Regex`, `CStr` / `CString` and
        // HTTP named types. Extracted to `method_mapset.rs`; it keeps this
        // position in the first-match-wins chain and the block order
        // within it.
        if let Some(t) = self.rename_sorted_twin(object, method, args, span, &obj_ty_for_named) {
            return t;
        }
        if let Some(t) = self.collection_iter_hop(object, method, span, &obj_ty_for_named) {
            return t;
        }
        if let Some(t) =
            self.try_mapset_method(method, args, span, args_close_span, &obj_ty_for_named)
        {
            return t;
        }

        // `Sender[T]` / `Receiver[T]` method dispatch.
        if let Type::Named {
            name,
            args: type_args,
        } = &obj_ty_for_named
        {
            if name == "Sender" || name == "Receiver" {
                let element = type_args.first().cloned().unwrap_or(Type::Error);
                let is_sender = name == "Sender";
                return self.infer_channel_method(is_sender, &element, method, args, span);
            }
        }

        // `BoundedChannel[T]` method dispatch — `send` / `recv`. Intercepted
        // before the generic-impl resolution so the concrete element `T` is
        // taken from the receiver's type args (the `impl[T] Foo[T] { fn m()
        // -> T }` return-T binding gap). `new` is an associated call typed by
        // the stdlib signature; other methods fall through to the normal
        // (error) path.
        if let Type::Named {
            name,
            args: type_args,
        } = &obj_ty_for_named
        {
            if name == "BoundedChannel" && matches!(method, "send" | "recv") {
                let element = type_args.first().cloned().unwrap_or(Type::Error);
                return self.infer_bounded_channel_method(&element, method, args, span);
            }
        }

        // Sequence in-place mutation / reordering — the comparator sorts,
        // `retain`, `dedup`, `split_off`. Extracted to
        // `method_sequence_mutation.rs`; it keeps this position in the
        // first-match-wins chain and the block order within it.
        if let Some(t) = self.try_sequence_mutation_method(method, args, span, &obj_ty) {
            return t;
        }

        // `Vec[T]` / `VecDeque[T]` read-accessor + in-place-mutator surface
        // (`len`, `is_empty`, `get`, `first`, `last`, `contains`,
        // `binary_search`, `split_at`, `chunks`, `windows`, `sort`,
        // `reverse`, `sorted`, `fill`, `swap`). Vec has no stdlib impl block,
        // so without this intercept these methods fell through to the
        // bottom-of-function `Type::Error` silent-prelude path — and for the
        // value-returning accessors (`len` etc.) that poison `Error` is
        // universally assignable, so `Stdout.println(v.len())` against a
        // `String` param, `let s: String = v.len()`, and friends typechecked
        // clean (the reported soundness hole). Routed here so `Vec` types
        // identically to `Slice`. `infer_vec_method` returns `None` for any
        // method it doesn't own, leaving the generic impl-search / prelude
        // fall-through below untouched (preserving user trait impls on Vec
        // and the typo-stays-silent prelude behaviour).
        let vec_elem_for_dispatch: Option<Type> = match &obj_ty {
            Type::Named { name, args }
                if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
            {
                Some(args[0].clone())
            }
            Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                Type::Named { name, args }
                    if (name == "Vec" || name == "VecDeque") && args.len() == 1 =>
                {
                    Some(args[0].clone())
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(elem) = vec_elem_for_dispatch {
            // `VecDeque.front` / `back` borrow the element `pop_front` /
            // `pop_back` would return (docs/library/collections.md).
            let deque = match &obj_ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                t => t,
            };
            let deque = matches!(deque, Type::Named { name, .. } if name == "VecDeque");
            if deque && matches!(method, "front" | "back") {
                self.expect_no_args(&format!("VecDeque.{method}"), args, span);
                return Type::Named {
                    name: "Option".to_string(),
                    args: vec![Type::Ref(Box::new(elem))],
                };
            }
            if method == "append" && !deque && self.cli_lint_overrides.strict_core {
                self.reject_core_vec_append(object, args, args_close_span, &elem);
            }
            // `[first].to_vec()`: the list literal is already the `Vec`
            // (design.md § Collection literals), so a copy of it only clones a
            // temporary, and an element with no `.clone()` refuses it. The edit is to
            // drop the copy, not to derive `Clone` (B-2026-11-20-148). A list of
            // function values keeps its own refusal, which already names the
            // list literal and adds the `shared struct` way (B-2026-11-03-3).
            if method == "to_vec"
                && !deque
                && args.is_empty()
                && self.cli_lint_overrides.strict_core
                && matches!(object.kind, ExprKind::ArrayLiteral(_))
                && super::dyn_trait::fn_within(&elem).is_none()
                && !self.type_supports_clone(&Type::Named {
                    name: "Vec".to_string(),
                    args: vec![elem.clone()],
                })
            {
                let from = object.span.offset + object.span.length;
                let fix = super::FixIt {
                    span: Span {
                        offset: from,
                        length: span.offset + span.length - from,
                        line: object.span.line,
                        column: object.span.column,
                    },
                    replacement: String::new(),
                };
                self.type_error_with_fix_it(
                    format!(
                        "`.to_vec()` copies a list literal that is already a '{}', and its \
                         elements have no `.clone()`: drop `.to_vec()`, the literal is the list",
                        type_display(&Type::Named {
                            name: "Vec".to_string(),
                            args: vec![elem.clone()],
                        })
                    ),
                    *span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                    fix,
                );
                return Type::Named {
                    name: "Vec".to_string(),
                    args: vec![elem],
                };
            }
            if let Some(ty) = self.infer_vec_method(&elem, method, args, span) {
                // Stash the element type at the non-aliased close-paren leaf so
                // the interpreter recovers element signedness for the unsigned-64
                // sort order (B-2026-07-04-8). `sort()` is typed `Unit` and
                // `sorted()`'s `Vec[T]` result also clobbers the receiver span,
                // so this leaf is the reliable channel to a `u64` element (same
                // mechanism as the Column / Tensor ordering methods).
                // `is_sorted` joined the list with B-2026-08-21-10 for the
                // same reason and with more force: `sort()` disagreeing with
                // `is_sorted()` about the very sequence it just produced would
                // be a self-contradiction inside one interpreter run.
                if matches!(method, "sort" | "sorted" | "is_sorted") {
                    self.record_expr_type(args_close_span, &elem);
                }
                return ty;
            }
        }

        // Strip outer `ref` / `mut ref` to get the named receiver per
        // design.md § Method Resolution Step 1 (autoref candidates `T`,
        // `ref T`, `mut ref T` collapse to the same name lookup; the
        // receiver/self-mode compatibility check happens at the
        // param-binding layer). Shared-struct / Rc / Arc deref handled
        // here (sub-item 3a of the `Type::Shared` / `Type::Rc` /
        // `Type::Arc` representation work) — `Rc[Foo].method()` and
        // `let s: SharedStruct; s.method()` resolve through the inner
        // type's methods. A `Type::Refinement` receiver only reaches here
        // when the refinement declares this method itself (the base-deref
        // above already stripped the no-own-method case); it keeps its
        // nominal name so the generic search finds the refinement's own
        // impl (phase-9 step 2, §1C).
        let receiver_for_lookup: Type = receiver_for_method_lookup(&obj_ty);
        let receiver_for_lookup = self.tuple_receiver_for_impls(receiver_for_lookup);
        // B-2026-08-11-21 leg 2: stash a SCALAR receiver's type at the
        // closing-paren span for `to_string`.
        //
        // The interpreter renders `Value::Int` signed unless it can see the
        // receiver was unsigned, and it was asking `expr_types[receiver span]`
        // — but the parser sets a MethodCall's span equal to its receiver's, so
        // by the time the interpreter runs that entry holds the CALL's result
        // (`Str`). Measured: `expr_types[SpanKey(66, 2)] = Str` for
        // `hi.to_string()`, so the check answered "not unsigned" and
        // `9223372036854775808u64` printed as its negative two's-complement
        // twin — while `f"{hi}"`, whose interpolated expression is the bare
        // identifier and so has an unaliased span, printed it correctly.
        //
        // The closing paren is a leaf span no outer expression aliases, and
        // this is the same escape hatch `pow` and the bit intrinsics already
        // use through `int_width_at` — see `args_close_span`'s doc on
        // `infer_method_call`/`eval_method_call`. Recorded for every integer
        // receiver (not just u64) so the reader gets a definite answer rather
        // than inferring signedness from an absent entry.
        // `to_f32` / `to_f64` join `to_string` for exactly the same reason
        // (B-2026-08-30-34): they read the receiver's signedness, `span` aliases
        // the receiver and has been clobbered with the call's result type
        // (`f32`/`f64`) by the time the interpreter runs, so without this stash
        // `u64::MAX.to_f64()` converted the negative two's-complement carrier
        // and answered -1 while both compiled backends answered
        // 18446744073709552000.
        if matches!(method, "to_string" | "to_f32" | "to_f64")
            && matches!(receiver_for_lookup, Type::Int(_) | Type::UInt(_))
        {
            self.record_expr_type(args_close_span, &receiver_for_lookup);
        }

        // `<c-like enum>.discriminant() -> D` — design.md § Enum Discriminant
        // Runtime Surface (B-2026-08-21-10). `D` is the repr type: `u8` for
        // `#[repr(u8)]`, `i32` for `#[repr(i32)]`, and a conservative `u32`
        // for a C-like enum with no `#[repr]`.
        //
        // Placed before user-`impl` dispatch, like every other builtin on this
        // chain, so the auto-generated method cannot be shadowed. A
        // PAYLOAD-carrying enum is absent from the table by construction (the
        // spec excludes it at v1) and gets a targeted diagnostic rather than
        // the generic "no method" — the remedy it names, a hand-written `tag`
        // method, is the spec's own advice.
        if method == "discriminant" && args.is_empty() {
            if let Type::Named { name, .. } = &receiver_for_lookup {
                if let Some(disc) = self.enum_discriminants.get(name.as_str()) {
                    let ty = match disc.repr.as_str() {
                        "i8" => Type::Int(IntSize::I8),
                        "i16" => Type::Int(IntSize::I16),
                        "i32" => Type::Int(IntSize::I32),
                        "i64" => Type::Int(IntSize::I64),
                        "u8" => Type::UInt(UIntSize::U8),
                        "u16" => Type::UInt(UIntSize::U16),
                        "u64" => Type::UInt(UIntSize::U64),
                        _ => Type::UInt(UIntSize::U32),
                    };
                    if !disc.repr_declared && !disc.repr_c {
                        self.local_discriminant_calls.push((*span, name.clone()));
                    }
                    self.record_expr_type(span, &ty);
                    return ty;
                }
                if self.env.enums.contains_key(name.as_str()) {
                    self.type_error(
                        format!(
                            "'{name}' has payload-carrying variants, and `.discriminant()` is \
                             generated for C-like (payload-free) enums only — the compiler may \
                             elide, reorder or move a payload enum's tag, so there is no stable \
                             integer to read. Write an explicit `fn tag(ref self) -> u8` with a \
                             `match` instead"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    return Type::Error;
                }
            }
        }
        // Last built-in guards before user-`impl` dispatch — distinct-type
        // `.raw()`, `cmp`, `to_string`, and the tuple surface, all keyed on
        // the normalized receiver. Extracted to `method_nominal_tail.rs`;
        // it keeps this position in the first-match-wins chain and the
        // block order within it.
        if let Some(t) = self.try_nominal_tail_method(
            object,
            method,
            args,
            span,
            args_close_span,
            &receiver_for_lookup,
            matches!(obj_ty, Type::Ref(_) | Type::MutRef(_))
                || (matches!(object.kind, ExprKind::SelfValue) && self.current_self_borrowed)
                // A projection out of a borrowed root (`w.n.raw()` with a
                // bare `w`) is borrowed too, though the field reads as the
                // wrapper itself.
                || (matches!(
                    object.kind,
                    ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
                ) && self.core_receiver_is_borrowed(object)),
        ) {
            return t;
        }
        // B-2026-10-24-26: `.copied()` is the Rust spelling of
        // `Option[ref T]`'s `.cloned()` (library/core-types.md), which no
        // edit distance reaches from `copied`.
        // An iterator's `.copied()` (`v.iter().copied()`) is its `.cloned()`
        // too, which reads a `Copy` item out as `copied` does (kata 2108).
        let wants_copied = method == "copied" && args.is_empty();
        let option_copied = wants_copied
            && matches!(&receiver_for_lookup, Type::Named { name, .. } if name == "Option")
            && self
                .env
                .find_methods_with_args("Option", &[], "copied")
                .is_empty();
        let iterator_copied = wants_copied
            && !option_copied
            && match &receiver_for_lookup {
                Type::Named { name, args } => self.env.has_impl("Iterator", name, args),
                _ => false,
            };
        if option_copied || iterator_copied {
            // `copied()`: the name ends at the `(` before the `)`.
            if let Some(offset) = args_close_span
                .offset
                .checked_sub(1 + method.len())
                .filter(|&o| o > object.span.offset)
            {
                let message = if option_copied {
                    "no method 'copied' on type 'Option': an `Option[ref T]` copies its \
                     item out with `.cloned()` (library/core-types.md), and for a `Copy` \
                     item `opt ?? d` reads it or a default"
                        .to_string()
                } else {
                    format!(
                        "no method 'copied' on type '{}': an iterator copies its items out \
                         with `.cloned()`, which is Rust's `copied()` for `Copy` items \
                         (library/iterators.md)",
                        type_display(&receiver_for_lookup)
                    )
                };
                self.type_error_with_fix_it(
                    message,
                    *span,
                    TypeErrorKind::NoMethodFound,
                    super::FixIt {
                        span: Span {
                            offset,
                            length: method.len(),
                            ..*args_close_span
                        },
                        replacement: "cloned".to_string(),
                    },
                );
                return Type::Error;
            }
        }
        // Terminal arm: dispatch to a user `impl` block (candidate
        // collection, bound gating, specialization, and the `no method`
        // diagnostics). Extracted to `method_user_impl.rs`; reaching it is
        // the decision, so it returns `Type` rather than `Option<Type>`.
        self.dispatch_user_impl_method(object, method, args, span, &receiver_for_lookup)
    }

    // ── Raw Pointer Construction ────────────────────────────────
    //
    // `ptr.const(place)` / `ptr.mut(place)` produce `*const T` /
    // `*mut T` from a place expression rooted at a binding. The
    // argument is parsed as an ordinary expression but typechecked
    // against the place-expression validator instead of the value-
    // expression typecheck — non-place arguments route to
    // `E_PTR_CONST_REQUIRES_PLACE` / `E_PTR_MUT_REQUIRES_PLACE`. The
    // `.mut` form additionally rejects structurally-immutable places
    // (`ref T` root, deref of `*const T`) with
    // `E_PTR_MUT_REQUIRES_MUTABLE_PLACE`, mirroring the structural
    // mut-reachability rule used by `place_root_is_mut_borrow` for
    // mut-ref call-site forwarding. Spec: design.md § Raw Pointer
    // Construction (v60 item 19); tracker: phase-5-diagnostics line
    // 573.
    pub(super) fn infer_ptr_construction(
        &mut self,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let is_mut = method == "mut";
        let dotted = if is_mut { "ptr.mut" } else { "ptr.const" };

        // Arity: exactly one positional argument.
        if args.len() != 1 {
            self.type_error(
                format!(
                    "'{}' expects 1 argument (the place to take a raw pointer to), found {}",
                    dotted,
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Pointer {
                is_mut,
                inner: Box::new(Type::Error),
            };
        }
        let arg = &args[0];
        if arg.label.is_some() {
            self.type_error(
                format!("'{}' does not accept labeled arguments", dotted),
                arg.value.span,
                TypeErrorKind::WrongNumberOfArgs,
            );
        }

        let inner = self.infer_expr(&arg.value);

        // Place-form validation. Structural: chains of binding /
        // field-access / index / tuple-index / deref over those.
        if !Self::is_place_expression(&arg.value) {
            let code = if is_mut {
                "E_PTR_MUT_REQUIRES_PLACE"
            } else {
                "E_PTR_CONST_REQUIRES_PLACE"
            };
            self.type_error(
                format!(
                    "error[{}]: '{}' requires a place expression — a binding, field access, \
                     index, or dereference; got a value-producing expression that has no \
                     stable address",
                    code, dotted
                ),
                arg.value.span,
                TypeErrorKind::InvalidUnaryOp,
            );
            return Type::Pointer {
                is_mut,
                inner: Box::new(inner),
            };
        }

        // Mutable-place validation (structural, type-driven). Mirrors
        // the rule in `place_root_is_mut_borrow`: root binding's type
        // alone decides reachability — `Type::Ref(_)` → not mutable;
        // deref of `*const T` → not mutable; everything else accepted.
        // Owned-binding `let mut` enforcement is the ownership
        // checker's responsibility.
        if is_mut && !self.place_is_mut_reachable(&arg.value) {
            self.type_error(
                "error[E_PTR_MUT_REQUIRES_MUTABLE_PLACE]: 'ptr.mut' requires a mutably \
                 reachable place — the rooted binding is a shared reference ('ref T') or \
                 the deref chain passes through a '*const T', neither of which permits \
                 mutation"
                    .to_string(),
                arg.value.span,
                TypeErrorKind::InvalidUnaryOp,
            );
        }

        // Peel `Type::Ref` / `Type::MutRef` so a bare ref-typed
        // binding place (`r: ref T` → `ptr.const(r)`) produces
        // `*const T`, not `*const ref T`. The place's *value* is
        // the underlying T; ref/mut-ref are borrow modes, not
        // distinct address-space layers.
        //
        // An element, field or tuple part whose declared type is a
        // reference (`xs[1]` of a `mut Slice[ref i32]`) is a slot that holds
        // the reference: the pointer is to the slot, `*mut ref i32`, as the
        // same line gives at `T = ref i32` in a generic function. Peeled, it
        // was a `*mut i32` to what a shared reference refers to
        // (B-2026-11-22-50).
        let slot = matches!(
            arg.value.kind,
            ExprKind::Index { .. } | ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
        );
        let pointee = match inner {
            Type::Ref(inner) | Type::MutRef(inner) if !slot => *inner,
            other => other,
        };

        // B-2026-12-02-16: a raw pointer to a function value or closure is
        // the only shape in which C could be handed a Kāra callback, and a C
        // caller of it is undefined behaviour: the pointee is Kāra's closure
        // pair, not a C function, and nothing makes the code it reaches safe
        // to run on a foreign thread. C callbacks are deferred with the
        // exported C ABI (docs/deferred.md § Exported C ABI).
        let resolved = super::inference::resolve_type_vars(
            &pointee,
            &self.env.substitutions,
            &HashMap::new(),
            &self.env.const_substitutions,
            &HashMap::new(),
        );
        if matches!(resolved, Type::Function { .. } | Type::OnceFunction { .. }) {
            self.type_error(
                format!(
                    "`{dotted}` of a function value is not available: a raw pointer to a \
                     function or closure is how C would call back into Kāra, and C callbacks \
                     are deferred with the exported C ABI (docs/deferred.md § Exported C ABI) \
                     and not in 0.8. The pointer would hold Kāra's closure, not a C function, \
                     so a C caller of it is undefined behaviour"
                ),
                arg.value.span,
                TypeErrorKind::ArchivedWithLegacy,
            );
        }

        Type::Pointer {
            is_mut,
            inner: Box::new(pointee),
        }
    }

    /// Structural place-expression predicate for `ptr.const` /
    /// `ptr.mut`. Matches the borrow-rooting rules: bindings,
    /// `self`, field access, tuple index, index, and dereference of
    /// a place. Method calls / function calls / binops / literals
    /// are not places — they produce values without stable addresses.
    pub(super) fn is_place_expression(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Identifier(_) | ExprKind::SelfValue => true,
            ExprKind::FieldAccess { object, .. } => Self::is_place_expression(object),
            ExprKind::TupleIndex { object, .. } => Self::is_place_expression(object),
            ExprKind::Index { object, .. } => Self::is_place_expression(object),
            ExprKind::Unary {
                op: UnaryOp::Deref,
                operand,
            } => Self::is_place_expression(operand),
            _ => false,
        }
    }

    /// Walk the place chain to find its root and check that mutation
    /// can structurally reach the leaf. Returns `true` when the root
    /// binding's type is not `Type::Ref(_)` and no deref step on the
    /// path passes through a `*const T` / `Type::Ref(_)`. Owned
    /// bindings (`let x = ...` vs `let mut x = ...`) are always
    /// accepted at this layer — the ownership checker handles
    /// binding-level `let mut` enforcement.
    fn place_is_mut_reachable(&self, expr: &Expr) -> bool {
        let mut e = expr;
        loop {
            match &e.kind {
                ExprKind::Identifier(name) => {
                    return !matches!(self.local_scope.lookup(name), Some(Type::Ref(_)));
                }
                ExprKind::SelfValue => {
                    return !matches!(self.local_scope.lookup("self"), Some(Type::Ref(_)));
                }
                ExprKind::FieldAccess { object, .. } => e = object,
                ExprKind::TupleIndex { object, .. } => e = object,
                ExprKind::Index { object, .. } => e = object,
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } => {
                    let operand_ty = self
                        .expr_types
                        .get(&SpanKey::from_span(&operand.span))
                        .cloned();
                    match operand_ty {
                        Some(Type::Ref(_)) => return false,
                        Some(Type::Pointer { is_mut: false, .. }) => return false,
                        _ => e = operand,
                    }
                }
                _ => return true,
            }
        }
    }

    /// Type-check an instance-method call on `Vector[T, N]` (design.md
    /// § Portable SIMD). Slices 2 / 2b surface — Vector→scalar:
    ///   - `reduce_{sum,product,and,or,xor}() -> T` — horizontal folds.
    ///     `and`/`or`/`xor` are bitwise (integer element only).
    ///   - `reduce_{min,max}() -> T` — signed-integer / float element only
    ///     (unsigned deferred — needs the signedness side-table).
    ///   - `dot(other: Vector[T, N]) -> T` — dot product (element-wise
    ///     product summed); `other` must be the same `Vector[T, N]`.
    ///
    /// All return the element type `T`. Construction helpers (`splat`/`from_*`)
    /// and `cross` are later sub-slices (phase-7 line 289).
    /// `Vector[T, N].splat(x) -> Vector[T, N]` (design.md § Portable SIMD):
    /// broadcast a scalar to all `N` lanes. `x` must be assignable to the
    /// element type `T`. This is the explicit broadcast slice-1 deliberately
    /// omitted (vector-vs-scalar arithmetic stays a type error; broadcast is
    /// spelled out via `splat`).
    fn infer_vector_splat(&mut self, ga: &[GenericArg], args: &[CallArg], span: &Span) -> Type {
        let lowered = self.lower_vector_type(&Some(ga.to_vec()), &[], span);
        let Some(Type::Vector { element, lanes }) = lowered else {
            // lower_vector_type already reported the bad element/lane shape.
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        };
        if args.len() != 1 {
            self.type_error(
                format!("'splat' takes exactly one argument, found {}", args.len()),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Vector { element, lanes };
        }
        // The scalar must be assignable to the element type; thread `T` as the
        // expected type so a suffixless literal resolves cleanly.
        self.check_expr(&args[0].value, &element);
        let result = Type::Vector { element, lanes };
        self.record_expr_type(span, &result);
        result
    }

    /// `Vector[T, N].from_array(a) -> Vector[T, N]` (design.md § Portable SIMD):
    /// build a vector from a fixed `[T; N]` array. The single argument is
    /// checked against the expected array type `Array[T, N]` — reusing the
    /// check-mode `[..]`-literal coercion in `check_expr`, this enforces both
    /// the element type (each element assignable to `T`) and the length (the
    /// literal must hold exactly `N` elements) in one shot. `Vector.lanes` and
    /// `Array.size` are the same `ConstArg`, so the lane count flows straight
    /// through as the expected array size.
    fn infer_vector_from_array(
        &mut self,
        ga: &[GenericArg],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let lowered = self.lower_vector_type(&Some(ga.to_vec()), &[], span);
        let Some(Type::Vector { element, lanes }) = lowered else {
            // lower_vector_type already reported the bad element/lane shape.
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        };
        if args.len() != 1 {
            self.type_error(
                format!(
                    "'from_array' takes exactly one argument, found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Vector { element, lanes };
        }
        let expected_array = Type::Array {
            element: element.clone(),
            size: lanes.clone(),
        };
        self.check_expr(&args[0].value, &expected_array);
        let result = Type::Vector { element, lanes };
        self.record_expr_type(span, &result);
        result
    }

    /// `Vector[T, N].from_slice(s)` — build a `<N x T>` from a `Slice[T]`. The
    /// slice length is a runtime property (unlike `from_array`'s static `N`),
    /// so the typechecker only verifies the argument is a `Slice` whose element
    /// matches the vector element `T`; the `len == N` check happens at runtime
    /// (codegen panic / interpreter panic). Both `Slice[T]` and `mut Slice[T]`
    /// are accepted — construction reads the window, so mutability is irrelevant.
    fn infer_vector_from_slice(
        &mut self,
        ga: &[GenericArg],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let lowered = self.lower_vector_type(&Some(ga.to_vec()), &[], span);
        let Some(Type::Vector { element, lanes }) = lowered else {
            // lower_vector_type already reported the bad element/lane shape.
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        };
        if args.len() != 1 {
            self.type_error(
                format!(
                    "'from_slice' takes exactly one argument, found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Vector { element, lanes };
        }
        let arg_ty = self.infer_expr(&args[0].value);
        match &arg_ty {
            Type::Slice {
                element: arg_elem, ..
            } => {
                if **arg_elem != *element && !matches!(**arg_elem, Type::Error) {
                    self.type_error(
                        format!(
                            "'from_slice' expects a 'Slice[{}]' matching the Vector element, \
                             found 'Slice[{}]'",
                            type_display(&element),
                            type_display(arg_elem)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            Type::Error => {}
            other => {
                self.type_error(
                    format!(
                        "'from_slice' expects a 'Slice[{}]' argument, found '{}'",
                        type_display(&element),
                        type_display(other)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        let result = Type::Vector { element, lanes };
        self.record_expr_type(span, &result);
        result
    }

    /// `Vector[T, N].load_masked(slice, mask) -> Vector[T, N]` (design.md
    /// § Portable SIMD, "Masked load/store"): build a `<N x T>` by loading only
    /// the lanes the `mask` selects. `slice` is a `Slice[T]` (or `mut Slice[T]`
    /// — reads ignore mutability); `mask` is the `Vector[bool, N]` predicate.
    /// Lane `i` is *active* iff `mask[i]`; an active lane requires `i < len`
    /// (a runtime panic otherwise), and an inactive lane reads `0` without
    /// touching memory — so a tail mask processes a short slice safely.
    fn infer_vector_load_masked(
        &mut self,
        ga: &[GenericArg],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let lowered = self.lower_vector_type(&Some(ga.to_vec()), &[], span);
        let Some(Type::Vector { element, lanes }) = lowered else {
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        };
        if args.len() != 2 {
            self.type_error(
                format!(
                    "'load_masked' takes exactly two arguments (slice, mask), found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Vector { element, lanes };
        }
        // arg0 — a `Slice[T]` (mutable or not) whose element matches `T`.
        let slice_ty = self.infer_expr(&args[0].value);
        match &slice_ty {
            Type::Slice {
                element: arg_elem, ..
            } => {
                if **arg_elem != *element && !matches!(**arg_elem, Type::Error) {
                    self.type_error(
                        format!(
                            "'load_masked' expects a 'Slice[{}]' matching the Vector element, \
                             found 'Slice[{}]'",
                            type_display(&element),
                            type_display(arg_elem)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            Type::Error => {}
            other => {
                self.type_error(
                    format!(
                        "'load_masked' expects a 'Slice[{}]' first argument, found '{}'",
                        type_display(&element),
                        type_display(other)
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        // arg1 — the `Vector[bool, N]` mask (same lane count as the result).
        let mask_ty = self.infer_expr(&args[1].value);
        let expected_mask = Type::Vector {
            element: Box::new(Type::Bool),
            lanes: lanes.clone(),
        };
        if mask_ty != expected_mask && mask_ty != Type::Error {
            self.type_error(
                format!(
                    "'load_masked' mask must be a '{}' (a vector comparison result), found '{}'",
                    type_display(&expected_mask),
                    type_display(&mask_ty)
                ),
                args[1].value.span,
                TypeErrorKind::TypeMismatch,
            );
        }
        let result = Type::Vector { element, lanes };
        self.record_expr_type(span, &result);
        result
    }

    /// `Vector[T, N].gather(slice, indices) -> Vector[T, N]` (design.md
    /// § Portable SIMD, "Gather / scatter"): build a `<N x T>` by reading
    /// `slice[indices[i]]` for each lane. `slice` is a `Slice[T]`; `indices` is
    /// a `Vector[U, N]` of integer lane offsets. Every lane is active (no mask);
    /// each index is bounds-checked at run time (`0 <= idx < len`, panic
    /// otherwise) exactly like the `v[i]` / `slice[i]` reads.
    fn infer_vector_gather(&mut self, ga: &[GenericArg], args: &[CallArg], span: &Span) -> Type {
        let lowered = self.lower_vector_type(&Some(ga.to_vec()), &[], span);
        let Some(Type::Vector { element, lanes }) = lowered else {
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        };
        if args.len() != 2 {
            self.type_error(
                format!(
                    "'gather' takes exactly two arguments (slice, indices), found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Vector { element, lanes };
        }
        // arg0 — a `Slice[T]` (mutable or not) whose element matches `T`.
        let slice_ty = self.infer_expr(&args[0].value);
        match &slice_ty {
            Type::Slice {
                element: arg_elem, ..
            } => {
                if **arg_elem != *element && !matches!(**arg_elem, Type::Error) {
                    self.type_error(
                        format!(
                            "'gather' expects a 'Slice[{}]' matching the Vector element, \
                             found 'Slice[{}]'",
                            type_display(&element),
                            type_display(arg_elem)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            Type::Error => {}
            other => {
                self.type_error(
                    format!(
                        "'gather' expects a 'Slice[{}]' first argument, found '{}'",
                        type_display(&element),
                        type_display(other)
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        // arg1 — a `Vector[U, N]` of integer indices (lane count matches `N`).
        let idx_ty = self.infer_expr(&args[1].value);
        match &idx_ty {
            Type::Vector {
                element: ie,
                lanes: il,
            } => {
                if !matches!(**ie, Type::Int(_) | Type::UInt(_) | Type::Error) {
                    self.type_error(
                        format!(
                            "'gather' indices must be an integer vector, found '{}'",
                            type_display(&idx_ty)
                        ),
                        args[1].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                } else if il != &lanes {
                    self.type_error(
                        format!(
                            "'gather' indices must have the same lane count as the result \
                             ('{}'), found '{}'",
                            type_display(&Type::Vector {
                                element: element.clone(),
                                lanes: lanes.clone(),
                            }),
                            type_display(&idx_ty)
                        ),
                        args[1].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            Type::Error => {}
            other => {
                self.type_error(
                    format!(
                        "'gather' indices must be an integer vector, found '{}'",
                        type_display(other)
                    ),
                    args[1].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        let result = Type::Vector { element, lanes };
        self.record_expr_type(span, &result);
        result
    }

    /// `Vector[U, N].cast_from(v) -> Vector[U, N]` (design.md § Portable SIMD,
    /// "Conversion: `v.cast::<U>()`"): per-lane numeric conversion of a source
    /// `Vector[S, N]` to the target element `U`. Carried as a static
    /// constructor (the `Vector[U, N].method(v)` type-path form already used by
    /// `splat`/`from_array`/`load_masked`/`gather`) because the design's
    /// instance turbofish `v.cast::<U>()` is not yet parseable (`[` after a
    /// method name is not consumed as type-args — see the slice-6c note). Both
    /// `S` and `U` must be numeric (signed/unsigned int or float); the source
    /// lane count must equal the target `N`. Lossy where applicable
    /// (float→int truncates, narrowing int truncates) — matches scalar `as`.
    fn infer_vector_cast_from(&mut self, ga: &[GenericArg], args: &[CallArg], span: &Span) -> Type {
        let lowered = self.lower_vector_type(&Some(ga.to_vec()), &[], span);
        let Some(Type::Vector { element, lanes }) = lowered else {
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        };
        let numeric = |t: &Type| matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_));
        if !numeric(&element) && !matches!(*element, Type::Error) {
            self.type_error(
                format!(
                    "'cast_from' target element must be a numeric type (int or float), found '{}'",
                    type_display(&element)
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
        }
        if args.len() != 1 {
            self.type_error(
                format!(
                    "'cast_from' takes exactly one argument (the source vector), found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Vector { element, lanes };
        }
        let src_ty = self.infer_expr(&args[0].value);
        match &src_ty {
            Type::Vector {
                element: se,
                lanes: sl,
            } => {
                if !numeric(se) && !matches!(**se, Type::Error) {
                    self.type_error(
                        format!(
                            "'cast_from' source element must be a numeric type, found '{}'",
                            type_display(&src_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                } else if sl != &lanes {
                    self.type_error(
                        format!(
                            "'cast_from' source must have the same lane count as the target \
                             ('{}'), found '{}'",
                            type_display(&Type::Vector {
                                element: element.clone(),
                                lanes: lanes.clone(),
                            }),
                            type_display(&src_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            Type::Error => {}
            other => {
                self.type_error(
                    format!(
                        "'cast_from' expects a source Vector[S, N], found '{}'",
                        type_display(other)
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        let result = Type::Vector { element, lanes };
        self.record_expr_type(span, &result);
        result
    }

    pub(super) fn infer_vector_method(
        &mut self,
        element: &Type,
        lanes: &ConstArg,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let elem = element.clone();
        match method {
            // No-argument horizontal reductions → `T`. `sum`/`product` work
            // on any numeric element; `and`/`or`/`xor` are bitwise and require
            // an integer element (design.md § Portable SIMD: "Bitwise — integer
            // lanes only").
            "reduce_sum" | "reduce_product" | "reduce_and" | "reduce_or" | "reduce_xor" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'{}' takes no arguments", method),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                }
                let is_bitwise = matches!(method, "reduce_and" | "reduce_or" | "reduce_xor");
                if is_bitwise && !matches!(elem, Type::Int(_) | Type::UInt(_)) {
                    self.type_error(
                        format!(
                            "'{}' requires an integer element type; Vector element is '{}'",
                            method,
                            type_display(&elem)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                elem
            }
            // Horizontal min/max → `T`. Any numeric element — signed integer,
            // unsigned integer, or float. The element signedness rides the
            // `unsigned_vector_exprs` span side-table (lowering → codegen) so
            // codegen picks `ult`/`ugt` over `slt`/`sgt` for unsigned lanes;
            // the interpreter reads the same signedness off the receiver's
            // recorded type and compares the `Value::Int` carrier as `u64`.
            "reduce_min" | "reduce_max" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'{}' takes no arguments", method),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                }
                if !matches!(elem, Type::Int(_) | Type::UInt(_) | Type::Float(_)) {
                    self.type_error(
                        format!(
                            "'{}' requires a numeric Vector element (signed/unsigned \
                             integer or float); Vector element is '{}'",
                            method,
                            type_display(&elem)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                elem
            }
            "dot" => {
                let expected = Type::Vector {
                    element: Box::new(elem.clone()),
                    lanes: lanes.clone(),
                };
                if args.len() != 1 {
                    self.type_error(
                        format!("'dot' takes exactly one argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return elem;
                }
                let arg_ty = self.infer_expr(&args[0].value);
                if arg_ty != expected && arg_ty != Type::Error {
                    self.type_error(
                        format!(
                            "'dot' requires the argument to be the same vector type '{}', found '{}'",
                            type_display(&expected),
                            type_display(&arg_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                elem
            }
            // Cross product (design.md § Portable SIMD): `v.cross(w) ->
            // Vector[T, 3]`, defined for 3-lane vectors only. Requires a
            // statically-known lane count of exactly 3 and a same-typed
            // argument; the result is the same `Vector[T, 3]`.
            // `std.simd.math` transcendentals + rounding (phase-11 numerical
            // stdlib): element-wise `sqrt` / `exp` / `ln` / `tanh` / `sigmoid`
            // and `floor` / `ceil` / `round` / `trunc` on a FLOAT-element
            // vector, yielding the same `Vector[T, N]`. No arguments. Codegen
            // lowers `sqrt`/`exp`/`ln` and the four rounding ops to the
            // overloaded LLVM vector intrinsics and derives `sigmoid` / `tanh`
            // from `exp`; the interpreter computes them per lane.
            "sqrt" | "exp" | "ln" | "tanh" | "sigmoid" | "floor" | "ceil" | "round" | "trunc" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'{}' takes no arguments", method),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                }
                if !matches!(elem, Type::Float(_)) {
                    self.type_error(
                        format!(
                            "'{}' requires a floating-point Vector element (f32 / f64); \
                             Vector element is '{}'",
                            method,
                            type_display(&elem)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                Type::Vector {
                    element: Box::new(elem),
                    lanes: lanes.clone(),
                }
            }
            // `std.simd.math` bit-reinterpretation (phase-11): element-wise
            // IEEE-754 bitcast between a float vector and a same-width integer
            // vector — the vector siblings of the scalar `to_bits` /
            // `bits_as_f*` surface, and the primitive the Sleef range-reduction
            // uses to build `2^n` from an integer exponent. No arguments;
            // codegen lowers each to a single LLVM vector `bitcast`.
            // `to_bits` on a float vector → the same-width UNSIGNED-int vector
            // (f32 → u32, f64 → u64); `bits_as_f32` / `bits_as_f64` are the
            // inverses, requiring a 32- / 64-bit integer element.
            "to_bits" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'{}' takes no arguments", method),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                }
                let out_elem = match &elem {
                    Type::Float(FloatSize::F32) => Type::UInt(UIntSize::U32),
                    Type::Float(FloatSize::F64) => Type::UInt(UIntSize::U64),
                    _ => {
                        self.type_error(
                            format!(
                                "'to_bits' requires an f32 / f64 Vector element; \
                                 Vector element is '{}'",
                                type_display(&elem)
                            ),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return Type::Error;
                    }
                };
                Type::Vector {
                    element: Box::new(out_elem),
                    lanes: lanes.clone(),
                }
            }
            "bits_as_f32" | "bits_as_f64" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'{}' takes no arguments", method),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                }
                let want_bits = if method == "bits_as_f32" { 32 } else { 64 };
                let elem_bits = match &elem {
                    Type::UInt(UIntSize::U32) | Type::Int(IntSize::I32) => 32,
                    Type::UInt(UIntSize::U64) | Type::Int(IntSize::I64) => 64,
                    _ => 0,
                };
                if elem_bits != want_bits {
                    self.type_error(
                        format!(
                            "'{}' requires a {}-bit integer Vector element (i{} / u{}); \
                             Vector element is '{}'",
                            method,
                            want_bits,
                            want_bits,
                            want_bits,
                            type_display(&elem)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                let out = if method == "bits_as_f32" {
                    FloatSize::F32
                } else {
                    FloatSize::F64
                };
                Type::Vector {
                    element: Box::new(Type::Float(out)),
                    lanes: lanes.clone(),
                }
            }
            "cross" => {
                let vec_ty = Type::Vector {
                    element: Box::new(elem.clone()),
                    lanes: lanes.clone(),
                };
                if !matches!(lanes, ConstArg::Literal(3)) {
                    self.type_error(
                        format!(
                            "'cross' is defined only for 3-lane vectors (Vector[T, 3]); \
                             found '{}'",
                            type_display(&vec_ty)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return Type::Error;
                }
                if args.len() != 1 {
                    self.type_error(
                        format!("'cross' takes exactly one argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return vec_ty;
                }
                let arg_ty = self.infer_expr(&args[0].value);
                if arg_ty != vec_ty && arg_ty != Type::Error {
                    self.type_error(
                        format!(
                            "'cross' requires the argument to be the same vector type '{}', found '{}'",
                            type_display(&vec_ty),
                            type_display(&arg_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                vec_ty
            }
            // `mask.select(a, b)` (design.md § Portable SIMD): per-lane choose
            // `a[i]` where the mask lane is true, else `b[i]`. Valid only on a
            // mask receiver — a `Vector[bool, N]` produced by a vector
            // comparison. Both arguments must be the same `Vector[T, N]` whose
            // lane count matches the mask; the result is that vector type.
            "select" => {
                let mask_ty = Type::Vector {
                    element: Box::new(elem.clone()),
                    lanes: lanes.clone(),
                };
                if !matches!(elem, Type::Bool) {
                    self.type_error(
                        format!(
                            "'select' is only valid on a mask (Vector[bool, N]) produced \
                             by a vector comparison; receiver is '{}'",
                            type_display(&mask_ty)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return Type::Error;
                }
                if args.len() != 2 {
                    self.type_error(
                        format!("'select' takes exactly two arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return Type::Error;
                }
                let a_ty = self.infer_expr(&args[0].value);
                let b_ty = self.infer_expr(&args[1].value);
                match (&a_ty, &b_ty) {
                    (
                        Type::Vector {
                            element: ae,
                            lanes: al,
                        },
                        Type::Vector {
                            element: be,
                            lanes: bl,
                        },
                    ) => {
                        if ae != be || al != bl {
                            self.type_error(
                                format!(
                                    "'select' arguments must be the same Vector[T, N] type; \
                                     found '{}' and '{}'",
                                    type_display(&a_ty),
                                    type_display(&b_ty)
                                ),
                                args[1].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                            return Type::Error;
                        }
                        if al != lanes {
                            self.type_error(
                                format!(
                                    "'select' arguments must have the same lane count as the \
                                     mask (mask is '{}', arguments are '{}')",
                                    type_display(&mask_ty),
                                    type_display(&a_ty)
                                ),
                                args[0].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                            return Type::Error;
                        }
                        a_ty
                    }
                    (Type::Error, _) | (_, Type::Error) => Type::Error,
                    _ => {
                        self.type_error(
                            format!(
                                "'select' arguments must be Vector[T, N] values; \
                                 found '{}' and '{}'",
                                type_display(&a_ty),
                                type_display(&b_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        Type::Error
                    }
                }
            }
            // Lane permutations (design.md § Portable SIMD, "Lane shuffling").
            // `reverse()` reverses lane order; `rotate_lanes_left(n)` /
            // `rotate_lanes_right(n)` cyclically shift lanes by a compile-time
            // constant `n`. All return the same `Vector[T, N]`. The permutation
            // is fixed at compile time (it lowers to a constant lane shuffle),
            // so the rotate amount must be a non-negative integer literal — a
            // runtime amount has no constant shuffle mask.
            "reverse" => {
                if !args.is_empty() {
                    self.type_error(
                        "'reverse' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                }
                Type::Vector {
                    element: Box::new(elem),
                    lanes: lanes.clone(),
                }
            }
            "rotate_lanes_left" | "rotate_lanes_right" => {
                let vec_ty = Type::Vector {
                    element: Box::new(elem.clone()),
                    lanes: lanes.clone(),
                };
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "'{method}' takes exactly one argument (the rotate amount), \
                             found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return vec_ty;
                }
                let _ = self.infer_expr(&args[0].value);
                if !matches!(&args[0].value.kind, ExprKind::Integer(n, _) if *n >= 0) {
                    self.type_error(
                        format!(
                            "'{method}' requires a non-negative compile-time integer literal \
                             rotate amount"
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                vec_ty
            }
            // Lane replace (design.md § Portable SIMD, "Lane access /
            // mutation"): `v.replace(i, x) -> Vector[T, N]` returns a new
            // vector with lane `i` set to `x` (the receiver is unchanged — the
            // in-place `set(i, x)` is the paired follow-on). The index is a
            // runtime integer, bounds-checked at run time exactly like the
            // `v[i]` lane read; `x` must be assignable to the element type `T`
            // (suffixless numeric literals coerce, as in construction).
            "replace" => {
                let vec_ty = Type::Vector {
                    element: Box::new(elem.clone()),
                    lanes: lanes.clone(),
                };
                if args.len() != 2 {
                    self.type_error(
                        format!(
                            "'replace' takes exactly two arguments (index, value), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return vec_ty;
                }
                let idx_ty = self.infer_expr(&args[0].value);
                if !matches!(idx_ty, Type::Int(_) | Type::UInt(_)) && idx_ty != Type::Error {
                    self.type_error(
                        format!(
                            "'replace' index must be an integer, found '{}'",
                            type_display(&idx_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                self.check_expr(&args[1].value, &elem);
                vec_ty
            }
            // Lane shuffle (design.md § Portable SIMD, "Lane shuffling"):
            // `v.shuffle([i0, i1, .., i_{M-1}]) -> Vector[T, M]` gathers source
            // lanes by a compile-time index list — result lane `j` = source
            // lane `indices[j]`. The result lane count `M` is the index-list
            // length and may differ from the source `N`. The design's
            // turbofish form `shuffle::<[i64; M]>()` is not yet parseable, so
            // the index list is a literal-array argument. Each index must be a
            // non-negative integer literal in range `[0, N)`.
            "shuffle" => {
                let src_vec = Type::Vector {
                    element: Box::new(elem.clone()),
                    lanes: lanes.clone(),
                };
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "'shuffle' takes exactly one argument (the index list), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return src_vec;
                }
                let ExprKind::ArrayLiteral(items) = &args[0].value.kind else {
                    self.type_error(
                        "'shuffle' requires a compile-time array literal of lane indices, \
                         e.g. v.shuffle([0, 2, 1, 3])"
                            .to_string(),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    let _ = self.infer_expr(&args[0].value);
                    return src_vec;
                };
                if items.is_empty() {
                    self.type_error(
                        "'shuffle' index list must select at least one lane".to_string(),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Type::Error;
                }
                let n = lanes.as_usize();
                for it in items {
                    let _ = self.infer_expr(it);
                    match &it.kind {
                        ExprKind::Integer(v, _) if *v >= 0 => {
                            if let Some(nn) = n {
                                if (*v as usize) >= nn {
                                    self.type_error(
                                        format!(
                                            "shuffle index {v} out of range for a {nn}-lane \
                                             source vector (valid indices are 0..{nn})"
                                        ),
                                        it.span,
                                        TypeErrorKind::TypeMismatch,
                                    );
                                }
                            }
                        }
                        _ => {
                            self.type_error(
                                "'shuffle' indices must be non-negative integer literals"
                                    .to_string(),
                                it.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                Type::Vector {
                    element: Box::new(elem),
                    lanes: ConstArg::Literal(items.len() as i64),
                }
            }
            // Masked store (design.md § Portable SIMD, "Masked load/store"):
            // `v.store_masked(slice, mask)` writes each active lane `v[i]`
            // through a `mut Slice[T]`. Lane `i` is active iff `mask[i]`; an
            // active lane past the slice length traps at run time, an inactive
            // lane leaves the slice untouched. The destination must be a
            // *mutable* slice (the write side of `load_masked`); the receiver
            // vector is read-only, so this needs no value-receiver write-back.
            "store_masked" => {
                if args.len() != 2 {
                    self.type_error(
                        format!(
                            "'store_masked' takes exactly two arguments (slice, mask), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return Type::Unit;
                }
                let slice_ty = self.infer_expr(&args[0].value);
                match &slice_ty {
                    Type::Slice {
                        element: arg_elem,
                        mutable: true,
                    } => {
                        if **arg_elem != elem && !matches!(**arg_elem, Type::Error) {
                            self.type_error(
                                format!(
                                    "'store_masked' expects a 'mut Slice[{}]' matching the \
                                     Vector element, found 'mut Slice[{}]'",
                                    type_display(&elem),
                                    type_display(arg_elem)
                                ),
                                args[0].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                    Type::Slice { mutable: false, .. } => {
                        self.type_error(
                            "'store_masked' requires a 'mut Slice[T]' destination (the slice \
                             must be mutable to write into)"
                                .to_string(),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                    Type::Error => {}
                    other => {
                        self.type_error(
                            format!(
                                "'store_masked' expects a 'mut Slice[{}]' first argument, \
                                 found '{}'",
                                type_display(&elem),
                                type_display(other)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                let mask_ty = self.infer_expr(&args[1].value);
                let expected_mask = Type::Vector {
                    element: Box::new(Type::Bool),
                    lanes: lanes.clone(),
                };
                if mask_ty != expected_mask && mask_ty != Type::Error {
                    self.type_error(
                        format!(
                            "'store_masked' mask must be a '{}' (a vector comparison result), \
                             found '{}'",
                            type_display(&expected_mask),
                            type_display(&mask_ty)
                        ),
                        args[1].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                Type::Unit
            }
            // Scatter (design.md § Portable SIMD, "Gather / scatter"):
            // `v.scatter(slice, indices)` writes each lane `v[i]` to
            // `slice[indices[i]]` through a `mut Slice[T]`. The destination
            // must be a mutable slice; `indices` is an integer vector of the
            // same lane count; every lane is active (no mask) and each index is
            // bounds-checked at run time. The write mirror of `gather`.
            "scatter" => {
                if args.len() != 2 {
                    self.type_error(
                        format!(
                            "'scatter' takes exactly two arguments (slice, indices), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for a in args {
                        self.infer_expr(&a.value);
                    }
                    return Type::Unit;
                }
                let slice_ty = self.infer_expr(&args[0].value);
                match &slice_ty {
                    Type::Slice {
                        element: arg_elem,
                        mutable: true,
                    } => {
                        if **arg_elem != elem && !matches!(**arg_elem, Type::Error) {
                            self.type_error(
                                format!(
                                    "'scatter' expects a 'mut Slice[{}]' matching the Vector \
                                     element, found 'mut Slice[{}]'",
                                    type_display(&elem),
                                    type_display(arg_elem)
                                ),
                                args[0].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                    Type::Slice { mutable: false, .. } => {
                        self.type_error(
                            "'scatter' requires a 'mut Slice[T]' destination (the slice must \
                             be mutable to write into)"
                                .to_string(),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                    Type::Error => {}
                    other => {
                        self.type_error(
                            format!(
                                "'scatter' expects a 'mut Slice[{}]' first argument, found '{}'",
                                type_display(&elem),
                                type_display(other)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                let idx_ty = self.infer_expr(&args[1].value);
                match &idx_ty {
                    Type::Vector {
                        element: ie,
                        lanes: il,
                    } => {
                        if !matches!(**ie, Type::Int(_) | Type::UInt(_) | Type::Error) {
                            self.type_error(
                                format!(
                                    "'scatter' indices must be an integer vector, found '{}'",
                                    type_display(&idx_ty)
                                ),
                                args[1].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        } else if il != lanes {
                            self.type_error(
                                format!(
                                    "'scatter' indices must have the same lane count as the \
                                     vector ('{}'), found '{}'",
                                    type_display(&Type::Vector {
                                        element: Box::new(elem.clone()),
                                        lanes: lanes.clone(),
                                    }),
                                    type_display(&idx_ty)
                                ),
                                args[1].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                    Type::Error => {}
                    other => {
                        self.type_error(
                            format!(
                                "'scatter' indices must be an integer vector, found '{}'",
                                type_display(other)
                            ),
                            args[1].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Unit
            }
            _ => {
                self.type_error(
                    format!(
                        "no method '{}' on Vector[{}, _] (supported: dot, cross, \
                         reduce_sum, reduce_product, reduce_min, reduce_max, \
                         reduce_and, reduce_or, reduce_xor, reverse, \
                         rotate_lanes_left, rotate_lanes_right, replace, shuffle, \
                         store_masked, scatter; select on a Vector[bool, N] mask)",
                        method,
                        type_display(&elem)
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                for a in args {
                    self.infer_expr(&a.value);
                }
                Type::Error
            }
        }
    }

    /// `Result[ok, AllocError]` — the return shape of every fallible-allocation
    /// `try_*` companion (phase-8-stdlib-floor item 2). `AllocError` is the
    /// baked prelude enum, available without import.
    pub(super) fn result_alloc_error_type(&self, ok: Type) -> Type {
        Type::Named {
            name: "Result".to_string(),
            args: vec![
                ok,
                Type::Named {
                    name: "AllocError".to_string(),
                    args: Vec::new(),
                },
            ],
        }
    }

    /// `true` when `object` infers to a builtin heap-allocating collection
    /// (`Vec` / `VecDeque` / `Map` / `Set` / `SortedSet` / `String`), peeling
    /// `ref` / `mut ref`. Gates the `try_*` companion interception so it only
    /// fires for the builtin collections whose alloc-bearing methods it mirrors
    /// — a user type that defines its own `try_push` / `try_clone` / … falls
    /// through to normal dispatch. `infer_expr` is idempotent for an
    /// already-checked receiver, so this pre-inference is side-effect-free.
    pub(super) fn receiver_is_alloc_collection(&mut self, object: &Expr) -> bool {
        self.alloc_collection_receiver_name(object).is_some()
    }

    /// Builtin-collection display name of `object`'s receiver type (`"Vec"` /
    /// `"VecDeque"` / `"Map"` / `"Set"` / `"SortedSet"` / `"String"`), peeling
    /// `ref` / `mut ref`; `None` for any other type. Drives both the `try_*`
    /// companion gate and the `E_PANICKING_ALLOC_REJECTED` subject string.
    pub(super) fn alloc_collection_receiver_name(&mut self, object: &Expr) -> Option<String> {
        fn coll_name(ty: &Type) -> Option<String> {
            match ty {
                Type::Str => Some("String".to_string()),
                Type::Named { name, .. }
                    if matches!(
                        name.as_str(),
                        "Vec" | "VecDeque" | "Map" | "SortedMap" | "Set" | "SortedSet"
                    ) =>
                {
                    Some(name.clone())
                }
                Type::Ref(inner) | Type::MutRef(inner) => coll_name(inner),
                _ => None,
            }
        }
        coll_name(&self.infer_expr(object))
    }

    /// Type `gpu.dispatch(kernel, buffer)` (GPU spike slice-0c) as the
    /// element-wise map it is: `kernel` must be a bare identifier naming a
    /// `#[gpu] fn(f32) -> f32`, `buffer` must be `Vec[f32]`, and the result is
    /// a fresh `Vec[f32]` of the same length. On the happy path the WGSL shader
    /// `gpu_wgsl::emit_kernel` produces is stashed in `gpu_dispatch_wgsl` keyed
    /// on the kernel argument's span so codegen can bake it without re-walking
    /// the AST (codegen-containment: the `ast`-importing emit stays out of
    /// `codegen.rs`). Every rejection is a focused `E_GPU_DISPATCH_*`
    /// diagnostic; the return type stays `Vec[f32]` so downstream inference has
    /// something concrete to work with even on error.
    /// Type `critical_section.acquire()` (design.md § Critical sections). Takes
    /// no arguments and returns the RAII `CriticalSectionGuard`. The guard's
    /// Drop (hand-rolled in codegen) re-enables interrupts at end of scope; the
    /// `writes(Hardware)` effect is contributed by the effectchecker's
    /// `critical_section.acquire` seed (mirroring the `volatile_*` MMIO seeds).
    fn infer_critical_section_acquire(&mut self, args: &[CallArg], span: &Span) -> Type {
        let guard = Type::Named {
            name: "CriticalSectionGuard".to_string(),
            args: vec![],
        };
        if !args.is_empty() {
            self.type_error(
                format!(
                    "`critical_section.acquire` takes no arguments, found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            // Still type the args so downstream diagnostics don't cascade.
            for arg in args {
                self.infer_expr(&arg.value);
            }
        }
        self.record_expr_type(span, &guard);
        guard
    }

    /// `gpu.upload(vec)` (GPU-SLIP-4b-2): move a SoA `Vec[S]` to a resident GPU
    /// buffer and return an owned `GpuBuffer[S]` handle. `vec` must be a bare
    /// binding carrying a `layout` block over an all-`f32` struct `S` (the same
    /// buffer shape `gpu.dispatch` accepts) — codegen reads its per-group
    /// pointers and calls `karac_runtime_gpu_upload_soa`. The `Vec` is MOVED
    /// (the magic-module arg default), so the host binding is consumed. No WGSL
    /// is baked (a pure memory transfer, no kernel).
    fn infer_gpu_upload(&mut self, args: &[CallArg], span: &Span) -> Type {
        fn te_name(ty: &TypeExpr) -> Option<&str> {
            match &ty.kind {
                TypeKind::Path(p) if p.generic_args.is_none() && p.segments.len() == 1 => {
                    Some(p.segments[0].as_str())
                }
                _ => None,
            }
        }
        let gpu_buffer = |elem: Type| Type::Named {
            name: "GpuBuffer".to_string(),
            args: vec![elem],
        };
        if args.len() != 1 {
            self.type_error(
                format!(
                    "error[E_GPU_UPLOAD_ARITY]: `gpu.upload` takes exactly one buffer — \
                     `gpu.upload(vec)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return gpu_buffer(Type::Error);
        }
        let buf_ty = self.infer_expr(&args[0].value);
        // Must be `Vec[S]` over a nullary struct name.
        let struct_ty = match &buf_ty {
            Type::Named { name, args: ta }
                if name == "Vec"
                    && ta.len() == 1
                    && matches!(&ta[0], Type::Named { args: sa, .. } if sa.is_empty()) =>
            {
                ta[0].clone()
            }
            _ => {
                self.type_error(
                    "error[E_GPU_UPLOAD_BUFFER]: `gpu.upload` requires a `Vec[S]` over a struct \
                     element with a `layout` block"
                        .to_string(),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return gpu_buffer(Type::Error);
            }
        };
        let Type::Named {
            name: struct_name, ..
        } = &struct_ty
        else {
            return gpu_buffer(Type::Error);
        };
        // The element must be an all-`f32` struct (the decided GPU precision).
        let sdef = self.program.items.iter().find_map(|it| match it {
            Item::StructDef(s) if s.name == *struct_name => Some(s),
            _ => None,
        });
        match sdef {
            Some(s) if s.fields.iter().all(|f| te_name(&f.ty) == Some("f32")) => {}
            Some(_) => {
                self.type_error(
                    format!(
                        "error[E_GPU_UPLOAD_BUFFER]: every field of `{struct_name}` must be `f32` \
                         (the decided GPU precision) to `gpu.upload`"
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return gpu_buffer(struct_ty);
            }
            None => {
                self.type_error(
                    format!(
                        "error[E_GPU_UPLOAD_BUFFER]: `gpu.upload` buffer element `{struct_name}` \
                         is not a struct"
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return gpu_buffer(struct_ty);
            }
        }
        // The buffer must be a bare binding with a matching `layout` block —
        // codegen reads the per-group pointers by name (`active_soa_layout`).
        let ExprKind::Identifier(buf_name) = &args[0].value.kind else {
            self.type_error(
                "error[E_GPU_UPLOAD_BUFFER]: `gpu.upload` requires a bare binding carrying a \
                 `layout` block (bind the buffer to a `let` first)"
                    .to_string(),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_buffer(struct_ty);
        };
        // GPU-SLIP-4h: an un-layouted binding is fine when the program
        // declares NO `layout` block over `S` — codegen then uploads the
        // plain AoS buffer as ONE interleaved device group (the
        // measured-fastest default). When some layout for `S` DOES exist,
        // the grouping is the user's explicit choice and an unbound
        // binding stays an error (upload/dispatch/download must agree on
        // the grouping, and "which layout did you mean" is ambiguous).
        let elem_is_struct_of = |te: &TypeExpr| -> bool {
            match &te.kind {
                crate::ast::TypeKind::Path(p) => {
                    p.segments.len() == 1
                        && p.segments[0] == "Vec"
                        && p.generic_args.as_ref().is_some_and(|ga| {
                            ga.iter().any(|a| match a {
                                crate::ast::GenericArg::Type(t) => match &t.kind {
                                    crate::ast::TypeKind::Path(ep) => {
                                        ep.segments.len() == 1 && ep.segments[0] == *struct_name
                                    }
                                    _ => false,
                                },
                                _ => false,
                            })
                        })
                }
                _ => false,
            }
        };
        let has_named_layout = self
            .program
            .items
            .iter()
            .any(|it| matches!(it, Item::LayoutDef(l) if l.name == *buf_name));
        let struct_has_layout =
            self.program.items.iter().any(
                |it| matches!(it, Item::LayoutDef(l) if elem_is_struct_of(&l.collection_type)),
            );
        if !has_named_layout && struct_has_layout {
            self.type_error(
                format!(
                    "error[E_GPU_UPLOAD_BUFFER]: `gpu.upload` requires the `layout` binding for \
                     `{struct_name}` — a `layout` block over `{struct_name}` exists, so bind that \
                     variable (or remove the layout to use the default interleaved GPU buffer)"
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_buffer(struct_ty);
        }
        gpu_buffer(struct_ty)
    }

    /// `gpu.download(buf)` (GPU-SLIP-4b-2): move a `GpuBuffer[S]` handle back to
    /// a host `Vec[S]`. The handle is MOVED (consumed) — the magic-module arg
    /// default — so it cannot be used again and its scope-exit free is
    /// suppressed. Returns `Vec[S]`; codegen calls `karac_runtime_gpu_download_soa`
    /// and (if the receiving binding is a SoA `layout`) scatters the AoS result
    /// into its per-group buffers, exactly like a `gpu.dispatch` result.
    fn infer_gpu_download(&mut self, args: &[CallArg], span: &Span) -> Type {
        let vec_of = |elem: Type| Type::Named {
            name: "Vec".to_string(),
            args: vec![elem],
        };
        if args.len() != 1 {
            self.type_error(
                format!(
                    "error[E_GPU_DOWNLOAD_ARITY]: `gpu.download` takes exactly one buffer handle — \
                     `gpu.download(buf)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return vec_of(Type::Error);
        }
        let buf_ty = self.infer_expr(&args[0].value);
        match &buf_ty {
            Type::Named { name, args: ta } if name == "GpuBuffer" && ta.len() == 1 => {
                vec_of(ta[0].clone())
            }
            _ => {
                self.type_error(
                    "error[E_GPU_DOWNLOAD_BUFFER]: `gpu.download` requires a `GpuBuffer[S]` handle \
                     (the result of `gpu.upload` / `gpu.dispatch`)"
                        .to_string(),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                vec_of(Type::Error)
            }
        }
    }

    /// `gpu.sum` / `gpu.prod` / `gpu.min` / `gpu.max` — a whole-buffer
    /// reduction over `Vec[f32]` collapsing to ONE value (B-2026-08-19-10,
    /// extended by B-2026-08-19-13).
    ///
    /// Named rather than combiner-taking on purpose. A user-supplied fold would
    /// have to be associative for a tree reduction to be meaningful, and
    /// nothing in the language can check that — a non-associative combiner
    /// would produce a plausible, order-dependent, irreproducible number. A
    /// named op moves that obligation to us, where it is discharged once.
    ///
    /// The result is bit-for-bit reproducible across `karac run` and
    /// `karac build` because both sides use the tree order specified in
    /// [`crate::reduce_kernel::tree_reduce_f32`]; see that function for why the
    /// order is language semantics rather than an implementation detail.
    ///
    /// `sum`/`prod` yield `f32`; `min`/`max` yield `Option[f32]`, because an
    /// empty buffer has no extremum — see [`gpu_reduce_result_ty`].
    /// `gpu.sum(buf.mass)` — reduce ONE FIELD of a buffer already resident on
    /// the device, with no host round-trip (GPU-SLIP-4b-3).
    ///
    /// **Why a field projection rather than a whole buffer.** `gpu.upload`
    /// takes a `Vec[S]` over an all-`f32` STRUCT, so a `GpuBuffer[S]` holds
    /// records, and "the sum of a buffer of records" names nothing. The
    /// quantity a sim loop actually wants — total mass, peak velocity — is a
    /// reduction over ONE field, and `buf.mass` already parses as an ordinary
    /// `FieldAccess`, so the surface needs no new syntax.
    ///
    /// **The receiver may be a binding or a temporary**, and the difference is
    /// who frees the buffer. `buf.mass` reduces a buffer someone else owns and
    /// must not free it; `gpu.upload(cells).mass` and
    /// `gpu.dispatch(k, buf).mass` reduce a buffer that has no owner at all —
    /// no `let` bound it, so nothing else will ever free it, and the reduction
    /// site is the only place that can. `temporary` carries that one bit down
    /// to codegen, which emits the free after the fold.
    ///
    /// The bit is syntactic — see [`Self::receiver_is_a_place`]. A PLACE (a
    /// binding, `self`, or a projection out of one) is owned by whoever
    /// declared it and is only read; anything else produced the buffer on the
    /// spot and owns it alone.
    ///
    /// Returns the same type the host-side reduction does, and records only
    /// `(struct, field)` — see [`TypeCheckResult::gpu_resident_field`] for why
    /// the physical offset is codegen's to resolve.
    fn infer_gpu_resident_field_reduce(
        &mut self,
        arg: &Expr,
        target: ResidentField<'_>,
        span: &Span,
        op: ReduceOp,
        spelling: &str,
    ) -> Type {
        let ResidentField {
            struct_name,
            field,
            temporary,
        } = target;
        let f32_ty = Type::Float(FloatSize::F32);
        let Some(info) = self.env.structs.get(struct_name) else {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_FIELD]: `gpu.{spelling}` cannot see the fields of \
                     `{struct_name}`"
                ),
                arg.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_reduce_result_ty(op, f32_ty);
        };
        let Some((_, field_ty, _)) = info.fields.iter().find(|(n, _, _)| n == field) else {
            let known: Vec<&str> = info.fields.iter().map(|(n, _, _)| n.as_str()).collect();
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_FIELD]: `{struct_name}` has no field `{field}` — \
                     `gpu.{spelling}` over a device buffer reduces one of its fields ({})",
                    known.join(", ")
                ),
                arg.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_reduce_result_ty(op, f32_ty);
        };
        // `gpu.upload` already rejects a struct with a non-`f32` field, so this
        // is unreachable through a well-typed program — but it is the guard that
        // keeps the emitted shader's `array<f32>` binding honest if that ever
        // widens, and it costs one comparison.
        if !matches!(field_ty, Type::Float(FloatSize::F32)) {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_FIELD]: `gpu.{spelling}` reduces an `f32` field — \
                     `{struct_name}.{field}` is `{}`",
                    crate::typechecker::types::type_display(field_ty)
                ),
                arg.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_reduce_result_ty(op, f32_ty);
        }

        // Only the CONTIGUOUS fold kernel is baked here — it folds the partials
        // that level 0 leaves behind and is layout-independent. The strided
        // level-0 kernel is codegen's, because only codegen knows the field's
        // group and offset.
        match crate::gpu_wgsl::emit_reduce_kernel(gpu_reduce_shader_op(op), "f32") {
            Ok(wgsl) => {
                self.gpu_dispatch_wgsl
                    .insert(SpanKey(arg.span.offset, arg.span.length), wgsl);
                self.gpu_resident_field.insert(
                    SpanKey(arg.span.offset, arg.span.length),
                    (struct_name.to_string(), field.to_string(), temporary),
                );
            }
            Err(e) => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_KERNEL]: cannot lower `gpu.{spelling}` to a GPU \
                         shader — {}",
                        e.reason()
                    ),
                    arg.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        let result = gpu_reduce_result_ty(op, f32_ty);
        self.record_expr_type(span, &result);
        result
    }

    /// Whether `object` is worth inferring as a possible device buffer, for
    /// the receiver of `gpu.<reduce>(<object>.field)`.
    ///
    /// The point is not to guess the type — it is to leave alone the receivers
    /// that [`Self::infer_field_access`] handles SYNTACTICALLY, before it ever
    /// infers the object: a primitive associated const (`i64.MAX`), an
    /// `ExitCode` constant, a bare type name. All three are identifiers that
    /// are not local bindings, and routing one through `infer_expr` here would
    /// bypass the intercept and raise the wrong diagnostic for it.
    ///
    /// A device buffer is always either a local binding or a temporary from a
    /// call, so declining an out-of-scope identifier costs nothing: `GpuBuffer`
    /// is not a nameable type, so it can never be reached through one.
    fn may_be_a_device_buffer(&self, object: &Expr) -> bool {
        match &object.kind {
            ExprKind::Identifier(name) => self.local_scope.lookup(name).is_some(),
            _ => true,
        }
    }

    /// Whether the receiver of a resident field reduction names a PLACE that
    /// outlives the reduction — a binding, `self`, or a projection out of one
    /// — rather than a temporary the call itself produced.
    ///
    /// This is the entire ownership question for the lowering, and the
    /// receiver's shape answers it: a place belongs to whoever declared it and
    /// has to survive being read, while a temporary has no owner at all, so
    /// the reduction is the only site that can free it.
    ///
    /// Deliberately NOT `ast::assign_target_root`, which asks a neighbouring
    /// question and answers `None` for `self` because `self` is not an
    /// assignment target. `self.grid` is a field of a struct someone else owns
    /// — the case that most needs reading rather than freeing — so it belongs
    /// on the place side here.
    ///
    /// Before `GpuBuffer` became a nameable type this could be (and was) the
    /// cruder test "a bare identifier": a buffer could only ever live in a
    /// local, so a non-identifier receiver was necessarily a temporary. Making
    /// the type storable is exactly what invalidated that shortcut — a field
    /// access can now reach a buffer the struct owns.
    fn receiver_is_a_place(object: &Expr) -> bool {
        match &object.kind {
            ExprKind::Identifier(_) | ExprKind::SelfValue => true,
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => Self::receiver_is_a_place(object),
            _ => false,
        }
    }

    fn infer_gpu_reduce(
        &mut self,
        args: &[CallArg],
        span: &Span,
        op: ReduceOp,
        spelling: &str,
    ) -> Type {
        if args.len() != 1 {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_ARITY]: `gpu.{spelling}` takes exactly one buffer — \
                     `gpu.{spelling}(buffer)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return gpu_reduce_result_ty(op, Type::Float(FloatSize::F32));
        }

        // GPU-SLIP-4b-3: `gpu.sum(buf.mass)` — a RESIDENT field reduction, which
        // never uploads. Decided before the argument is typed as a value,
        // because `buf.mass` on a `GpuBuffer[S]` is not a field access the
        // ordinary rules would accept.
        //
        // The RECEIVER is inferred here, exactly once, and its type is handed
        // to `infer_field_access_on_ty` when it turns out not to be a buffer.
        // Inferring it and then falling through to `infer_expr` on the whole
        // field access would infer it a SECOND time and report every error
        // inside it twice — which is why this reads the object rather than the
        // field access, and why the ordinary path below is reached with a type
        // rather than by re-walking the expression.
        let buf_ty = match &args[0].value.kind {
            ExprKind::FieldAccess { object, field } if self.may_be_a_device_buffer(object) => {
                let obj_ty = self.infer_expr(object);
                // A BORROWED buffer is still a buffer: `ref GpuBuffer[S]` is
                // exactly the read-only use a reduction makes of its receiver,
                // so a `ref` parameter is the natural way to pass one to a
                // function that only totals a field. Projecting through the
                // borrow matches what field access does for every other
                // aggregate receiver.
                let obj_ty = match &obj_ty {
                    Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
                    _ => obj_ty,
                };
                if let Type::Named { name, args: ta } = &obj_ty {
                    if name == "GpuBuffer" && ta.len() == 1 {
                        if let Type::Named { name: sname, .. } = &ta[0] {
                            let sname = sname.clone();
                            let field = field.clone();
                            return self.infer_gpu_resident_field_reduce(
                                &args[0].value,
                                ResidentField {
                                    struct_name: &sname,
                                    field: &field,
                                    temporary: !Self::receiver_is_a_place(object),
                                },
                                span,
                                op,
                                spelling,
                            );
                        }
                    }
                }
                // Not a buffer after all — an ordinary field access whose
                // object is already typed. Finish it from that type and record
                // the result for the whole access, which is the only thing
                // `infer_expr` would have done on top of `infer_field_access`.
                let ty = self.infer_field_access_on_ty(obj_ty, field, &args[0].value.span);
                self.record_expr_type(&args[0].value.span, &ty);
                ty
            }
            _ => self.infer_expr(&args[0].value),
        };
        let elem = match &buf_ty {
            Type::Named { name, args: ta } if name == "Vec" && ta.len() == 1 => ta[0].clone(),
            _ => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_BUFFER]: `gpu.{spelling}` takes a `Vec[f32]`, \
                         `Vec[i32]` or `Vec[u32]` (found `{}`)",
                        crate::typechecker::types::type_display(&buf_ty)
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return gpu_reduce_result_ty(op, Type::Float(FloatSize::F32));
            }
        };
        // The element set: `f32` for every op, plus `i32`/`u32` for the ops
        // whose overflow question is settled (design.md § Integer reductions
        // overflow-check). Integers route to the CHECKED emitter, which
        // carries a device-side overflow flag — the unchecked float tree would
        // wrap where Kāra traps.
        let elem_spelling = match &elem {
            Type::Float(FloatSize::F32) => Some("f32"),
            Type::Int(IntSize::I32) => Some("i32"),
            Type::UInt(UIntSize::U32) => Some("u32"),
            _ => None,
        };
        let Some(elem_spelling) = elem_spelling else {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.{spelling}` takes a `Vec[f32]`, \
                     `Vec[i32]` or `Vec[u32]` (found `Vec[{}]`)",
                    crate::typechecker::types::type_display(&elem)
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_reduce_result_ty(op, Type::Float(FloatSize::F32));
        };
        let is_int = elem_spelling != "f32";

        let emitted = if is_int {
            // Record the element SPELLING for codegen, which cannot see it: a
            // `Vec`'s data pointer is opaque at the LLVM level. It decides two
            // things — the runtime entry point (the integer one can trap), and
            // whether the 32-bit result zero- or sign-extends into the i64
            // carrier. Keyed on the same span as the shader.
            self.gpu_reduce_int_elems.insert(
                SpanKey(args[0].value.span.offset, args[0].value.span.length),
                elem_spelling.to_string(),
            );
            crate::gpu_wgsl::emit_int_reduce_kernel(gpu_reduce_shader_op(op), elem_spelling)
        } else {
            crate::gpu_wgsl::emit_reduce_kernel(gpu_reduce_shader_op(op), elem_spelling)
        };
        match emitted {
            Ok(wgsl) => {
                self.gpu_dispatch_wgsl.insert(
                    SpanKey(args[0].value.span.offset, args[0].value.span.length),
                    wgsl,
                );
            }
            Err(e) => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_KERNEL]: cannot lower `gpu.{spelling}` to a GPU \
                         shader — {}",
                        e.reason()
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        let result = gpu_reduce_result_ty(op, elem);
        self.record_expr_type(span, &result);
        result
    }

    /// `gpu.dot(a, b)` — the fused multiply-then-sum reduction
    /// (B-2026-08-19-13).
    ///
    /// Separate from [`Self::infer_gpu_reduce`] because it is the only
    /// reduction that reads two buffers, and because it needs TWO shaders
    /// recorded rather than one: a level-0 kernel that forms the product on
    /// load, and the ordinary SUM kernel that folds the per-workgroup partials
    /// afterwards. Reusing the sum kernel for every later level is what makes
    /// `gpu.dot(a, b)` and `gpu.sum(a * b)` the same number to the last bit —
    /// after level 0 they are the same computation.
    ///
    /// The two shaders are keyed on the two ARGUMENT spans (level-0 kernel on
    /// `a`'s, fold kernel on `b`'s) because `gpu_dispatch_wgsl` holds one
    /// shader per span and the two arguments are distinct source positions
    /// even when they name the same variable. Codegen reads them back the same
    /// way.
    fn infer_gpu_dot(&mut self, args: &[CallArg], span: &Span) -> Type {
        let f32_ty = Type::Float(FloatSize::F32);
        if args.len() != 2 {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_ARITY]: `gpu.dot` takes exactly two buffers — \
                     `gpu.dot(a, b)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return f32_ty;
        }

        // Both buffers must be `Vec` of the SAME supported element type.
        // Inferred independently so a wrong second argument is reported
        // against ITS OWN span, and compared afterwards so a MIXED pair
        // (`Vec[f32]` against `Vec[i32]`) is its own error rather than being
        // silently resolved to whichever came first.
        let mut elems: Vec<Type> = Vec::with_capacity(2);
        for arg in args.iter().take(2) {
            let ty = self.infer_expr(&arg.value);
            let elem = match &ty {
                Type::Named { name, args: ta } if name == "Vec" && ta.len() == 1 => ta[0].clone(),
                _ => Type::Error,
            };
            let ok = matches!(
                &elem,
                Type::Float(FloatSize::F32) | Type::Int(IntSize::I32) | Type::UInt(UIntSize::U32)
            );
            if !ok {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_BUFFER]: `gpu.dot` takes two `Vec[f32]`, \
                         `Vec[i32]` or `Vec[u32]` buffers (found `{}`)",
                        crate::typechecker::types::type_display(&ty)
                    ),
                    arg.value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return f32_ty;
            }
            elems.push(elem);
        }
        if elems[0] != elems[1] {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.dot` operands must share an element \
                     type (found `{}` and `{}`) — a mixed pair has no single overflow rule, \
                     and for integers the rule decides which programs trap",
                    crate::typechecker::types::type_display(&elems[0]),
                    crate::typechecker::types::type_display(&elems[1])
                ),
                args[1].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return f32_ty;
        }
        let elem_spelling = match &elems[0] {
            Type::Int(IntSize::I32) => "i32",
            Type::UInt(UIntSize::U32) => "u32",
            _ => "f32",
        };
        let is_int = elem_spelling != "f32";
        if is_int {
            // Codegen cannot see the element type through a `Vec`'s opaque
            // data pointer; the spelling selects the entry point that traps.
            self.gpu_reduce_int_elems.insert(
                SpanKey(args[0].value.span.offset, args[0].value.span.length),
                elem_spelling.to_string(),
            );
        }

        // Equal lengths are a RUNTIME condition — nothing in the type system
        // carries a Vec's length — so the runtime entry point traps on a
        // mismatch rather than truncating to the shorter buffer.
        let (level0, fold) = if is_int {
            (
                crate::gpu_wgsl::emit_int_dot_kernel(elem_spelling),
                crate::gpu_wgsl::emit_int_reduce_kernel(ReduceOp::Sum, elem_spelling),
            )
        } else {
            (
                crate::gpu_wgsl::emit_dot_kernel("f32"),
                crate::gpu_wgsl::emit_reduce_kernel(ReduceOp::Sum, "f32"),
            )
        };
        match (level0, fold) {
            (Ok(dot_wgsl), Ok(sum_wgsl)) => {
                self.gpu_dispatch_wgsl.insert(
                    SpanKey(args[0].value.span.offset, args[0].value.span.length),
                    dot_wgsl,
                );
                self.gpu_dispatch_wgsl.insert(
                    SpanKey(args[1].value.span.offset, args[1].value.span.length),
                    sum_wgsl,
                );
            }
            (Err(e), _) | (_, Err(e)) => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_KERNEL]: cannot lower `gpu.dot` to a GPU shader — {}",
                        e.reason()
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        // An integer dot returns the ELEMENT type, exactly as `gpu.sum` does
        // over the same buffer — the identity `dot == sum(a * b)` would not
        // survive a different result type.
        let result = elems[0].clone();
        self.record_expr_type(span, &result);
        result
    }

    /// `gpu.argmin(buf)` / `gpu.argmax(buf)` — the INDEX of the extremum
    /// (B-2026-08-19-13).
    ///
    /// Separate from [`Self::infer_gpu_reduce`] on two counts. The result type
    /// is `Option[i64]` whatever the element type, because an index is not an
    /// element — matching `Stats.argmin`, which says the same. And it needs
    /// TWO shaders: a level-0 kernel that seeds every element as its own
    /// candidate, and a fold kernel that takes the surviving candidate indices
    /// and re-reads their values from the original buffer.
    ///
    /// The two are keyed on the BUFFER-argument span and the CALL span
    /// respectively — one argument means the `gpu.dot` trick of using two
    /// argument spans is unavailable, and those two spans are always distinct
    /// (the call encloses its argument). Codegen reads them back the same way.
    fn infer_gpu_arg(
        &mut self,
        args: &[CallArg],
        span: &Span,
        op: ReduceOp,
        spelling: &str,
    ) -> Type {
        let result = Type::Named {
            name: "Option".to_string(),
            args: vec![Type::Int(IntSize::I64)],
        };
        if args.len() != 1 {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_ARITY]: `gpu.{spelling}` takes exactly one buffer — \
                     `gpu.{spelling}(buffer)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return result;
        }

        let buf_ty = self.infer_expr(&args[0].value);
        let elem = match &buf_ty {
            Type::Named { name, args: ta } if name == "Vec" && ta.len() == 1 => ta[0].clone(),
            _ => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_BUFFER]: `gpu.{spelling}` takes a `Vec[f32]` (found \
                         `{}`)",
                        crate::typechecker::types::type_display(&buf_ty)
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return result;
            }
        };
        let elem_spelling = match &elem {
            Type::Float(FloatSize::F32) => Some("f32"),
            Type::Int(IntSize::I32) => Some("i32"),
            Type::UInt(UIntSize::U32) => Some("u32"),
            _ => None,
        };
        let Some(elem_spelling) = elem_spelling else {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.{spelling}` takes a `Vec[f32]`, \
                     `Vec[i32]` or `Vec[u32]` (found `Vec[{}]`)",
                    crate::typechecker::types::type_display(&elem)
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result;
        };
        if elem_spelling != "f32" {
            // The INTERPRETER needs this: a `Value::Int` carries no width or
            // sign, so a `Vec[u32]` of small values is indistinguishable from
            // a `Vec[i32]` by inspection — and the two order differently above
            // 2^31, which is exactly where an argmin would answer backwards.
            // Codegen does not need it (the shader carries the comparison and
            // an index needs no widening decision), but one table serving both
            // beats a second one serving one.
            self.gpu_reduce_int_elems.insert(
                SpanKey(args[0].value.span.offset, args[0].value.span.length),
                elem_spelling.to_string(),
            );
        }

        let seed = crate::gpu_wgsl::emit_arg_kernel(op, elem_spelling, false);
        let fold = crate::gpu_wgsl::emit_arg_kernel(op, elem_spelling, true);
        match (seed, fold) {
            (Ok(seed_wgsl), Ok(fold_wgsl)) => {
                self.gpu_dispatch_wgsl.insert(
                    SpanKey(args[0].value.span.offset, args[0].value.span.length),
                    seed_wgsl,
                );
                self.gpu_dispatch_wgsl
                    .insert(SpanKey(span.offset, span.length), fold_wgsl);
            }
            (Err(e), _) | (_, Err(e)) => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_KERNEL]: cannot lower `gpu.{spelling}` to a GPU \
                         shader — {}",
                        e.reason()
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        self.record_expr_type(span, &result);
        result
    }

    /// `gpu.variance(buf)` / `gpu.stddev(buf)` — the two-pass reductions
    /// (B-2026-08-19-13).
    ///
    /// Separate from [`Self::infer_gpu_reduce`] because the shape is genuinely
    /// different: the mean has to exist before a single deviation can be
    /// formed, so the device runs a whole sum reduction, reads the answer
    /// back, and dispatches again with the mean as a uniform. Everything
    /// before this was one converging fold.
    ///
    /// Two shaders, keyed like the Arg family's: the DEVIATION kernel on the
    /// buffer-argument span, the SUM kernel on the call span. The sum kernel
    /// does double duty — the whole first pass, and folding the second pass's
    /// partials — which is what makes the answer identical to summing the
    /// squared deviations by hand.
    ///
    /// POPULATION form (÷ n), matching `Stats.variance` and `Stats.stddev`, so
    /// the two answer the same number on the same buffer.
    fn infer_gpu_variance(
        &mut self,
        args: &[CallArg],
        span: &Span,
        _sqrt: bool,
        spelling: &str,
    ) -> Type {
        let f32_ty = Type::Float(FloatSize::F32);
        let result = Type::Named {
            name: "Option".to_string(),
            args: vec![f32_ty.clone()],
        };
        if args.len() != 1 {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_ARITY]: `gpu.{spelling}` takes exactly one buffer — \
                     `gpu.{spelling}(buffer)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return result;
        }

        let buf_ty = self.infer_expr(&args[0].value);
        let elem = match &buf_ty {
            Type::Named { name, args: ta } if name == "Vec" && ta.len() == 1 => ta[0].clone(),
            _ => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_BUFFER]: `gpu.{spelling}` takes a `Vec[f32]`, \
                         `Vec[i32]` or `Vec[u32]` (found `{}`)",
                        crate::typechecker::types::type_display(&buf_ty)
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return result;
            }
        };
        let elem_spelling = match &elem {
            Type::Float(FloatSize::F32) => Some("f32"),
            Type::Int(IntSize::I32) => Some("i32"),
            Type::UInt(UIntSize::U32) => Some("u32"),
            _ => None,
        };
        let Some(elem_spelling) = elem_spelling else {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.{spelling}` takes a `Vec[f32]`, \
                     `Vec[i32]` or `Vec[u32]` (found `Vec[{}]`)",
                    crate::typechecker::types::type_display(&elem)
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result;
        };
        let is_int = elem_spelling != "f32";

        // AN INTEGER VARIANCE RETURNS `Option[f64]`, NOT `Option[f32]`, and the
        // difference is not cosmetic: the integer path is EXACT (integer
        // shift, exact `u64` squares, one rounding at the end), so an f32
        // result would throw away precision the computation actually has.
        // `gpu.mean` over an integer buffer already promotes the same way.
        let result = if is_int {
            Type::Named {
                name: "Option".to_string(),
                args: vec![Type::Float(FloatSize::F64)],
            }
        } else {
            result
        };

        let emitted = if is_int {
            // Codegen cannot see the element type through a `Vec`'s opaque
            // data pointer, so the spelling is recorded on the same span the
            // reductions use — it selects the runtime entry point, which for
            // integers is the one that can trap.
            self.gpu_reduce_int_elems.insert(
                SpanKey(args[0].value.span.offset, args[0].value.span.length),
                elem_spelling.to_string(),
            );
            crate::gpu_wgsl::emit_int_deviation_kernel(elem_spelling)
                .map(|dev| (dev, crate::gpu_wgsl::emit_wide_fold_kernel()))
        } else {
            crate::gpu_wgsl::emit_deviation_kernel("f32").and_then(|dev| {
                crate::gpu_wgsl::emit_reduce_kernel(ReduceOp::Sum, "f32").map(|sum| (dev, sum))
            })
        };
        match emitted {
            Ok((dev_wgsl, fold_wgsl)) => {
                self.gpu_dispatch_wgsl.insert(
                    SpanKey(args[0].value.span.offset, args[0].value.span.length),
                    dev_wgsl,
                );
                self.gpu_dispatch_wgsl
                    .insert(SpanKey(span.offset, span.length), fold_wgsl);
            }
            Err(e) => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_KERNEL]: cannot lower `gpu.{spelling}` to a GPU \
                         shader — {}",
                        e.reason()
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        self.record_expr_type(span, &result);
        result
    }

    /// Type `gpu.prefix_sum(buffer)` — an inclusive prefix sum
    /// (B-2026-08-19-13).
    ///
    /// **`Vec[f32]`, not `Option[Vec[f32]]`.** Every fold in this family
    /// returns an `Option` because an empty buffer genuinely has no sum /
    /// extremum / mean to report. A prefix sum has no such hole: the prefix
    /// sums of nothing are nothing, so the empty buffer maps to the empty Vec
    /// and there is no case for `None` to carry.
    ///
    /// Two shaders, stashed the way `gpu.variance` stashes its pair: the
    /// phase-1 scan keyed on the ARGUMENT span, the phase-3 offset kernel on
    /// the CALL span. Phase 2 needs no shader of its own — it is the same two
    /// run again over the chunk totals.
    fn infer_gpu_prefix_sum(&mut self, args: &[CallArg], span: &Span) -> Type {
        let f32_ty = Type::Float(FloatSize::F32);
        let result = Type::Named {
            name: "Vec".to_string(),
            args: vec![f32_ty.clone()],
        };
        if args.len() != 1 {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_ARITY]: `gpu.prefix_sum` takes exactly one buffer — \
                     `gpu.prefix_sum(buffer)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return result;
        }

        let buf_ty = self.infer_expr(&args[0].value);
        let elem = match &buf_ty {
            Type::Named { name, args: ta } if name == "Vec" && ta.len() == 1 => ta[0].clone(),
            _ => Type::Error,
        };
        let elem_spelling = match &elem {
            Type::Float(FloatSize::F32) => Some("f32"),
            Type::Int(IntSize::I32) => Some("i32"),
            Type::UInt(UIntSize::U32) => Some("u32"),
            _ => None,
        };
        let Some(elem_spelling) = elem_spelling else {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.prefix_sum` takes a `Vec[f32]`, \
                     `Vec[i32]` or `Vec[u32]` (found `{}`)",
                    crate::typechecker::types::type_display(&buf_ty)
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result;
        };
        let is_int = elem_spelling != "f32";
        // The result is a `Vec` of the SAME element type — a prefix sum maps a
        // buffer to a buffer, so nothing promotes.
        let result = Type::Named {
            name: "Vec".to_string(),
            args: vec![elem.clone()],
        };
        if is_int {
            self.gpu_reduce_int_elems.insert(
                SpanKey(args[0].value.span.offset, args[0].value.span.length),
                elem_spelling.to_string(),
            );
        }

        let (scan, offset) = if is_int {
            (
                crate::gpu_wgsl::emit_int_scan_kernel(elem_spelling),
                crate::gpu_wgsl::emit_int_scan_offset_kernel(elem_spelling),
            )
        } else {
            (
                crate::gpu_wgsl::emit_scan_kernel("f32"),
                crate::gpu_wgsl::emit_scan_offset_kernel("f32"),
            )
        };
        match (scan, offset) {
            (Ok(scan_wgsl), Ok(offset_wgsl)) => {
                self.gpu_dispatch_wgsl.insert(
                    SpanKey(args[0].value.span.offset, args[0].value.span.length),
                    scan_wgsl,
                );
                self.gpu_dispatch_wgsl
                    .insert(SpanKey(span.offset, span.length), offset_wgsl);
            }
            (Err(e), _) | (_, Err(e)) => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_KERNEL]: cannot lower `gpu.prefix_sum` to a GPU \
                         shader — {}",
                        e.reason()
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        self.record_expr_type(span, &result);
        result
    }

    /// Type `gpu.matmul(a, b)` — a tiled `[m, k] x [k, n] -> [m, n]` matrix
    /// product (B-2026-08-19-13).
    ///
    /// **Takes TENSORS, not `Vec`s, and is the only op in this family that
    /// does.** Every reduction above contracts a flat buffer to a scalar, so
    /// `Vec[f32]` says everything about its input. A matmul's meaning depends
    /// on a shape, and `m * k` values can be read as `[1, mk]`, `[m, k]`, or
    /// any other factorisation — so the shape has to come from somewhere.
    /// Taking it as extra `i64` arguments would let a caller state a shape the
    /// data does not have, and the wrong `k` reads real values from the wrong
    /// places rather than failing. `Tensor[f32, [m, k]]` already carries the
    /// shape, checked, next to the data.
    ///
    /// Deferring the whole shape check to [`Self::infer_tensor_matmul`] is the
    /// other half of that: `gpu.matmul(a, b)` and `a.matmul(b)` accept exactly
    /// the same operands because the SAME function decides, so no program can
    /// typecheck on one surface and not the other.
    ///
    /// f32-only, unlike `Tensor.matmul`, which also accepts integer elements.
    /// An integer matmul accumulates a sum of PRODUCTS, needing both a checked
    /// multiply (WGSL has no widening multiply — the same wall `gpu.prod` and
    /// `gpu.dot` hit) and the overflow flag carried through every one of its
    /// `k` steps.
    fn infer_gpu_matmul(&mut self, args: &[CallArg], span: &Span) -> Type {
        if args.len() != 2 {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_ARITY]: `gpu.matmul` takes exactly two tensors — \
                     `gpu.matmul(a, b)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }

        let a_ty = self.infer_expr(&args[0].value);
        let a_core = match &a_ty {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            other => other,
        };
        let Type::Named { name, args: ta } = a_core else {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.matmul` takes two rank-2 \
                     `Tensor[f32, [?, ?]]` operands (found `{}` on the left)",
                    crate::typechecker::types::type_display(&a_ty)
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            self.infer_expr(&args[1].value);
            return Type::Error;
        };
        if name != "Tensor" || ta.len() != 2 {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.matmul` takes two rank-2 \
                     `Tensor[f32, [?, ?]]` operands (found `{}` on the left) — unlike the \
                     reductions it needs a SHAPE, which a `Vec` does not carry",
                    crate::typechecker::types::type_display(&a_ty)
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            self.infer_expr(&args[1].value);
            return Type::Error;
        }
        let [a_elem, Type::Shape(a_shape)] = &ta[..] else {
            self.type_error(
                "error[E_GPU_REDUCE_BUFFER]: `gpu.matmul` requires the left tensor's rank \
                 to be statically known"
                    .to_string(),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            self.infer_expr(&args[1].value);
            return Type::Error;
        };
        let elem_spelling = match a_elem {
            Type::Float(FloatSize::F32) => Some("f32"),
            Type::Int(IntSize::I32) => Some("i32"),
            Type::UInt(UIntSize::U32) => Some("u32"),
            _ => None,
        };
        let Some(elem_spelling) = elem_spelling else {
            self.type_error(
                format!(
                    "error[E_GPU_REDUCE_BUFFER]: `gpu.matmul` takes a rank-2 \
                     `Tensor[f32]`, `Tensor[i32]` or `Tensor[u32]` (found `Tensor[{}, …]`) — \
                     `a.matmul(b)` runs any numeric element type on the CPU",
                    crate::typechecker::types::type_display(a_elem)
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            self.infer_expr(&args[1].value);
            return Type::Error;
        };
        let is_int = elem_spelling != "f32";
        if is_int {
            // Codegen cannot see a tensor's element type through its data
            // pointer; the spelling selects the entry point that traps.
            self.gpu_reduce_int_elems
                .insert(SpanKey(span.offset, span.length), elem_spelling.to_string());
        }

        // Rank checked HERE rather than left to the delegate below, whose
        // message says "receiver" — accurate for `a.matmul(b)`, wrong for a
        // two-operand call where neither side is a receiver.
        if a_shape.len() != 2 {
            self.type_error(
                format!(
                    concat!(
                        "error[E_GPU_REDUCE_BUFFER]: `gpu.matmul` requires a rank-2 left ",
                        "operand, found rank {} — batched matmul is not in 0.8, on both surfaces"
                    ),
                    a_shape.len()
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            self.infer_expr(&args[1].value);
            return Type::Error;
        }

        // Element-type agreement, the right operand's rank, and the static
        // inner-dim check are `Tensor.matmul`'s, reused rather than restated:
        // the two surfaces must accept exactly the same operands, and a second
        // copy of those rules is a second place for them to drift. The
        // delegate reads its own `args[0]` as the RIGHT operand, which is this
        // call's `args[1]`.
        let a_shape = a_shape.clone();
        let a_elem = a_elem.clone();
        let result = self.infer_tensor_matmul(a_elem, &a_shape, &args[1..], span);
        if result == Type::Error {
            return result;
        }

        let emitted = if is_int {
            crate::gpu_wgsl::emit_int_matmul_kernel(elem_spelling)
        } else {
            crate::gpu_wgsl::emit_matmul_kernel("f32")
        };
        match emitted {
            Ok(wgsl) => {
                self.gpu_dispatch_wgsl
                    .insert(SpanKey(span.offset, span.length), wgsl);
            }
            Err(e) => {
                self.type_error(
                    format!(
                        "error[E_GPU_REDUCE_KERNEL]: cannot lower `gpu.matmul` to a GPU \
                         shader — {}",
                        e.reason()
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        self.record_expr_type(span, &result);
        result
    }

    fn infer_gpu_dispatch(&mut self, args: &[CallArg], span: &Span) -> Type {
        // The WGSL-native 4-byte scalar element types slice-0 supports, and
        // their shared Kāra/WGSL spelling. `None` for any other type.
        fn elem_spelling(t: &Type) -> Option<&'static str> {
            match t {
                Type::Float(FloatSize::F32) => Some("f32"),
                Type::Int(IntSize::I32) => Some("i32"),
                Type::UInt(UIntSize::U32) => Some("u32"),
                _ => None,
            }
        }
        // The single-segment scalar name of a kernel parameter's `TypeExpr`.
        fn typeexpr_scalar(ty: &TypeExpr) -> Option<&str> {
            match &ty.kind {
                TypeKind::Path(p) if p.generic_args.is_none() && p.segments.len() == 1 => {
                    Some(p.segments[0].as_str())
                }
                _ => None,
            }
        }
        let vec_of = |elem: Type| Type::Named {
            name: "Vec".to_string(),
            args: vec![elem],
        };

        if args.len() < 2 {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_ARITY]: `gpu.dispatch` takes a kernel and a buffer \
                     (and, for a struct buffer, scalar uniforms) — \
                     `gpu.dispatch(kernel, buffer, ...)` (found {} argument(s))",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return vec_of(Type::Float(FloatSize::F32));
        }

        // Buffer (arg 1): `Vec[f32|i32|u32]` (scalar element-wise map) OR — CG-4 —
        // `Vec[S]` over a POD `f32` struct `S` with a `layout` block (multi-buffer,
        // one coalesced GPU buffer per group). Infer it so its element type is
        // recorded for codegen's element-typed read + the result type.
        let buf_ty = self.infer_expr(&args[1].value);
        // A `Vec[struct]` element (`Type::Named`, non-scalar) routes to the CG-4
        // struct path; scalars are `Type::Float`/`Int`/`UInt`, never `Named`.
        if let Type::Named { name, args: ta } = &buf_ty {
            if name == "Vec" && ta.len() == 1 {
                if let Type::Named {
                    name: sname,
                    args: sa,
                } = &ta[0]
                {
                    if sa.is_empty() {
                        let struct_ty = ta[0].clone();
                        let sname = sname.clone();
                        return self.infer_gpu_dispatch_soa(args, span, &struct_ty, &sname);
                    }
                }
            }
        }
        // GPU-SLIP-4b-2b: a `GpuBuffer[S]` buffer arg is a RESIDENT dispatch —
        // device→device, borrowing the handle and returning a fresh `GpuBuffer[S]`
        // (no host round-trip). The kernel validation is the SoA path's; only the
        // buffer form + result type differ.
        if let Type::Named { name, args: ta } = &buf_ty {
            if name == "GpuBuffer" && ta.len() == 1 {
                if let Type::Named {
                    name: sname,
                    args: sa,
                } = &ta[0]
                {
                    if sa.is_empty() {
                        let struct_ty = ta[0].clone();
                        let sname = sname.clone();
                        return self.infer_gpu_dispatch_resident(args, span, &struct_ty, &sname);
                    }
                }
            }
        }
        // The scalar element-wise-map path takes no uniforms (GPU-LBM-2 is
        // struct-only) — extra arguments require a struct buffer.
        if args.len() != 2 {
            self.type_error(
                "error[E_GPU_DISPATCH_ARITY]: extra `gpu.dispatch` arguments (scalar uniforms) \
                 require a struct buffer with a `layout` block"
                    .to_string(),
                args[2].value.span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return vec_of(Type::Float(FloatSize::F32));
        }
        let elem = match &buf_ty {
            Type::Named { name, args: ta } if name == "Vec" && ta.len() == 1 => {
                elem_spelling(&ta[0]).map(|s| (s, ta[0].clone()))
            }
            _ => None,
        };
        let (elem_spell, elem_ty) = match elem {
            Some(e) => e,
            None => {
                if buf_ty != Type::Error {
                    self.type_error(
                        format!(
                            "error[E_GPU_DISPATCH_BUFFER]: `gpu.dispatch` buffer must be \
                             `Vec[f32]`, `Vec[i32]`, or `Vec[u32]`, found `{}`",
                            type_display(&buf_ty)
                        ),
                        args[1].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                // Element undetermined — default the result element to f32 so
                // downstream inference still has a concrete type.
                ("f32", Type::Float(FloatSize::F32))
            }
        };
        let result_vec = vec_of(elem_ty);

        // Kernel (arg 0): a bare identifier naming a `#[gpu] fn(T) -> T`.
        let ExprKind::Identifier(kernel_name) = &args[0].value.kind else {
            self.type_error(
                "error[E_GPU_DISPATCH_KERNEL]: the `gpu.dispatch` kernel must be a bare \
                 `#[gpu]` function name"
                    .to_string(),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        };

        // `self.program` is `&'a Program` (not borrowed from `&self`), so
        // copying the reference lets the kernel lookup + WGSL emit run without
        // conflicting with the `&mut self` diagnostic/table writes below.
        let program = self.program;
        let kernel = program.items.iter().find_map(|item| match item {
            Item::Function(f) if f.name == *kernel_name && f.is_gpu => Some(f),
            _ => None,
        });
        let Some(kernel) = kernel else {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_KERNEL]: no `#[gpu]` function named `{kernel_name}` \
                     is in scope for `gpu.dispatch`"
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        };

        // The kernel element must match the buffer element — the byte-oriented
        // dispatch reinterprets the buffer bytes as the shader's `array<T>`, so
        // an `i32` kernel over a `Vec[f32]` buffer would silently miscompute.
        if let Some(kernel_elem) = kernel.params.first().and_then(|p| typeexpr_scalar(&p.ty)) {
            if kernel_elem != elem_spell {
                self.type_error(
                    format!(
                        "error[E_GPU_DISPATCH_KERNEL]: kernel `{kernel_name}` maps `{kernel_elem}` \
                         but the buffer is `Vec[{elem_spell}]` — the element types must match"
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return result_vec;
            }
        }

        // Other `#[gpu]` functions are candidate helpers the kernel may call
        // (GPU-LBM-5); the emitter selects the reachable ones.
        let helpers: Vec<&Function> = program
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Function(f) if f.is_gpu && f.name != *kernel_name => Some(f),
                _ => None,
            })
            .collect();
        match crate::gpu_wgsl::emit_kernel(kernel, &helpers) {
            Ok(wgsl) => {
                self.gpu_dispatch_wgsl.insert(
                    SpanKey(args[0].value.span.offset, args[0].value.span.length),
                    wgsl,
                );
            }
            Err(e) => {
                self.type_error(
                    format!(
                        "error[E_GPU_DISPATCH_KERNEL]: cannot lower `{kernel_name}` to a GPU \
                         shader — {}",
                        e.reason()
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        self.record_expr_type(span, &result_vec);
        result_vec
    }

    /// CG-4 struct-buffer path for `gpu.dispatch(kernel, buffer)`: a `Vec[S]`
    /// over a POD all-`f32` struct `S` bound with a `layout` block dispatches as
    /// a multi-buffer kernel — one coalesced GPU buffer per layout group. The
    /// typechecker is **layout-blind**, so it only *validates* here; codegen
    /// (which owns the SoA layout via `active_soa_layout`) emits the per-group
    /// WGSL, so nothing is baked into `gpu_dispatch_wgsl`. Returns `Vec[S]`.
    fn infer_gpu_dispatch_soa(
        &mut self,
        args: &[CallArg],
        span: &Span,
        struct_ty: &Type,
        struct_name: &str,
    ) -> Type {
        // Single-segment type name of a `TypeExpr` (`Particle`, `f32`, …).
        fn te_name(ty: &TypeExpr) -> Option<&str> {
            match &ty.kind {
                TypeKind::Path(p) if p.generic_args.is_none() && p.segments.len() == 1 => {
                    Some(p.segments[0].as_str())
                }
                _ => None,
            }
        }
        // The element type name of a `Vec[S]` — a stencil kernel's whole-buffer
        // parameter (GPU-LBM-6). `None` for any non-`Vec` / non-plain-element type.
        fn te_vec_elem(ty: &TypeExpr) -> Option<&str> {
            let TypeKind::Path(p) = &ty.kind else {
                return None;
            };
            if p.segments.len() != 1 || p.segments[0] != "Vec" {
                return None;
            }
            match p.generic_args.as_deref() {
                Some([GenericArg::Type(elem)]) => te_name(elem),
                _ => None,
            }
        }
        let result_vec = Type::Named {
            name: "Vec".to_string(),
            args: vec![struct_ty.clone()],
        };
        let program = self.program;

        // The element must be a real struct whose fields are all `f32` (the
        // decided GPU precision; one WGSL `array<f32>` binding per group).
        let sdef = program.items.iter().find_map(|it| match it {
            Item::StructDef(s) if s.name == *struct_name => Some(s),
            _ => None,
        });
        let Some(sdef) = sdef else {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_BUFFER]: `gpu.dispatch` buffer element `{struct_name}` \
                     is not a struct"
                ),
                args[1].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        };
        if !sdef.fields.iter().all(|f| te_name(&f.ty) == Some("f32")) {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_BUFFER]: a struct `gpu.dispatch` buffer requires every \
                     field of `{struct_name}` to be `f32` (the decided GPU precision)"
                ),
                args[1].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        }

        // The buffer must be a bare binding with a matching `layout` block — the
        // SoA group structure is what maps to per-field GPU buffers. Name-match
        // on `program.items`; codegen resolves the physical layout by the same
        // name (`active_soa_layout`).
        let ExprKind::Identifier(buf_name) = &args[1].value.kind else {
            self.type_error(
                "error[E_GPU_DISPATCH_BUFFER]: a struct `gpu.dispatch` buffer must be a bare \
                 binding carrying a `layout` block"
                    .to_string(),
                args[1].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        };
        if !program
            .items
            .iter()
            .any(|it| matches!(it, Item::LayoutDef(l) if l.name == *buf_name))
        {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_BUFFER]: `gpu.dispatch` on a struct buffer requires a \
                     `layout` block for `{buf_name}` (each field group becomes a GPU buffer)"
                ),
                args[1].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        }

        // Kernel: a bare `#[gpu] fn(S) -> S` over the same struct.
        let ExprKind::Identifier(kernel_name) = &args[0].value.kind else {
            self.type_error(
                "error[E_GPU_DISPATCH_KERNEL]: the `gpu.dispatch` kernel must be a bare `#[gpu]` \
                 function name"
                    .to_string(),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        };
        let kernel = program.items.iter().find_map(|it| match it {
            Item::Function(f) if f.name == *kernel_name && f.is_gpu => Some(f),
            _ => None,
        });
        let Some(kernel) = kernel else {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_KERNEL]: no `#[gpu]` function named `{kernel_name}` is \
                     in scope for `gpu.dispatch`"
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        };
        // Two kernel shapes over a struct buffer:
        //  • element-wise — `fn k(x: S, ...uniforms) -> S`: first param is the
        //    element `S`; uniforms follow (GPU-LBM-2).
        //  • stencil (GPU-LBM-6) — `fn k(buf: Vec[S], i: <int>, ...uniforms) -> S`:
        //    first param is the whole buffer, second an integer index the thread
        //    fills; the body reads neighbours `buf[j].field`. Uniforms follow.
        let first_is_elem = kernel.params.first().and_then(|p| te_name(&p.ty)) == Some(struct_name);
        let is_stencil = !first_is_elem
            && kernel.params.first().and_then(|p| te_vec_elem(&p.ty)) == Some(struct_name);
        let uniform_start = if is_stencil { 2 } else { 1 };
        let n_uniform_params = kernel.params.len().saturating_sub(uniform_start);
        // A stencil's index parameter must be an integer.
        let index_ok = !is_stencil
            || matches!(
                kernel.params.get(1).and_then(|p| te_name(&p.ty)),
                Some("i64" | "i32" | "u64" | "u32" | "usize" | "isize")
            );
        let shape_ok = first_is_elem || is_stencil;
        let uniforms_ok = kernel
            .params
            .get(uniform_start..)
            .unwrap_or(&[])
            .iter()
            .all(|p| te_name(&p.ty) == Some("f32"));
        let ret_ok = kernel.return_type.as_ref().and_then(te_name) == Some(struct_name);
        if !shape_ok || !index_ok || !uniforms_ok || !ret_ok {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_KERNEL]: kernel `{kernel_name}` must be either \
                     `{struct_name} -> {struct_name}` (element-wise) or \
                     `Vec[{struct_name}], <int index> -> {struct_name}` (stencil), with any extra \
                     params `f32` uniforms"
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return result_vec;
        }
        // The dispatch's extra args (beyond kernel + buffer) are the uniform
        // values — count must match the kernel's uniform params, each `f32`.
        let n_uniform_args = args.len() - 2;
        if n_uniform_args != n_uniform_params {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_ARITY]: kernel `{kernel_name}` takes \
                     {n_uniform_params} uniform(s) but {n_uniform_args} were passed"
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return result_vec;
        }
        for ua in &args[2..] {
            let ut = self.infer_expr(&ua.value);
            // Any float is accepted — a bare literal (`10.0`) defaults to `f64`;
            // codegen narrows it to `f32` for the uniform buffer.
            if !matches!(ut, Type::Float(_)) && ut != Type::Error {
                self.type_error(
                    "error[E_GPU_DISPATCH_UNIFORM]: `gpu.dispatch` uniform arguments must be a \
                     float (`f32`/`f64`)"
                        .to_string(),
                    ua.value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }

        // No WGSL bake: the typechecker is layout-blind. Codegen emits the
        // per-group multi-buffer shader via `active_soa_layout` +
        // `gpu_wgsl::emit_kernel_soa`.
        self.record_expr_type(span, &result_vec);
        result_vec
    }

    /// GPU-SLIP-4b-2b: `gpu.dispatch(kernel, buf: GpuBuffer[S], uniforms…)` — a
    /// RESIDENT dispatch. The buffer stays on the device; the kernel runs
    /// device→device and returns a fresh `GpuBuffer[S]` (no host round-trip). Same
    /// kernel validation as the SoA round-trip path; only the buffer form + result
    /// type differ. The buffer is BORROWED (owner-decided), so it can feed the
    /// next dispatch or be downloaded. Codegen emits `karac_runtime_gpu_dispatch_resident`.
    fn infer_gpu_dispatch_resident(
        &mut self,
        args: &[CallArg],
        span: &Span,
        struct_ty: &Type,
        struct_name: &str,
    ) -> Type {
        fn te_name(ty: &TypeExpr) -> Option<&str> {
            match &ty.kind {
                TypeKind::Path(p) if p.generic_args.is_none() && p.segments.len() == 1 => {
                    Some(p.segments[0].as_str())
                }
                _ => None,
            }
        }
        fn te_vec_elem(ty: &TypeExpr) -> Option<&str> {
            let TypeKind::Path(p) = &ty.kind else {
                return None;
            };
            if p.segments.len() != 1 || p.segments[0] != "Vec" {
                return None;
            }
            match p.generic_args.as_deref() {
                Some([GenericArg::Type(elem)]) => te_name(elem),
                _ => None,
            }
        }
        let gpu_buffer = Type::Named {
            name: "GpuBuffer".to_string(),
            args: vec![struct_ty.clone()],
        };
        let program = self.program;
        let ExprKind::Identifier(kernel_name) = &args[0].value.kind else {
            self.type_error(
                "error[E_GPU_DISPATCH_KERNEL]: the `gpu.dispatch` kernel must be a bare `#[gpu]` \
                 function name"
                    .to_string(),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_buffer;
        };
        let kernel = program.items.iter().find_map(|it| match it {
            Item::Function(f) if f.name == *kernel_name && f.is_gpu => Some(f),
            _ => None,
        });
        let Some(kernel) = kernel else {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_KERNEL]: no `#[gpu]` function named `{kernel_name}` is \
                     in scope for `gpu.dispatch`"
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_buffer;
        };
        let first_is_elem = kernel.params.first().and_then(|p| te_name(&p.ty)) == Some(struct_name);
        let is_stencil = !first_is_elem
            && kernel.params.first().and_then(|p| te_vec_elem(&p.ty)) == Some(struct_name);
        let uniform_start = if is_stencil { 2 } else { 1 };
        let n_uniform_params = kernel.params.len().saturating_sub(uniform_start);
        let index_ok = !is_stencil
            || matches!(
                kernel.params.get(1).and_then(|p| te_name(&p.ty)),
                Some("i64" | "i32" | "u64" | "u32" | "usize" | "isize")
            );
        let shape_ok = first_is_elem || is_stencil;
        let uniforms_ok = kernel
            .params
            .get(uniform_start..)
            .unwrap_or(&[])
            .iter()
            .all(|p| te_name(&p.ty) == Some("f32"));
        let ret_ok = kernel.return_type.as_ref().and_then(te_name) == Some(struct_name);
        if !shape_ok || !index_ok || !uniforms_ok || !ret_ok {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_KERNEL]: kernel `{kernel_name}` must be `fn(S[, i]) -> S` \
                     over `{struct_name}` with `f32` uniforms for a resident `gpu.dispatch`"
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return gpu_buffer;
        }
        if args.len().saturating_sub(2) != n_uniform_params {
            self.type_error(
                format!(
                    "error[E_GPU_DISPATCH_ARITY]: kernel `{kernel_name}` takes {n_uniform_params} \
                     uniform(s) but got {}",
                    args.len().saturating_sub(2)
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            return gpu_buffer;
        }
        for ua in args.iter().skip(2) {
            let ut = self.infer_expr(&ua.value);
            if !matches!(ut, Type::Float(_)) {
                self.type_error(
                    "error[E_GPU_DISPATCH_UNIFORM]: `gpu.dispatch` uniform arguments must be `f32`"
                        .to_string(),
                    ua.value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        self.record_expr_type(span, &gpu_buffer);
        gpu_buffer
    }

    // ── Field Access ────────────────────────────────────────────
}

/// The result type of a `gpu.<op>` whole-buffer reduction over `elem`.
///
/// The ONE place that decides which reductions are fallible, so the
/// typechecker, the interpreter and codegen cannot disagree about whether a
/// given spelling produces an `Option`.
///
/// `sum`/`prod` always have an answer — the empty buffer is the identity, `0`
/// and `1` respectively — so they return `elem` bare. `min`/`max` do not: the
/// minimum of an empty set is not a number, and inventing one (`+inf`, or the
/// padding identity that happens to be sitting in the shader's scratch) would
/// be a plausible wrong answer of exactly the kind this family must not
/// produce. They return `Option[elem]`, matching `Stats.min` and `Vec.min`,
/// which already answer `None` there.
pub(crate) fn gpu_reduce_result_ty(op: ReduceOp, elem: Type) -> Type {
    // NOTE: fallibility is a property of the OP, not the element type. An
    // integer `min` is `Option[i32]` for the same reason a float one is
    // `Option[f32]` — an empty buffer has no minimum whatever it holds.
    //
    // `mean` is the one op whose PAYLOAD type is not the element type. An
    // integer mean PROMOTES, matching `Stats.mean` (`[1, 2]` averages to 1.5,
    // not 1), and it promotes to `f64` rather than `f32` because the integer
    // sum it divides is exact and `f64` is wide enough to keep it that way —
    // returning `f32` would throw away precision the computation actually has.
    // A float buffer keeps its own width: an `f32` tree cannot justify an
    // `f64` answer.
    if matches!(op, ReduceOp::Mean) {
        let payload = match elem {
            Type::Float(_) => elem,
            _ => Type::Float(FloatSize::F64),
        };
        return Type::Named {
            name: "Option".to_string(),
            args: vec![payload],
        };
    }
    match op {
        ReduceOp::Min | ReduceOp::Max | ReduceOp::Mean => Type::Named {
            name: "Option".to_string(),
            args: vec![elem],
        },
        _ => elem,
    }
}

/// The reduction whose SHADER implements `op`.
///
/// Usually `op` itself. The exception is `Mean`, which has no tree-shaped
/// shader of its own and never will: a shader cannot know it is running the
/// last level of the fold, so dividing inside it would divide once per level.
/// `Mean` runs the `Sum` kernel unchanged and the host divides once, after the
/// fold converges — so the surface op and the shader op come apart here for
/// the first time, and this is the one place that knows it.
fn gpu_reduce_shader_op(op: ReduceOp) -> ReduceOp {
    match op {
        ReduceOp::Mean => ReduceOp::Sum,
        other => other,
    }
}

impl<'a> super::TypeChecker<'a> {
    /// A type `extend` takes as a source of elements (and `Option`, which is
    /// not one element of a plain list either).
    fn is_sequence_type(t: &Type) -> bool {
        match t {
            Type::Ref(inner) | Type::MutRef(inner) => Self::is_sequence_type(inner),
            Type::Array { .. } | Type::Slice { .. } => true,
            Type::Named { name, .. } => {
                matches!(
                    name.as_str(),
                    "Vec" | "VecDeque" | "Set" | "SortedSet" | "Map" | "SortedMap" | "Option"
                ) || name.contains("Iter")
                    || name.contains("Range")
            }
            _ => false,
        }
    }

    /// There is no `Vec.append` (Gowtham, 2026-10-14, B-2026-10-13-24):
    /// `a.extend(b)` moves every element of an owned `b`, and a borrowed `b`
    /// is emptied with `a.extend(mem.take(mut b))`. Reported by the strict
    /// commands, with the rewrite when the argument is a plain place.
    fn reject_core_vec_append(
        &mut self,
        object: &Expr,
        args: &[CallArg],
        close: &Span,
        elem: &Type,
    ) {
        let [arg] = args else {
            return;
        };
        let try_ = if self.core_try_companion { "try_" } else { "" };
        let recv_end = object.span.offset + object.span.length;
        // Python's `list.append(x)` adds ONE element: that is `push`, not
        // `extend` (B-2026-11-20-72). Told apart by the argument's own type
        // where it is a literal or a local of the element's type.
        let one_element = !arg.mut_marker
            && arg.label.is_none()
            && match &arg.value.kind {
                ExprKind::Integer(..)
                | ExprKind::Float(..)
                | ExprKind::CharLit(_)
                | ExprKind::ByteLit(_)
                | ExprKind::Bool(_)
                | ExprKind::StringLit(_)
                | ExprKind::InterpolatedStringLit(_) => !Self::is_sequence_type(elem),
                ExprKind::Identifier(name) => self.local_scope.lookup(name).is_some_and(|t| {
                    let t = super::inference::resolve_type_vars(
                        t,
                        &self.env.substitutions,
                        &HashMap::new(),
                        &self.env.const_substitutions,
                        &HashMap::new(),
                    );
                    let t = match &t {
                        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                        t => t,
                    };
                    // An unsettled literal (`let x = 7`) is not yet `elem`, so
                    // the test is that the local is no iterable `extend` takes.
                    !Self::is_sequence_type(elem)
                        && !Self::is_sequence_type(t)
                        && !matches!(t, Type::Error)
                }),
                _ => false,
            };
        if one_element && !self.core_try_companion && arg.value.span.offset > recv_end {
            self.type_error_with_fix_it(
                "there is no `Vec.append`: one element is added with `v.push(x)` (Python's \
                 `list.append`), and another list's elements with `v.extend(b)` \
                 (docs/library/collections.md)"
                    .to_string(),
                arg.value.span,
                TypeErrorKind::NoMethodFound,
                super::FixIt {
                    span: Span {
                        offset: recv_end,
                        length: arg.value.span.offset - recv_end,
                        line: object.span.line,
                        column: object.span.column + object.span.length,
                    },
                    replacement: ".push(".to_string(),
                },
            );
            self.append_is_push
                .insert(SpanKey::from_span(&arg.value.span));
            return;
        }
        let (spelling, rest) = if arg.mut_marker {
            (
                "mem.take(mut b)",
                ", which moves every element of `b` and leaves it empty",
            )
        } else {
            ("b", ", which moves every element of `b`")
        };
        let message = format!(
            "there is no `Vec.{try_}append`: write `a.{try_}extend({spelling})`{rest} \
             (docs/library/collections.md, `extend`)"
        );
        let end = close.offset + close.length;
        // An owned source of any shape keeps its text: only `.append(` is
        // rewritten, up to the argument.
        if !arg.mut_marker && arg.label.is_none() && arg.value.span.offset > recv_end {
            self.type_error_with_fix_it(
                message,
                arg.value.span,
                TypeErrorKind::NoMethodFound,
                super::FixIt {
                    span: Span {
                        offset: recv_end,
                        length: arg.value.span.offset - recv_end,
                        line: object.span.line,
                        column: object.span.column + object.span.length,
                    },
                    replacement: format!(".{try_}extend("),
                },
            );
            return;
        }
        let place = append_place_text(&arg.value).filter(|_| arg.label.is_none() && end > recv_end);
        match place {
            Some(t) => {
                let replacement = if arg.mut_marker {
                    format!(".{try_}extend(mem.take(mut {t}))")
                } else {
                    format!(".{try_}extend({t})")
                };
                self.type_error_with_fix_it(
                    message,
                    arg.value.span,
                    TypeErrorKind::NoMethodFound,
                    super::FixIt {
                        span: Span {
                            offset: recv_end,
                            length: end - recv_end,
                            line: object.span.line,
                            column: object.span.column + object.span.length,
                        },
                        replacement,
                    },
                );
            }
            None => self.type_error(message, arg.value.span, TypeErrorKind::NoMethodFound),
        }
    }
}

/// A place written as a binding, `self`, or a field chain off one.
fn append_place_text(e: &Expr) -> Option<String> {
    Some(match &e.kind {
        ExprKind::Identifier(n) => n.clone(),
        ExprKind::SelfValue => "self".to_string(),
        ExprKind::FieldAccess { object, field } => {
            format!("{}.{field}", append_place_text(object)?)
        }
        ExprKind::TupleIndex { object, index } => format!("{}.{index}", append_place_text(object)?),
        _ => return None,
    })
}

/// A type-parameter receiver of a trait method: its name, as projections in
/// the signature spell it (`I` in `I.Item`), the bound trait the method comes
/// from, and the associated types its bounds fix.
#[derive(Clone, Copy)]
pub(super) struct BoundReceiver<'a> {
    pub(super) key: &'a str,
    pub(super) trait_name: &'a str,
    pub(super) bindings: &'a [(String, Type)],
}

/// The type parameters `ty` names, outermost first.
pub(super) fn collect_type_param_names(ty: &Type, out: &mut Vec<String>) {
    if let Type::TypeParam(n) = ty {
        if !out.contains(n) {
            out.push(n.clone());
        }
        return;
    }
    // Every shape a receiver's type can hold one in: a tuple element of a
    // `Vec[(K, K)]` is the caller's `K` too (B-2026-11-07-8).
    match ty {
        Type::Named { args, .. } => args.iter().for_each(|a| collect_type_param_names(a, out)),
        Type::Ref(i) | Type::MutRef(i) => collect_type_param_names(i, out),
        Type::Tuple(ts) => ts.iter().for_each(|a| collect_type_param_names(a, out)),
        Type::Array { element, .. } | Type::Slice { element, .. } => {
            collect_type_param_names(element, out)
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
            params.iter().for_each(|a| collect_type_param_names(a, out));
            collect_type_param_names(return_type, out);
        }
        Type::Dyn { args, assoc, .. } => {
            args.iter().for_each(|a| collect_type_param_names(a, out));
            assoc
                .iter()
                .for_each(|(_, a)| collect_type_param_names(a, out));
        }
        _ => {}
    }
}

/// The Kāra spelling of a Rust `str` / `String` method that Kāra does not
/// have under that name (B-2026-11-01-9), as the rest of the sentence after
/// "no method 'X' on type 'String': ".
fn rust_string_method_twin(method: &str) -> Option<&'static str> {
    Some(match method {
        "trim_start_matches" => {
            "Kāra strips a prefix with `strip_prefix(p)`, which removes one \
             occurrence and returns `Option[Str]`, `None` when the text does not \
             start with `p`; repeat it in a loop to strip every one"
        }
        "trim_end_matches" => {
            "Kāra strips a suffix with `strip_suffix(p)`, which removes one \
             occurrence and returns `Option[Str]`, `None` when the text does not \
             end with `p`; repeat it in a loop to strip every one"
        }
        "trim_matches" => {
            "Kāra strips each end with `strip_prefix(p)` and `strip_suffix(p)`, \
             and whitespace with `trim()`"
        }
        // Rust's `addr.rsplit(':').next()`, the text after the last
        // separator; edit distance offered `split`, which starts from the
        // other end (B-2026-11-13-71).
        "rsplit" | "rsplitn" => {
            "Kāra splits at the last separator with `rsplit_once(sep)`, which \
             returns the text before and after it as `Option[(Str, Str)]`, and \
             the last piece of a split is `split(sep).last()`"
        }
        "to_owned" => "an owned copy of the text is `to_string()`",
        // Rust's `String::from_utf8_lossy(&b).into_owned()` turns a `Cow`
        // into a `String`; Kāra's returns the `String` (B-2026-11-11-24).
        "into_owned" => {
            "the text is already owned (`String.from_utf8_lossy` returns a \
             `String`, not Rust's `Cow`), and an owned copy is `to_string()`"
        }
        // Kata 2165: Rust edits a `String` by byte position; Kāra's text has
        // no such edit, and a `Vec[char]` has both.
        "remove" | "insert" => {
            "a `String` is not edited by position; collect its characters into a \
             `Vec[char]` (`s.chars().collect()`), whose `remove(i)` and \
             `insert(i, c)` do, and `collect` them back into a `String`"
        }
        // B-2026-11-11-71.
        "into_bytes" => {
            "a string's UTF-8 bytes are `.bytes()`, a `Slice[u8]`, and an owned \
             `Vec[u8]` of them is `.bytes().to_vec()`"
        }
        _ => return None,
    })
}

impl super::TypeChecker<'_> {
    /// Rust's one-argument `m.range(a..b)` / `m.range(a..=b)` where Kāra's
    /// `range` takes two: the parser's edit to `range(a, b)` or
    /// `range_inclusive(a, b)` (kata 2008), with the advice that names it.
    /// A range open at an end (`..=q`, `a..`, `..`) gets advice: the bound
    /// to supply, and the one-entry lookup Rust's open range is most often
    /// standing in for (kata 2070's `range(..=q).next_back()`). Its edit
    /// names the missing bound when `elem`, the element (or key) type, is
    /// an integer: `T.MIN` for an open start and `T.MAX` for an open end,
    /// the same range (kata 1099); `range(..)` is `iter()` whatever the
    /// type. Any other element type has no smallest value to write, and
    /// the error keeps its advice alone.
    pub(super) fn range_arg_fix(
        &self,
        receiver: &str,
        name: &str,
        args: &[CallArg],
        wanted: usize,
        span: &Span,
        elem: Option<&Type>,
    ) -> Option<(String, Option<super::FixIt>)> {
        if !matches!(receiver, "SortedMap" | "SortedSet")
            || name != "range"
            || args.len() != 1
            || wanted != 2
        {
            return None;
        }
        let Some(edit) = self.program.range_arg_edits.get(&args[0].value.span.offset) else {
            return Self::open_range_advice(receiver, &args[0].value).map(|a| (a, None));
        };
        let (min, max) = (crate::ast::OPEN_RANGE_MIN, crate::ast::OPEN_RANGE_MAX);
        if edit.replacement == "iter()"
            || edit.replacement.contains(min)
            || edit.replacement.contains(max)
        {
            let mut advice = Self::open_range_advice(receiver, &args[0].value)?;
            let mut replacement = edit.replacement.clone();
            // `range(a..)` over any other type is `range_from(a)`
            // (B-2026-11-27-95).
            let from = replacement
                .strip_prefix("range_inclusive(")
                .and_then(|r| r.strip_suffix(&format!(", {max})")))
                .filter(|a| !a.contains(min) && !a.contains(max))
                .filter(|_| !elem.is_some_and(|t| matches!(t, Type::Int(_) | Type::UInt(_))))
                .map(str::to_string);
            if let Some(a) = from {
                replacement = format!("range_from({a})");
                advice = format!(
                    "{advice}; `{replacement}` is every {} from `{a}` on",
                    if receiver == "SortedMap" {
                        "entry"
                    } else {
                        "element"
                    }
                );
            } else if replacement != "iter()" {
                let Some(ty) = elem.filter(|t| matches!(t, Type::Int(_) | Type::UInt(_))) else {
                    return Some((advice, None));
                };
                let ty = super::types::type_display(ty);
                replacement = replacement
                    .replace(min, &format!("{ty}.MIN"))
                    .replace(max, &format!("{ty}.MAX"));
                advice = format!("{advice}; over `{ty}`, `{replacement}` is the same range");
            }
            let fix = super::FixIt {
                span: Span {
                    offset: edit.offset,
                    length: edit.length,
                    ..*span
                },
                replacement,
            };
            return Some((advice, Some(fix)));
        }
        let advice = format!(
            "Rust's one range argument is two here, `{}` (`range` is half-open, \
             `range_inclusive` closed; docs/library/collections.md)",
            edit.replacement
        );
        let fix = super::FixIt {
            span: Span {
                offset: edit.offset,
                length: edit.length,
                ..*span
            },
            replacement: edit.replacement.clone(),
        };
        Some((advice, Some(fix)))
    }

    /// The advice for Rust's `range(..=q)`, `range(a..)` or `range(..)` on a
    /// sorted collection, or `None` when `arg` is not a range open at an end.
    fn open_range_advice(receiver: &str, arg: &Expr) -> Option<String> {
        let ExprKind::Range {
            start,
            end,
            inclusive,
        } = &arg.kind
        else {
            return None;
        };
        let map = receiver == "SortedMap";
        let item = if map { "key" } else { "element" };
        let mut advice = match (start.is_some(), end.is_some()) {
            (true, true) => return None,
            (false, false) => {
                return Some(format!(
                    "Rust's `range(..)` is the whole {receiver} in order, `iter()` \
                     (docs/library/collections.md)"
                ));
            }
            (false, true) => format!(
                "Kāra's `range` and `range_inclusive` take both ends and Rust's \
                 range has no start, so name the smallest {item} wanted: \
                 `{}(from, to)`",
                if *inclusive {
                    "range_inclusive"
                } else {
                    "range"
                }
            ),
            (true, false) => format!(
                "Kāra's `range` and `range_inclusive` take both ends and Rust's \
                 range has no end, so name the largest {item} wanted: \
                 `range_inclusive(from, to)`"
            ),
        };
        if map {
            match (start.is_some(), *inclusive) {
                (false, true) => advice.push_str(
                    "; the entry with the largest key at most `to`, Rust's \
                     `range(..=to).next_back()`, is `floor(to)`",
                ),
                (true, _) => advice.push_str(
                    "; the entry with the smallest key at least `from`, Rust's \
                     `range(from..).next()`, is `ceiling(from)`",
                ),
                _ => {}
            }
        }
        advice.push_str(" (docs/library/collections.md)");
        Some(advice)
    }

    /// `v.drain(a..)`, `v.drain(..b)`, `v.drain(a..=b)` or `v.drain(..)` on a
    /// `Vec`: Rust's spellings of a range `Vec.drain` takes as `start..end`
    /// (docs/library/collections.md). Refused with the `start..end` that
    /// means the same as a machine-applicable fix (B-2026-11-04-77). `None`
    /// for anything else, which checks as usual.
    fn drain_range_spelling(&mut self, object: &Expr, arg: &Expr) -> Option<Type> {
        let ExprKind::Range {
            start,
            end,
            inclusive,
        } = &arg.kind
        else {
            return None;
        };
        if start.is_some() && end.is_some() && !*inclusive {
            return None;
        }
        let mut base = self.infer_expr(object);
        while let Type::Ref(inner) | Type::MutRef(inner) = base {
            base = *inner;
        }
        if !matches!(&base, Type::Named { name, .. } if name == "Vec") {
            return None;
        }
        let render = |e: &Expr| {
            let t = crate::formatter::render_expr(e);
            match e.kind {
                ExprKind::Identifier(_)
                | ExprKind::Integer(..)
                | ExprKind::MethodCall { .. }
                | ExprKind::Call { .. }
                | ExprKind::Index { .. }
                | ExprKind::FieldAccess { .. } => t,
                _ => format!("({t})"),
            }
        };
        let lo = start
            .as_deref()
            .map(crate::formatter::render_expr)
            .unwrap_or_else(|| "0".to_string());
        let hi = match end.as_deref() {
            Some(Expr {
                kind: ExprKind::Integer(n, None),
                ..
            }) if *inclusive => (n + 1).to_string(),
            // `i..=i + 1` folds its literal: `i..i + 2`.
            Some(Expr {
                kind:
                    ExprKind::Binary {
                        op: BinOp::Add,
                        left,
                        right,
                    },
                ..
            }) if *inclusive && matches!(right.kind, ExprKind::Integer(_, None)) => {
                let ExprKind::Integer(n, None) = &right.kind else {
                    unreachable!()
                };
                format!("{} + {}", crate::formatter::render_expr(left), n + 1)
            }
            Some(
                e @ Expr {
                    kind:
                        ExprKind::Binary {
                            op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod,
                            ..
                        },
                    ..
                },
            ) if *inclusive => format!("{} + 1", crate::formatter::render_expr(e)),
            Some(e) if *inclusive => format!("{} + 1", render(e)),
            Some(e) => crate::formatter::render_expr(e),
            None => format!("{}.len()", render(object)),
        };
        let fixed = format!("{lo}..{hi}");
        self.error_fix_diffs.insert(
            SpanKey::from_span(&arg.span),
            vec![crate::resolver::TextEdit {
                offset: arg.span.offset,
                length: arg.span.length,
                replacement: fixed.clone(),
            }],
        );
        self.type_error(
            format!(
                "`Vec.drain` takes a `start..end` range (the end excluded): write \
                 `drain({fixed})`"
            ),
            arg.span,
            TypeErrorKind::TypeMismatch,
        );
        Some(Type::Error)
    }
}

impl<'a> super::TypeChecker<'a> {
    /// `s.find(|c| c != 'a')`: Rust's `str::find` with a closure. A
    /// `String`'s `find` takes a `Str` pattern only; the first char that
    /// passes a test is `char_indices().find(..)`, and its byte offset the
    /// `.map(|(i, _)| i)` of that, which is what the fix writes (kata 2734,
    /// B-2026-11-20-140). `contains`, `starts_with` and `ends_with` with a
    /// closure are the same shape, and each has an exact rewrite over the
    /// chars: `chars().any(..)`, `chars().next().is_some_and(..)` and
    /// `chars().last().is_some_and(..)` (kata 1805, B-2026-11-27-70). `None` when
    /// the call is not that shape.
    fn find_with_closure(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        args_close_span: &Span,
    ) -> Option<Type> {
        if !matches!(
            method,
            "find" | "index_of" | "contains" | "starts_with" | "ends_with"
        ) || args.len() != 1
        {
            return None;
        }
        let arg = &args[0].value;
        let ExprKind::Closure { params, body, .. } = &arg.kind else {
            return None;
        };
        let [param] = params.as_slice() else {
            return None;
        };
        let PatternKind::Binding(name) = &param.pattern.kind else {
            return None;
        };
        // `|c: char|`, as Rust writes it, names the type the pair pattern
        // the fix writes binds anyway, so the rewrite drops it; any other
        // annotation is not this shape (B-2026-11-24-42).
        let names_char = |t: &TypeExpr| {
            matches!(&t.kind, TypeKind::Path(p)
                if p.generic_args.is_none() && matches!(p.segments.as_slice(), [n] if n == "char"))
        };
        if param.ty.as_ref().is_some_and(|t| !names_char(t)) || param.is_own {
            return None;
        }
        let end = args_close_span.offset + args_close_span.length;
        if end <= object.span.offset {
            return None;
        }
        let receiver = crate::formatter::render_expr(object);
        let receiver = match &object.kind {
            ExprKind::Identifier(_)
            | ExprKind::MethodCall { .. }
            | ExprKind::Call { .. }
            | ExprKind::Index { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::StringLit(_) => receiver,
            _ => format!("({receiver})"),
        };
        let body = crate::formatter::render_expr(body);
        let (fixed, why, ty) = match method {
            "find" | "index_of" => (
                format!("{receiver}.char_indices().find(|(_, {name})| {body}).map(|(i, _)| i)"),
                "the first char that passes a test is `char_indices().find(..)`",
                Type::Named {
                    name: "Option".to_string(),
                    args: vec![Type::Int(IntSize::I64)],
                },
            ),
            "contains" => (
                format!("{receiver}.chars().any(|{name}| {body})"),
                "whether any char passes a test is `chars().any(..)`",
                Type::Bool,
            ),
            "starts_with" => (
                format!("{receiver}.chars().next().is_some_and(|{name}| {body})"),
                "whether the first char passes a test is `chars().next().is_some_and(..)`",
                Type::Bool,
            ),
            _ => (
                format!("{receiver}.chars().last().is_some_and(|{name}| {body})"),
                "whether the last char passes a test is `chars().last().is_some_and(..)`",
                Type::Bool,
            ),
        };
        self.error_fix_diffs.insert(
            SpanKey::from_span(&arg.span),
            vec![crate::resolver::TextEdit {
                offset: object.span.offset,
                length: end - object.span.offset,
                replacement: fixed.clone(),
            }],
        );
        self.type_error(
            format!(
                "a `String`'s `{method}` takes a `Str` pattern, not a closure; {why}: \
                 write `{fixed}` (docs/library/strings.md)"
            ),
            arg.span,
            TypeErrorKind::TypeMismatch,
        );
        Some(ty)
    }
}
