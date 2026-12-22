//! Type environment: registered structs, enums, functions, constants,
//! type aliases, traits, marker traits, trait aliases, distinct types,
//! opaque foreign types, impl blocks, and associated-type bindings.
//!
//! `TypeEnv` is the long-lived index that the `TypeChecker` populates
//! during `build_type_env` and consults throughout inference. The
//! methods here are pure index operations (lookups, dispatch, bound
//! discharge, supertrait closure walk); fresh-var minting and the
//! type-var substitution maps live here too so trait-dispatch can
//! discharge bounds against the same metavar substrate as call-site
//! inference.

use crate::ast::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{HashMap, HashSet};

use super::types::{
    impl_args_match, impl_table_key, types_compatible, ConstArg, ConstVarId, Type, TypeVarId,
    VariantTypeInfo,
};

// ── Type Environment ────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct StructInfo {
    pub generic_params: Vec<String>,
    pub fields: Vec<(String, Type, bool)>, // (name, type, is_pub)
    /// Field name → its rendered attributes (e.g. `"karac::proto(sint64)"`),
    /// exposed to comptime code via `Field.attrs`. Empty for any field without
    /// attributes and for every intrinsic/baked struct. Used by `#[derive]`s
    /// that read per-field hints — e.g. protobuf's `sint*`/`fixed*` wire-type
    /// overrides, which are indistinguishable from `int*` at the Kāra type.
    pub field_attrs: std::collections::HashMap<String, Vec<String>>,
    /// Field names that may be *reassigned* through a shared handle on a
    /// `shared`/`sync struct` — those declared `mut` or whose type is an
    /// interior-mutable concurrency primitive (`Atomic[T]` / `Mutex[T]`).
    /// Populated by `shared_struct_mut_field_names`; empty for non-shared
    /// structs (the `SharedFieldNotMut` assignment gate only consults it when
    /// `is_shared || is_par`) and for synthetic/intrinsic stubs. Lets the
    /// typechecker reject `s.immutable_field = v` at compile time, matching the
    /// interpreter's runtime `write_shared_struct_field` guard. B-2026-06-30-3.
    pub mut_fields: HashSet<String>,
    pub derived_traits: HashSet<String>,
    pub no_rc: bool,
    pub is_shared: bool,
    /// `sync struct` — concurrent shared type (always Arc; every `mut` field is
    /// `Atomic[T]` / `Mutex[T]`; cross-task-safe by definition). Mutually
    /// exclusive with `is_shared`. Copied from `StructDef.is_par`. Read by the
    /// definition-site field-constraint check, the `mut self` receiver check,
    /// and (later slices) the concurrency / cross-task-safe / codegen passes.
    pub is_par: bool,
    /// `#[must_use]` annotation carried on the struct declaration
    /// (slice 4 of the `#[must_use]` mandate — see
    /// `docs/implementation_checklist/phase-5-diagnostics.md` §
    /// `#[must_use]` mandate, slice 4). `Some(message)` when the
    /// declaration has the attribute; `message` is the author's reason
    /// string (`#[must_use = "..."]` form) or an empty string for the
    /// bare `#[must_use]` form. `None` when no attribute is present.
    /// Read at discard-site enforcement in `src/must_use_lint.rs`.
    pub must_use_message: Option<String>,
    /// `#[non_exhaustive]` flag carried on the `pub struct` declaration
    /// (slice 1+2 parser captured this on `StructDef.is_non_exhaustive`).
    /// Read at struct-literal / struct-pattern check sites to enforce
    /// the cross-package wildcard / constructor-call rule
    /// (`E_NON_EXHAUSTIVE_CROSS_PACKAGE_LITERAL`).
    pub is_non_exhaustive: bool,
    /// `stdlib_origin` of the defining `StructDef`. Paired with
    /// `is_non_exhaustive` to detect the cross-package case at literal
    /// / pattern sites: a stdlib-defined `#[non_exhaustive]` struct
    /// constructed from a user-origin fn body is the diagnostic-firing
    /// path. Today "stdlib vs user" is the only inter-package boundary
    /// the compiler tracks; when richer per-package boundaries land,
    /// this widens to a `defining_package_id` and the comparison shifts
    /// at the use site without re-flowing through `env_add_struct`.
    pub defining_stdlib_origin: bool,
}

#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub generic_params: Vec<String>,
    pub variants: Vec<(String, VariantTypeInfo)>,
    pub derived_traits: HashSet<String>,
    pub is_shared: bool,
    /// `sync enum` — concurrent shared enum. See [`StructInfo::is_par`].
    /// Mutually exclusive with `is_shared`; copied from `EnumDef.is_par`.
    pub is_par: bool,
    /// See [`StructInfo::must_use_message`]. Same role on enum
    /// declarations; slice 4 of the `#[must_use]` mandate.
    pub must_use_message: Option<String>,
    /// `#[non_exhaustive]` flag carried on the `pub enum` declaration
    /// (slice 1+2 parser captured this on `EnumDef.is_non_exhaustive`).
    /// Read at the match exhaustiveness site to enforce the cross-package
    /// wildcard rule (slice 5): a `match` on a non-exhaustive enum from
    /// another package must include a `_ =>` arm regardless of variant
    /// coverage, because new variants may land without breaking source
    /// compatibility. Same-package matches keep the strict
    /// variant-by-variant exhaustiveness check.
    pub is_non_exhaustive: bool,
    /// See [`StructInfo::defining_stdlib_origin`]. Same role on enums;
    /// today the only inter-package boundary is stdlib-vs-user.
    pub defining_stdlib_origin: bool,
}

#[derive(Debug, Clone)]
pub struct FunctionSig {
    pub generic_params: Vec<String>,
    pub param_names: Vec<Option<String>>,
    pub params: Vec<Type>,
    pub return_type: Type,
    /// Where-clause constraints carried alongside the signature
    /// (const generics slice 3c). `None` when the function declares
    /// no where clause. The call-site discharge engine walks
    /// `WhereConstraint::ConstPredicate(_)` entries here and
    /// evaluates each predicate against the bound const-args.
    pub where_clause: Option<WhereClause>,
}

#[derive(Debug, Clone)]
pub struct ImplInfo {
    pub target_type: String,
    /// `#[diagnostic::do_not_recommend]` flag — slice 6 of item 36.
    /// Captured here so the failed-bound diagnostic builder can skip
    /// flagged impls when listing candidates. Default `false`; pure
    /// diagnostic-only effect (does not influence coherence, lookup,
    /// or trait resolution).
    pub do_not_recommend: bool,
    /// Type arguments of the impl target (`impl Foo for Option[Ordering]`
    /// → `[Type::Named { name: "Ordering", args: [] }]`). Empty means the
    /// impl is generic-on-name — it applies to every instantiation of
    /// `target_type` (the status quo for every impl that pre-dates the
    /// Theme-4 slice). Non-empty means the impl is specialized to the
    /// listed concrete instantiation; lookup matches iff the call site's
    /// args vector-equal the stored args. `env_add_impl` populates this
    /// only when every recursive arg is fully concrete (no `TypeParam`
    /// or `TypeVar`) — generic impls (`impl Foo for Option[T]`) keep
    /// `target_args.is_empty()`.
    pub target_args: Vec<Type>,
    pub trait_name: Option<String>,
    /// The trait's own generic arguments as written on the impl (`impl[T]
    /// Reduce[T] for Column[T]` → `[TypeParam("T")]`), lowered with the impl's
    /// generic params in scope. Used to check a PARAMETERIZED bound's args
    /// (`C: Reduce[i64]`) against the matched impl under the target
    /// substitution — `Column[f64]` impls `Reduce[f64]`, not `Reduce[i64]`, so
    /// the bound must be rejected (B-2026-07-02-42). Empty for a non-generic
    /// trait (`Ord`, `Add`) or a builtin impl.
    pub trait_args: Vec<Type>,
    /// The impl target's generic args AS WRITTEN, including the impl's own
    /// params (`impl[T] Reduce[T] for Column[T]` → `[TypeParam("T")]`). Unlike
    /// `target_args` (empty for a generic-on-name impl), this keeps the param
    /// shape so a concrete receiver (`Column[f64]`) is structurally matched
    /// against it to bind the impl's params (`T = f64`) and substitute them
    /// through `trait_args` (B-2026-07-02-42). Empty for a non-generic impl.
    pub target_generic_args: Vec<Type>,
    pub methods: HashMap<String, FunctionSig>,
    /// Impl-level type-parameter declarations including their inline
    /// bounds (`impl[T: Ord] Foo for Bar[T]`). Populated by
    /// `env_add_impl`; consumed by the conditional-impl-filtering pass
    /// (slice 1 of the method-resolution CR — see
    /// `phase-4-interpreter.md`) to decide whether an impl applies at a
    /// given call site. `None` for unconditional impls (`impl Foo for
    /// Bar { ... }`).
    pub generic_params: Option<GenericParams>,
    /// Impl-level `where` clause predicates. Same role as
    /// `generic_params`'s inline bounds for the discharge engine; the
    /// two compose additively (every predicate must discharge for the
    /// impl to apply).
    pub where_clause: Option<WhereClause>,
    /// Span of the impl block's TARGET TYPE expression, or `None` for a
    /// compiler-internal impl that has no source form.
    ///
    /// B-2026-08-13-8 — the identity handle for
    /// `impl_dispatch::ImplDispatchNames`. When two impls of one trait target
    /// two instantiations of one type (`Vec[i64]` and `Vec[String]`), the head
    /// name `Vec` stops being a dispatch identity and the runtime key has to
    /// carry the args. Resolution here already tells them apart — `target_args`
    /// vector-equality does it — so the only missing piece was a way to NAME the
    /// winner for the backends. The span is that name: codegen, the interpreter
    /// and this table all key the shared rendering off the same span, so no
    /// phase re-derives it and they cannot drift into emitting one symbol and
    /// looking up another.
    pub target_span: Option<crate::token::Span>,
    /// The impl's associated functions, the methods it declares without a
    /// `self`. `e.m()` does not find one, so an inherent `fn m()` does not
    /// hide a trait's `m(self)` there (design.md § Method resolution,
    /// B-2026-11-20-65). Empty for a compiler-internal impl.
    pub assoc_fns: std::collections::HashSet<String>,
}

impl ImplInfo {
    /// A copy without the method table, for a caller that has already picked
    /// the method: a library impl (`Vec`'s) has hundreds of methods, and
    /// copying them on every method call was a tenth of a
    /// `karac build --mir`.
    pub fn clone_without_methods(&self) -> ImplInfo {
        ImplInfo {
            target_type: self.target_type.clone(),
            do_not_recommend: self.do_not_recommend,
            target_args: self.target_args.clone(),
            trait_name: self.trait_name.clone(),
            trait_args: self.trait_args.clone(),
            target_generic_args: self.target_generic_args.clone(),
            methods: HashMap::new(),
            generic_params: self.generic_params.clone(),
            where_clause: self.where_clause.clone(),
            target_span: self.target_span,
            assoc_fns: self.assoc_fns.clone(),
        }
    }
}

/// Structurally bind an impl's type params by matching its target args (`decl`,
/// e.g. `Column[T]` → `[TypeParam("T")]`) against a concrete receiver's args
/// (`actual`, e.g. `[f64]`), recursing through compound forms. First binding
/// wins. Only the parameterized-bound arg check uses this (B-2026-07-02-42).
/// Whether a `From` / `TryFrom` impl whose conversion takes `param` converts
/// a `source`. A conversion that borrows its argument (`fn from(i: ref
/// Inches)`, and a bare `fn from(i: Inches)`, which the strict check and
/// the MIR builder read as that borrow under D5) still converts an
/// `Inches`: an impl may take a weaker mode than its trait (core semantics
/// §4.7, B-2026-10-14-34).
pub(super) fn conversion_param_takes(param: &Type, source: &Type) -> bool {
    param == source || matches!(param, Type::Ref(inner) if **inner == *source)
}

/// Whether a receiver with `actual` type arguments fits the target `imp` is
/// written for. A generic impl stores no `target_args`, so `impl[T]
/// Result[T, AnyError]` would otherwise apply to every `Result`; its written
/// shape keeps it to the receivers whose error is `AnyError` (design.md §10's
/// two `.context()` impls). The impl's own params fit anything, as does an
/// argument still being inferred; a caller's type parameter is a type of its
/// own and fits only itself.
pub(super) fn impl_shape_fits(imp: &ImplInfo, actual: &[Type]) -> bool {
    // A tuple impl's arity is its shape: `(A, B)` never fits a triple.
    if imp.target_type == "Tuple" && imp.target_generic_args.len() != actual.len() {
        return false;
    }
    if !imp.target_args.is_empty() || imp.target_generic_args.len() != actual.len() {
        return true;
    }
    let params: Vec<&str> = imp
        .generic_params
        .iter()
        .flat_map(|gp| gp.params.iter().map(|p| p.name.as_str()))
        .collect();
    fn fits(d: &Type, a: &Type, params: &[&str], seen: &mut HashMap<String, Type>) -> bool {
        match (d, a) {
            // A param written twice (`impl[A] Show for (A, A)`) stands for
            // one type: `(i64, String)` does not fit.
            (Type::TypeParam(p), _) if params.contains(&p.as_str()) => {
                if matches!(a, Type::TypeVar(_) | Type::Error) {
                    return true;
                }
                match seen.get(p) {
                    Some(b) => b == a,
                    None => {
                        seen.insert(p.clone(), a.clone());
                        true
                    }
                }
            }
            (_, Type::TypeVar(_) | Type::Error) => true,
            (Type::Named { name: dn, args: da }, Type::Named { name: an, args: aa }) => {
                dn == an
                    && da.len() == aa.len()
                    && da.iter().zip(aa).all(|(x, y)| fits(x, y, params, seen))
            }
            (Type::Ref(x), Type::Ref(y)) | (Type::MutRef(x), Type::MutRef(y)) => {
                fits(x, y, params, seen)
            }
            (Type::Tuple(xs), Type::Tuple(ys)) => {
                xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| fits(x, y, params, seen))
            }
            (Type::Array { element: x, .. }, Type::Array { element: y, .. })
            | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => {
                fits(x, y, params, seen)
            }
            // Two different type constructors never fit, whatever params
            // the written one holds: `W[(T, String)]` is not `W[A[i64]]`
            // (B-2026-11-06-6).
            (
                Type::Named { .. }
                | Type::Tuple(_)
                | Type::Ref(_)
                | Type::MutRef(_)
                | Type::Array { .. }
                | Type::Slice { .. },
                Type::Named { .. }
                | Type::Tuple(_)
                | Type::Ref(_)
                | Type::MutRef(_)
                | Type::Array { .. }
                | Type::Slice { .. },
            ) => false,
            // A projection (`I.Item`) or another form written with the
            // impl's params is decided by the bounds, not here.
            _ if mentions_param(d) => true,
            _ => d == a,
        }
    }
    fn mentions_param(t: &Type) -> bool {
        match t {
            Type::TypeParam(_) | Type::AssocProjection { .. } => true,
            Type::Named { args, .. } => args.iter().any(mentions_param),
            Type::Ref(i) | Type::MutRef(i) | Type::Weak(i) => mentions_param(i),
            Type::Tuple(ts) => ts.iter().any(mentions_param),
            Type::Array { element, .. } | Type::Slice { element, .. } => mentions_param(element),
            Type::Function { .. } | Type::OnceFunction { .. } => true,
            _ => false,
        }
    }
    let mut seen = HashMap::new();
    imp.target_generic_args
        .iter()
        .zip(actual)
        .all(|(d, a)| fits(d, a, &params, &mut seen))
}

pub(super) fn bind_impl_params(decl: &[Type], actual: &[Type], out: &mut HashMap<String, Type>) {
    for (d, a) in decl.iter().zip(actual.iter()) {
        bind_impl_param_one(d, a, out);
    }
}

fn bind_impl_param_one(d: &Type, a: &Type, out: &mut HashMap<String, Type>) {
    match (d, a) {
        (Type::TypeParam(p), _) => {
            out.entry(p.clone()).or_insert_with(|| a.clone());
        }
        (Type::Named { name: dn, args: da }, Type::Named { name: an, args: aa })
            if dn == an && da.len() == aa.len() =>
        {
            bind_impl_params(da, aa, out);
        }
        (Type::Ref(x), Type::Ref(y))
        | (Type::MutRef(x), Type::MutRef(y))
        | (Type::Weak(x), Type::Weak(y)) => bind_impl_param_one(x, y, out),
        (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => {
            bind_impl_param_one(x, y, out)
        }
        // A `const` parameter written as the length (`Array[T, N]`, or the
        // `Array[(), N]` a struct's `Buf[T, N]` carries it as) binds to the
        // receiver's length, as a `const_arg_type` (B-2026-11-26-68).
        (
            Type::Array {
                element: x,
                size: ConstArg::ConstParam(p),
            },
            Type::Array { element: y, size },
        ) => {
            bind_impl_param_one(x, y, out);
            if !matches!(size, ConstArg::ConstParam(q) if q == p) {
                out.entry(p.clone())
                    .or_insert_with(|| super::types::const_arg_type(size.clone()));
            }
        }
        (Type::Array { element: x, .. }, Type::Array { element: y, .. }) => {
            bind_impl_param_one(x, y, out)
        }
        (Type::Tuple(xs), Type::Tuple(ys)) if xs.len() == ys.len() => bind_impl_params(xs, ys, out),
        _ => {}
    }
}

/// Associated type names declared by a trait.
#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub assoc_types: Vec<String>,
    /// The associated-type DECLARATIONS, not just their names
    /// (B-2026-08-22-28). `assoc_types` above answers "does this trait have
    /// an assoc type called X"; discharging a declared bound
    /// (`type Hasher: Hasher`) needs the bound list, the GAT's own generic
    /// params and its where-clause, none of which a name carries.
    ///
    /// Load-bearing for STDLIB-BAKED traits specifically. The impl-site
    /// discharge in `items.rs` used to find the decl by scanning
    /// `program.items`, which holds only the USER program — so a bound on a
    /// baked trait was accepted, documented, and then silently unenforced,
    /// while the identical shape on a user-declared trait was correctly
    /// rejected. Every impl downstream is entitled to rely on a bound the
    /// compiler accepted, which is why that was filed as soundness rather
    /// than diagnostics.
    pub assoc_type_decls: Vec<crate::ast::AssocTypeDecl>,
    /// Names of supertraits declared in `trait Foo: Bar + Baz`.
    pub supertraits: Vec<String>,
    /// Trait-level generic param names in declaration order
    /// (`trait Foo[A, B]` → `["A", "B"]`). Slice 6 of item 36 reads
    /// these to render `{T0}` / `{T1}` placeholder substitutions
    /// against the bound's resolved args — index N picks the N-th
    /// generic arg of the failing trait reference.
    pub generic_param_names: Vec<String>,
    /// `#[diagnostic::on_unimplemented(...)]` payload — slice 6 of
    /// item 36. `None` when the trait carries no such attribute; in
    /// that case failed-bound diagnostics fall back to the default
    /// phrasing.
    pub on_unimplemented: Option<crate::ast::OnUnimplemented>,
}

/// Storage entry for an impl block's associated-type binding.
/// `ty` is the binding's right-hand side, lowered as a template where the
/// substitutable TypeParams are (a) the impl block's own generic params
/// (e.g., `T` in `impl[T] Functor for Wrapper[T]`) and (b) the GAT's own
/// generic params (e.g., `U` in `type Mapped[U] = Pair[T, U]`).
/// `gat_params` lists the GAT-side names so the resolver can build a
/// substitution from the projection's own args. Empty for non-generic
/// bindings (`type Item = i64`). GAT slice 5.
///
/// GAT slice 8b carry-forwards (b) + (c): the trait's `AssocTypeDecl`
/// can attach inline bounds on each GAT param (`type Mapped[U: Trait]`)
/// and a `where`-clause (`type Mapped[U] where U: Trait`). Both are
/// constraints on valid projection-arg instantiations. The
/// `param_bound_traits` vector lists per-positional-param a vector of
/// bound-trait names (paired position-wise with `gat_params`).
/// `where_clause` carries the raw AST clause; the discharge engine
/// substitutes GAT-param names → projection args and walks each
/// `TypeBound` constraint via `type_satisfies_bound`.
#[derive(Debug, Clone)]
pub struct ImplAssocTypeEntry {
    pub ty: Type,
    pub gat_params: Vec<String>,
    /// Position-aligned with `gat_params`. `param_bound_traits[i]` is the
    /// list of bound trait names declared on the i-th GAT param at the
    /// trait's `AssocTypeDecl` (`type Mapped[U: Trait1 + Trait2]`).
    /// Bound trait names are stored as the last segment of each
    /// `TraitBound.path` so `type_satisfies_bound` consults the same
    /// surface as `discharge_type_bounds`. Empty entries for params
    /// with no inline bounds and for non-generic bindings.
    pub param_bound_traits: Vec<Vec<String>>,
    /// The trait's `AssocTypeDecl.where_clause`, cloned at impl-block
    /// registration. Constraints reference the GAT's params (and may
    /// reference the enclosing trait's params, although v1 traits
    /// don't carry generics in the assoc-type decl). Discharged at
    /// projection-resolution time after substituting
    /// `gat_params → projection.args`.
    pub where_clause: Option<crate::ast::WhereClause>,
}

/// `union NAME { ... }` registration entry — declaration-time view
/// of an FFI union. Holds the lowered field map plus the parsed
/// `#[repr(C)]` flag and an `is_pub` view of declaration visibility.
/// Use-site rules (`unsafe { }` for field reads, etc.) are not yet
/// wired (see phase-5 tracker line 549 follow-ups) — this entry is
/// the substrate they will read.
///
/// `Clone` only so `TypeCheckResult` can derive it — see that type.
#[derive(Clone)]
pub struct UnionInfo {
    /// Field name → type → is_pub. Mirrors `StructInfo.fields` shape
    /// so per-field codegen and unsafe-rule passes can iterate in a
    /// familiar form.
    pub fields: Vec<(String, Type, bool)>,
    /// True iff the declaration carries `#[repr(C)]` (the only repr
    /// shape v1 accepts on unions). Read at typecheck time to emit
    /// `E_UNION_REQUIRES_REPR` when absent.
    pub is_repr_c: bool,
    /// True when this entry came from baked stdlib source. Mirrors
    /// [`StructInfo::defining_stdlib_origin`] for diagnostic sites
    /// that need to distinguish user vs. stdlib origin.
    pub defining_stdlib_origin: bool,
}

/// A validated refinement predicate (the `<pred>` in
/// `type Name = Base where <pred>`). Stored in
/// [`TypeEnv::refinement_predicates`] keyed by the refinement's name so
/// the `Type::Refinement` variant stays free of any embedded `Expr` (and
/// thus cheap to `Clone` / `PartialEq`). The captured expression has
/// already passed the allowed-grammar validation in `env_add_type_alias`
/// (numeric / bitwise arithmetic, comparisons, `and`/`or`/`not`
/// combinators, `self`, `self.field`, zero-arg `self.method()` calls, and
/// constant leaves — design.md § Refinement Types > "Refinement
/// constraint language"). The compile-time elision pass (phase-9 line 30)
/// and `try_from` / `as` construction (step 3) evaluate this predicate;
/// step 1 only validates and stores it.
#[derive(Debug, Clone)]
pub struct RefinementPred {
    /// The `where`-clause expression, rooted at `self`.
    pub expr: Expr,
}

/// [`TypeEnv::bound_cache`]: by the hash of a type and a trait's name, each
/// type with that hash and its answer.
type BoundCache = FxHashMap<(u64, String), Vec<(Type, bool)>>;

pub struct TypeEnv {
    /// The `#[non_exhaustive]` enums the function being checked sees from
    /// outside their package: exhaustiveness treats them as open, so a match
    /// needs a wildcard wherever one sits (design.md § `#[non_exhaustive]`;
    /// B-2026-11-07-23). Set at each function's entry.
    pub open_enums: FxHashSet<String>,
    pub structs: FxHashMap<String, StructInfo>,
    pub enums: FxHashMap<String, EnumInfo>,
    /// Where each user-written (non-stdlib) struct or enum is declared, for
    /// a fix-it that adds a `#[derive(..)]` above it (B-2026-10-18-32).
    pub user_type_decl_spans: FxHashMap<String, crate::token::Span>,
    /// While a UFCS call `Trait.method(x, ..)` is typed, `(Trait, method)`:
    /// method lookup sees only that trait's impls, so neither an inherent
    /// method nor another trait's hides it (B-2026-10-28-17).
    pub ufcs_trait: Option<(String, String)>,
    /// The trait's arguments when the UFCS call names them,
    /// `Conv[String].conv(n)`: only the impl of that instance answers
    /// (design.md §9 UFCS, B-2026-11-08-77).
    pub ufcs_trait_args: Option<Vec<Type>>,
    /// Which generic-param positions of a named type are Shape-kinded
    /// (declared `...S` on the struct/enum). Sparse — only types with at
    /// least one shape-variadic param have an entry; the Vec is
    /// positional, parallel to the item's `generic_params`. Consulted by
    /// `lower_generic_args` to accept a `GenericArg::Shape` at that
    /// position (Phase 11 Q1; design.md § Numerical Types > Shape kind).
    pub shape_param_positions: FxHashMap<String, Vec<bool>>,
    /// Positions of a struct's or enum's `const` generic parameters,
    /// parallel to its `generic_params`; only types with one have an entry.
    /// An argument there is a value, carried as [`super::types::const_arg_type`]
    /// (B-2026-11-13-80).
    pub const_param_positions: FxHashMap<String, Vec<bool>>,
    /// A struct's or enum's generic parameters, in order, with their
    /// defaults (design.md § Default generic arguments), for a type with at
    /// least one default. An omitted trailing argument takes its default.
    pub generic_defaults: FxHashMap<String, Vec<(String, Option<crate::ast::TypeExpr>)>>,
    /// `union NAME { ... }` declarations. See [`UnionInfo`].
    pub unions: FxHashMap<String, UnionInfo>,
    /// Derived traits for each `distinct type` declaration.
    pub distinct_types: FxHashMap<String, FxHashSet<String>>,
    /// Underlying base `Type` for each `distinct type Name = Base [where …]`
    /// declaration, keyed by the distinct type's name. A distinct type flows
    /// through inference as a nominal `Type::Named { name }` (no implicit
    /// widening to the base — unlike `Type::Refinement`), so the base is not
    /// recoverable structurally; this side-table is the source of truth for
    /// the three places that need it: the `Name(value)` constructor (arg must
    /// be the base), `.raw()` (returns the base), and the no-deref method
    /// rule (a distinct type does not inherit its base's methods). Populated
    /// by `env_add_distinct_type`. See design.md § Distinct Types (Newtypes).
    pub distinct_bases: FxHashMap<String, Type>,
    /// The type parameters of a generic distinct type, in order:
    /// `distinct type Ids[T] = Vec[T]` maps `Ids` to `["T"]`, and its base in
    /// `distinct_bases` is written over `TypeParam("T")` (B-2026-11-18-43).
    pub distinct_params: FxHashMap<String, Vec<String>>,
    /// Names of opaque foreign types declared inside `unsafe extern "ABI" { ... }`
    /// blocks (`type Foo;`). Consulted by `lower_type_expr_inner` for
    /// `E_OPAQUE_TYPE_REQUIRES_INDIRECTION`, by `infer_field_access` for
    /// `E_OPAQUE_TYPE_NO_FIELDS`, and by `env_add_impl` for
    /// `E_OPAQUE_TYPE_NO_INHERENT_OR_TRAIT_IMPLS` (slice 1b). Slice 1
    /// (registration only) shipped 2026-05-14; slice 1b (use-site
    /// precision) shipped alongside.
    pub opaque_foreign_types: FxHashSet<String>,
    pub functions: FxHashMap<String, FunctionSig>,
    /// Free functions with defaulted trailing parameters: fn name → number of
    /// defaulted params. The call-site fill happens pre-resolve
    /// (`crate::default_args`), so by this phase such calls are full-arity;
    /// this sidecar only improves the arity DIAGNOSTIC (`expected between …`)
    /// for calls the fill could not complete (a missing required argument, or
    /// a driver that skipped the desugar pass). Kept out of `FunctionSig` so
    /// its 31 construction sites don't all need a field that is almost always
    /// zero.
    pub fn_default_arg_counts: FxHashMap<String, usize>,
    pub constants: FxHashMap<String, Type>,
    /// Resolved compile-time values of module-level consts, keyed by name.
    /// Populated after env build by evaluating each `const`'s initializer.
    /// Consumed by downstream passes that lack the `eval_const_expr`
    /// driver — notably exhaustiveness checking, which reads it to fold a
    /// const-named range-pattern bound (`MIN_AGE..=MAX_AGE`) into a
    /// concrete interval (design.md § Range Patterns; v60 item 51).
    pub const_values: FxHashMap<String, crate::prelude::ConstValue>,
    pub type_aliases: FxHashMap<String, Type>,
    /// Generic parameter lists for generic type aliases, keyed by alias
    /// name. Populated by `env_add_type_alias` whenever the alias declares
    /// `[T: Bound, ...]`. `lower_path_type` consults this at every alias
    /// use site to (a) substitute the supplied generic args into the
    /// alias body — without this the body's `TypeParam`s leak unsubstituted
    /// and silently unify with anything — (b) arity-check, and (c) enforce
    /// each parameter's declared bounds (`E_TYPE_ALIAS_BOUND_NOT_SATISFIED`,
    /// design.md § Type Aliases / v60 item 50). Non-generic aliases never
    /// have an entry here and keep the transparent-resolution fast path.
    pub type_alias_params: FxHashMap<String, GenericParams>,
    /// Validated refinement predicates, keyed by the refinement type's
    /// name. Populated by `env_add_type_alias` when a `type Name = Base
    /// where <pred>` alias passes grammar validation; the matching
    /// `type_aliases` entry holds the `Type::Refinement { name, base }`
    /// that carries the nominal identity. See [`RefinementPred`].
    pub refinement_predicates: FxHashMap<String, RefinementPred>,
    pub traits: FxHashMap<String, TraitInfo>,
    /// Names of declared trait aliases (`trait NAME = bound1 + ...;`).
    /// Recognized at parse + resolver time; the typechecker emits
    /// `E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET` at every use site as a v1
    /// stub. Bound substitution lands in P1 (see `docs/deferred.md` §
    /// Trait Aliases — Expansion).
    pub trait_aliases: FxHashSet<String>,
    /// Locally-bound trait name -> the trait's own (canonical) name, for
    /// ALIASED imports (`import doer.{Doer as D}` records `D -> Doer`).
    /// Empty for every other import form.
    ///
    /// The impl table is keyed by the trait's own name — `impl Doer for Impl`
    /// registers `Doer` — so a bound written with the alias (`fn go[T: D]`,
    /// `impl[S: D] Holder[S]`) matched nothing and a correct program was
    /// rejected with "`Impl` does not implement `D`" (B-2026-07-29-10).
    /// [`Self::type_satisfies_trait`] retries through this map, which puts the
    /// canonicalization at the single point BOTH satisfaction paths funnel
    /// through — the where-clause discharge in `exprs.rs` and the impl-block
    /// bound gate in `env.rs::first_unsatisfied_bound`.
    pub trait_alias_canonical: FxHashMap<String, String>,
    /// Locally-bound TYPE name -> the type's own (canonical) name, for
    /// ALIASED imports (`import doer.{Impl as Widget}` records
    /// `Widget -> Impl`). The type-side twin of
    /// [`Self::trait_alias_canonical`], and needed for the same reason: the
    /// impl table is keyed by the type's own name, so `impl Doer for Impl`
    /// registers `Impl` and a bound checked against `Widget` matched nothing.
    ///
    /// Only the BOTH-aliased shape needed it — with the type spelled
    /// canonically the trait retry alone sufficed, which is why
    /// B-2026-07-29-10 closed with just half the pair (B-2026-07-29-14).
    pub type_alias_canonical: FxHashMap<String, String>,
    /// Names of declared marker traits (`marker trait NAME;`). Marker
    /// traits register in `traits` alongside ordinary traits so bound
    /// resolution and impl coherence work uniformly; this side-set
    /// records the marker-ness so impl-body checks (no methods allowed)
    /// can look it up. v60 item 55 / design.md § Marker Traits.
    pub marker_traits: FxHashSet<String>,
    pub impls: Vec<ImplInfo>,
    /// Each inherent method's receiver mode, by (type, method), for every
    /// impl registered, baked library ones included: `File.read` named as
    /// a value takes its receiver back in this mode (design.md § Function
    /// values, B-2026-12-03-48).
    pub inherent_self_params: FxHashMap<(String, String), crate::ast::SelfParam>,
    /// The dependency traits not in scope where the method call being
    /// checked is written (`crate::trait_scope`, B-2026-11-16-180): their impls answer
    /// no method lookup there.
    pub hidden_traits: Option<std::sync::Arc<crate::trait_scope::Hidden>>,
    /// Indices into `impls` keyed by trait name. Trait-less inherent impls
    /// are not indexed here.
    pub impls_by_trait: FxHashMap<String, Vec<usize>>,
    /// Indices into `impls` keyed by target type name (B-2026-12-05-2:
    /// dispatch scanned every impl per adapter level).
    pub impls_by_target: FxHashMap<String, Vec<usize>>,
    /// Associated type bindings from impl blocks. Key is `(concrete_type_name,
    /// assoc_type_name)`; value is an entry carrying the template type plus
    /// the GAT parameter names (empty for non-generic bindings). E.g.
    /// `impl Iterator for Vec[i32]` with `type Item = i32` inserts
    /// `("Vec", "Item") → ImplAssocTypeEntry { ty: i32, gat_params: [] }`;
    /// `impl[T] Functor for Wrapper[T] { type Mapped[U] = Pair[T, U]; }`
    /// inserts `("Wrapper", "Mapped") → ImplAssocTypeEntry { ty: Pair[T, U],
    /// gat_params: ["U"] }`, with both `T` (impl-side) and `U` (GAT-side)
    /// lowered as `Type::TypeParam`. Used by `resolve_assoc_projections` to
    /// substitute `T.Assoc[X1, X2, ...]` after `T` is solved to a concrete
    /// named type — both impl-side params (via the struct's `generic_params`
    /// zipped with the projection's `receiver_args`) and GAT-side params (via
    /// the entry's `gat_params` zipped with the projection's own `args`) are
    /// substituted in one pass. GAT slice 5.
    pub impl_assoc_types: FxHashMap<(String, String), ImplAssocTypeEntry>,
    /// B-2026-10-15-76 — each source impl's own non-generic associated type
    /// bindings, keyed by its index in `impls`. `impl_assoc_types` keeps one
    /// binding per `(type, name)`, so a type's `impl Add` and `impl Mul`
    /// share one `Output` there; an operator call reads the `Output` of the
    /// impl it calls from here.
    pub impl_own_assoc_types: FxHashMap<usize, Vec<(String, Type)>>,
    /// Names of functions declared with `#[compiler_builtin]` in stdlib
    /// source (CR-202 slice 2). The signature still lives in `functions`
    /// — the entry here marks the function as having its body replaced by
    /// Rust dispatch, so `check_items` skips body type-checking and the
    /// interpreter knows not to evaluate the placeholder body. Slice 1's
    /// resolver gate (`E0115`) prevents user code from getting entries
    /// into this set.
    pub compiler_builtins: FxHashSet<String>,
    /// `#[must_use]` annotations on free functions and impl methods
    /// (slice 4 of the `#[must_use]` mandate). Keyed by the canonical
    /// name the discard-site lookup uses: `"name"` for free functions,
    /// `"TargetType.method"` for inherent / trait-impl methods (the
    /// same shape produced by `method_callee_types` and
    /// `bare_assoc_fn_targets`). Value is `Some(message)` when the
    /// attribute carries an author-supplied reason
    /// (`#[must_use = "..."]`), `Some("")` for bare `#[must_use]`,
    /// and the absence of the key means the function carries no
    /// attribute. Populated by `env_add_function` / `env_add_impl`;
    /// consumed by `must_use_lint`'s discard-site walker via the
    /// snapshot on `TypeCheckResult.must_use_functions`.
    pub must_use_functions: FxHashMap<String, Option<String>>,
    #[allow(dead_code)]
    pub(super) next_type_var: u32,
    #[allow(dead_code)]
    pub(super) substitutions: FxHashMap<TypeVarId, Type>,
    /// Const-arg metavar counter, parallel to `next_type_var`. Bumped
    /// when `instantiate_signature_with_fresh_vars` mints a fresh
    /// `ConstVarId` per unique const-param name in a signature (const
    /// generics slice 3b).
    #[allow(dead_code)]
    pub(super) next_const_var: u32,
    /// Const-arg metavar substitutions, parallel to `substitutions`.
    /// Populated by `unify_const_args` at call sites; consumed by
    /// `resolve_type_vars` (Array arm) to substitute `ConstArg::ConstVar`
    /// with its bound value.
    #[allow(dead_code)]
    pub(super) const_substitutions: FxHashMap<ConstVarId, ConstArg>,
    /// `Vec[T]` is `Ord` / `PartialOrd` when `T` is (design.md's
    /// `impl[T: Ord] Ord for Vec[T]`, lexicographic). Set for the v2
    /// pipelines, the MIR one and the strict check, whose backends compare
    /// two `Vec`s; the legacy lowering has no `Vec` comparator for a
    /// `SortedMap` key or a `<` (B-2026-10-06-92).
    pub(super) vec_is_ord: bool,
    /// [`Self::bound_satisfied`]'s answers for named types with no type
    /// variable or parameter in them, by a hash of the type and the trait's
    /// name. Each adapter of `v.iter().map(..).map(..)` nests every earlier
    /// one, and resolving a method on it asks `I: Iterator` of the whole
    /// tower again, cloning every level: N adapters checked in about N^3
    /// (B-2026-12-03-86). Cleared when an impl is added and at each
    /// function's entry, so nothing the env learns later is answered from
    /// before it.
    bound_cache: std::cell::RefCell<BoundCache>,
}

impl TypeEnv {
    pub(super) fn new() -> Self {
        TypeEnv {
            inherent_self_params: FxHashMap::default(),
            open_enums: FxHashSet::default(),
            vec_is_ord: false,
            bound_cache: Default::default(),
            structs: FxHashMap::default(),
            enums: FxHashMap::default(),
            user_type_decl_spans: FxHashMap::default(),
            ufcs_trait: None,
            ufcs_trait_args: None,
            shape_param_positions: FxHashMap::default(),
            const_param_positions: FxHashMap::default(),
            generic_defaults: FxHashMap::default(),
            unions: FxHashMap::default(),
            distinct_types: FxHashMap::default(),
            distinct_bases: FxHashMap::default(),
            distinct_params: FxHashMap::default(),
            opaque_foreign_types: FxHashSet::default(),
            functions: FxHashMap::default(),
            fn_default_arg_counts: FxHashMap::default(),
            constants: FxHashMap::default(),
            type_aliases: FxHashMap::default(),
            type_alias_params: FxHashMap::default(),
            const_values: FxHashMap::default(),
            refinement_predicates: FxHashMap::default(),
            traits: FxHashMap::default(),
            trait_aliases: FxHashSet::default(),
            trait_alias_canonical: FxHashMap::default(),
            type_alias_canonical: FxHashMap::default(),
            marker_traits: FxHashSet::default(),
            impls: Vec::new(),
            hidden_traits: None,
            impls_by_trait: FxHashMap::default(),
            impls_by_target: FxHashMap::default(),
            impl_assoc_types: FxHashMap::default(),
            impl_own_assoc_types: FxHashMap::default(),
            compiler_builtins: FxHashSet::default(),
            must_use_functions: FxHashMap::default(),
            next_type_var: 0,
            substitutions: FxHashMap::default(),
            next_const_var: 0,
            const_substitutions: FxHashMap::default(),
        }
    }

    /// Push an impl into the env and update the trait index.
    pub fn add_impl(&mut self, imp: ImplInfo) -> usize {
        let idx = self.impls.len();
        if let Some(t) = imp.trait_name.clone() {
            self.impls_by_trait.entry(t).or_default().push(idx);
        }
        self.impls_by_target
            .entry(imp.target_type.clone())
            .or_default()
            .push(idx);
        self.impls.push(imp);
        self.bound_cache.get_mut().clear();
        idx
    }

    /// Forget every memoised bound answer ([`Self::bound_cache`]).
    pub(super) fn clear_bound_cache(&mut self) {
        self.bound_cache.get_mut().clear();
    }

    /// Look up the impl of `trait_name` for `target_type`. The match
    /// rule is the Theme-4 args-aware shape: a stored impl's
    /// `target_args` matches the call site iff the stored args are
    /// empty (impl is generic-on-name, applies to any instantiation)
    /// OR they vector-equal the call-site args. Callers without any
    /// generic-arg context pass `&[]`, which selectively sees only
    /// generic-on-name impls (specialized impls become invisible to
    /// these callers — correct conservative default).
    pub fn find_impl(
        &self,
        trait_name: &str,
        target_type: &str,
        target_args: &[Type],
    ) -> Option<&ImplInfo> {
        self.impls_by_trait
            .get(trait_name)?
            .iter()
            .map(|&i| &self.impls[i])
            .find(|imp| {
                imp.target_type == target_type
                    && impl_args_match(&imp.target_args, target_args)
                    && (trait_name != "PartialEq" || partial_eq_rhs_is_self(imp))
            })
    }

    /// An `impl PartialEq[R] for L` whose `R` is `right`: what `l == r`
    /// calls when the two sides' types differ (design.md § Operator traits,
    /// B-2026-11-06-25). Such an impl is not `l`'s own equality, which
    /// [`Self::find_impl`] answers.
    pub fn cross_partial_eq_impl(&self, left: &str, right: &Type) -> bool {
        self.impls_by_trait.get("PartialEq").is_some_and(|ix| {
            ix.iter().map(|&i| &self.impls[i]).any(|imp| {
                imp.target_type == left
                    && !partial_eq_rhs_is_self(imp)
                    && imp.trait_args.first() == Some(right)
            })
        })
    }

    pub fn has_impl(&self, trait_name: &str, target_type: &str, target_args: &[Type]) -> bool {
        self.find_impl(trait_name, target_type, target_args)
            .is_some()
    }

    /// [`Self::has_impl`], counting only an impl whose own bounds hold for
    /// these arguments: `impl[T: Show] Show for Wrap[T]` makes `Wrap[i64]`
    /// a `Show` and not `Wrap[Plain]` when `Plain` is not one
    /// (B-2026-10-13-5). An argument not yet inferred is not refused.
    pub(super) fn has_applicable_impl(
        &self,
        trait_name: &str,
        target_type: &str,
        target_args: &[Type],
    ) -> bool {
        let Some(impls) = self.impls_by_trait.get(trait_name) else {
            return false;
        };
        impls.iter().map(|&i| &self.impls[i]).any(|imp| {
            imp.target_type == target_type
                && impl_args_match(&imp.target_args, target_args)
                && self.impl_bounds_hold(imp, target_args)
        })
    }

    /// Does the named type `ty` `#[derive]` one of `bounds`? A derive a
    /// comptime `derive_*` expands (`Serialize`) has no impl in the table
    /// until after type checking, so it is taken at its word here, as the
    /// checker's own bound gate takes it.
    fn derives_a_bound(&self, ty: &Type, bounds: &[TraitBound]) -> bool {
        let Type::Named { name, .. } = ty else {
            return false;
        };
        // A `distinct type` keeps its derives apart from structs and enums;
        // without it `Vec[Id]` of a `#[derive(Serialize)] distinct type Id`
        // was refused though `Id` alone was taken (B-2026-12-03-55).
        let derives = |t: &String| match self.structs.get(name) {
            Some(s) => s.derived_traits.contains(t),
            None => match self.enums.get(name) {
                Some(e) => e.derived_traits.contains(t),
                None => self.distinct_types.get(name).is_some_and(|d| d.contains(t)),
            },
        };
        bounds.iter().any(|b| b.path.last().is_some_and(derives))
    }

    /// Do `imp`'s own bounds hold for a receiver with `target_args`? Its
    /// params are bound by matching the target as written against the
    /// arguments; a param left unbound, or bound to a type still being
    /// inferred, is undecided and passes.
    fn impl_bounds_hold(&self, imp: &ImplInfo, target_args: &[Type]) -> bool {
        let Some(gp) = &imp.generic_params else {
            return true;
        };
        fn undecided(t: &Type) -> bool {
            match t {
                Type::TypeVar(_) | Type::Error | Type::AssocProjection { .. } => true,
                Type::Named { args, .. } => args.iter().any(undecided),
                Type::Ref(i) | Type::MutRef(i) | Type::Weak(i) => undecided(i),
                Type::Tuple(ts) => ts.iter().any(undecided),
                Type::Array { element, .. } | Type::Slice { element, .. } => undecided(element),
                _ => false,
            }
        }
        let mut subs = self.impl_param_subs(imp, target_args);
        for p in &gp.params {
            let decided = subs
                .get(&p.name)
                .is_some_and(|t| !undecided(t) && !self.derives_a_bound(t, &p.bounds));
            if !decided {
                subs.insert(p.name.clone(), Type::TypeParam(p.name.clone()));
            }
        }
        self.impl_bounds_discharge_with(imp, &subs, &|ty, bound| self.bound_satisfied(ty, bound))
    }

    /// Look up a method by name on `target_type` from `impls`, preferring
    /// inherent methods over trait methods per design.md § Method Resolution
    /// Step 3. Returns the first inherent impl's method if any matches;
    /// otherwise the first trait impl's method. First-match within each tier
    /// — multi-inherent and multi-trait ambiguity detection is deferred to
    /// the step-4 work tracked in phase-4-interpreter.md. The `target_args`
    /// parameter applies the Theme-4 args-match rule (see
    /// [`Self::find_impl`]).
    pub fn find_method(
        &self,
        target_type: &str,
        target_args: &[Type],
        method: &str,
    ) -> Option<&FunctionSig> {
        let mut inherent: Option<&FunctionSig> = None;
        let mut trait_method: Option<&FunctionSig> = None;
        for imp in self
            .impls_by_target
            .get(target_type)
            .map(|ix| ix.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|&i| &self.impls[i])
        {
            if !impl_args_match(&imp.target_args, target_args) {
                continue;
            }
            let Some(sig) = imp.methods.get(method) else {
                continue;
            };
            if !self.ufcs_admits(imp, method) {
                continue;
            }
            if imp.trait_name.is_none() {
                if inherent.is_none() {
                    inherent = Some(sig);
                }
            } else if trait_method.is_none() {
                trait_method = Some(sig);
            }
        }
        inherent.or(trait_method)
    }

    /// Collect every method name registered on `target_type` across both
    /// inherent and trait impls. Used for `did you mean` typo suggestions
    /// when method resolution falls through (design.md § Method Resolution
    /// Step 7). The `target_args` parameter applies the Theme-4 args-match
    /// rule (see [`Self::find_impl`]).
    pub fn collect_method_names(&self, target_type: &str, target_args: &[Type]) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for imp in self
            .impls_by_target
            .get(target_type)
            .map(|ix| ix.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|&i| &self.impls[i])
        {
            if !impl_args_match(&imp.target_args, target_args) {
                continue;
            }
            // B-2026-08-14-34 leg A — sort each impl's contribution.
            // `Impl::methods` is a `HashMap`, and `suggest_similar` breaks an
            // equal-distance tie on candidate order, so `s.goo()` against an
            // impl carrying `foo` / `boo` / `coo` suggested a different one on
            // 10 / 8 / 2 of 20 runs of the same binary. Impl ORDER stays as it
            // is (it is the caller's, and earlier impls should keep winning);
            // only the arbitrary within-impl order is pinned.
            let mut impl_names: Vec<&String> = imp.methods.keys().collect();
            impl_names.sort_unstable();
            for name in impl_names {
                if !names.iter().any(|n| n == name) {
                    names.push(name.clone());
                }
            }
        }
        names
    }

    /// Conditional-impl-aware variant of [`Self::find_method`] — slice 1 of
    /// the method-resolution CR (see `phase-4-interpreter.md`). Filters
    /// candidates by [`Self::impl_bounds_discharge`] before applying the
    /// inherent-beats-trait priority. Pass `target_args` from the receiver's
    /// `Type::Named { args }` so impl-level bounds (`impl[T: Ord] Foo for
    /// Bar[T]`) discharge against the concrete instantiation.
    pub fn find_method_with_args(
        &self,
        target_type: &str,
        target_args: &[Type],
        method: &str,
    ) -> Option<&FunctionSig> {
        let mut inherent: Option<&FunctionSig> = None;
        let mut trait_method: Option<&FunctionSig> = None;
        for imp in &self.impls {
            if imp.target_type != target_type || !impl_args_match(&imp.target_args, target_args) {
                continue;
            }
            let Some(sig) = imp.methods.get(method) else {
                continue;
            };
            if !impl_shape_fits(imp, target_args) || !self.impl_bounds_discharge(imp, target_args) {
                continue;
            }
            if !self.ufcs_admits(imp, method) {
                continue;
            }
            if imp.trait_name.is_none() {
                if inherent.is_none() {
                    inherent = Some(sig);
                }
            } else if trait_method.is_none() {
                trait_method = Some(sig);
            }
        }
        inherent.or(trait_method)
    }

    /// Whether `imp` is an impl of a dependency trait the call being checked
    /// does not have in scope (design.md § Method resolution, B-2026-11-16-180).
    pub fn trait_hidden(&self, imp: &ImplInfo) -> bool {
        match (&self.hidden_traits, imp.trait_name.as_deref()) {
            (Some(h), Some(t)) => h.contains_key(t),
            _ => false,
        }
    }

    /// The hidden dependency traits whose impls on `target_type` have
    /// `method`, each with the path of its module: what a refused call would
    /// have reached had the file imported the trait.
    pub fn hidden_trait_providers(&self, target_type: &str, method: &str) -> Vec<(String, String)> {
        let Some(h) = &self.hidden_traits else {
            return Vec::new();
        };
        let mut out: Vec<(String, String)> = self
            .impls
            .iter()
            .filter(|imp| imp.target_type == target_type && imp.methods.contains_key(method))
            .filter_map(|imp| {
                let t = imp.trait_name.as_deref()?;
                h.get(t).map(|path| (t.to_string(), path.join(".")))
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Whether `imp` may answer a lookup of `method` while a UFCS call
    /// names a trait ([`Self::ufcs_trait`]).
    pub fn ufcs_admits(&self, imp: &ImplInfo, method: &str) -> bool {
        match &self.ufcs_trait {
            Some((t, m)) if m == method => {
                imp.trait_name.as_deref() == Some(t.as_str())
                    && self
                        .ufcs_trait_args
                        .as_ref()
                        .is_none_or(|args| imp.trait_args == *args)
            }
            _ => true,
        }
    }

    /// [`Self::find_methods_with_args`]'s trait-impl candidates, which it
    /// leaves out when an inherent method of the name applies: a trait's
    /// default body resolves `self.m()` through the trait whatever the
    /// type's inherent methods (B-2026-11-15-130).
    pub fn find_trait_methods_with_args(
        &self,
        target_type: &str,
        target_args: &[Type],
        method: &str,
    ) -> Vec<(&ImplInfo, &FunctionSig)> {
        self.impls_by_target
            .get(target_type)
            .map(|ix| ix.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|&i| &self.impls[i])
            .filter(|imp| {
                imp.trait_name.is_some()
                    && !self.trait_hidden(imp)
                    && impl_args_match(&imp.target_args, target_args)
                    && impl_shape_fits(imp, target_args)
                    && self.impl_bounds_discharge(imp, target_args)
                    && self.ufcs_admits(imp, method)
            })
            .filter_map(|imp| imp.methods.get(method).map(|sig| (imp, sig)))
            .collect()
    }

    /// Slice 3 of the method-resolution CR — all-candidates variant of
    /// [`Self::find_method_with_args`]. Returns every impl that matches
    /// `target_type` + `method` after the conditional-impl-filtering pass
    /// (`impl_bounds_discharge`), partitioned by inherent-vs-trait priority:
    /// if any inherent impls match, only those are returned; otherwise the
    /// surviving trait impls are returned. Each entry is `(&ImplInfo,
    /// &FunctionSig)` so callers can render the source impl in ambiguity
    /// diagnostics. The returned vec preserves source order.
    ///
    /// A length-1 result is the dispatch-normally case; length ≥ 2 is the
    /// ambiguity case (item 4 of the parent CR — see
    /// `phase-4-interpreter.md`).
    pub fn find_methods_with_args(
        &self,
        target_type: &str,
        target_args: &[Type],
        method: &str,
    ) -> Vec<(&ImplInfo, &FunctionSig)> {
        let mut inherent: Vec<(&ImplInfo, &FunctionSig)> = Vec::new();
        let mut assoc: Vec<(&ImplInfo, &FunctionSig)> = Vec::new();
        let mut trait_methods: Vec<(&ImplInfo, &FunctionSig)> = Vec::new();
        for imp in &self.impls {
            if imp.target_type != target_type || !impl_args_match(&imp.target_args, target_args) {
                continue;
            }
            let Some(sig) = imp.methods.get(method) else {
                continue;
            };
            if !impl_shape_fits(imp, target_args) || !self.impl_bounds_discharge(imp, target_args) {
                continue;
            }
            if !self.ufcs_admits(imp, method) {
                continue;
            }
            if imp.trait_name.is_none() {
                if imp.assoc_fns.contains(method) {
                    assoc.push((imp, sig));
                } else {
                    inherent.push((imp, sig));
                }
            } else if !self.trait_hidden(imp) {
                trait_methods.push((imp, sig));
            }
        }
        // An inherent associated function is no method: `e.m()` reaches a
        // trait's `m(self)` past it, and finds it only when nothing else
        // has the name, for the diagnostic that says how to call it.
        if !inherent.is_empty() {
            inherent
        } else if !trait_methods.is_empty() {
            trait_methods
        } else {
            assoc
        }
    }

    /// Slice 1 of the method-resolution CR — conditional impl filtering.
    /// Returns `true` when an impl applies at the call site whose receiver
    /// type instantiates with `target_args`. Unconditional impls (no
    /// `generic_params`) discharge trivially. Conditional impls
    /// (`impl[T: Ord] Foo for Bar[T]` and `where`-clause variants)
    /// substitute each impl-level type parameter with its concrete arg
    /// from `target_args` and check that every declared bound holds.
    /// Walks the supertrait graph, so `T: Ord` discharges against any
    /// type that impls `Ord` directly OR impls a trait whose supertrait
    /// closure reaches `Ord`.
    ///
    /// Out of scope for slice 1 (see roadmap in `phase-4-interpreter.md`):
    /// associated-type bounds (`T: Iterator<Item=i32>`), bounds with
    /// generic args on the trait (`T: Foo[U]` — only the path-tail trait
    /// name is consulted today), and the deeper "impl on a specific
    /// type-argument instantiation" key extension that unblocks
    /// `impl Option[Ordering]`.
    pub fn impl_bounds_discharge(&self, imp: &ImplInfo, target_args: &[Type]) -> bool {
        self.impl_bounds_discharge_by(imp, target_args, &|ty, bound| {
            self.bound_satisfied(ty, bound)
        })
    }

    /// [`Self::impl_bounds_discharge`] with the question "does `ty` meet
    /// `bound`" asked of `satisfied`, for a caller that knows more than
    /// the impl table (the checker's `#[derive]` stand-ins).
    pub(super) fn impl_bounds_discharge_by(
        &self,
        imp: &ImplInfo,
        target_args: &[Type],
        satisfied: &dyn Fn(&Type, &TraitBound) -> bool,
    ) -> bool {
        let subs = self.impl_param_subs(imp, target_args);
        self.impl_bounds_discharge_with(imp, &subs, satisfied)
    }

    /// The impl's own params bound by the receiver's type arguments: by
    /// matching the target as written (`Option[ref T]` against
    /// `Option[ref P]` binds `T = P`), or by position for an impl whose
    /// target is not recorded that way. Position alone bound `T = ref P`
    /// there, so `m.get(k).cloned()` asked whether `ref P` is `Clone`.
    fn impl_param_subs(&self, imp: &ImplInfo, target_args: &[Type]) -> HashMap<String, Type> {
        let mut subs = HashMap::new();
        let Some(gp) = &imp.generic_params else {
            return subs;
        };
        if !imp.target_generic_args.is_empty() && imp.target_generic_args.len() == target_args.len()
        {
            bind_impl_params(&imp.target_generic_args, target_args, &mut subs);
        } else {
            for (p, a) in gp.params.iter().zip(target_args.iter()) {
                subs.insert(p.name.clone(), a.clone());
            }
        }
        subs
    }

    /// Whether a blanket impl's bounds (`impl[T: Display] Tr for T`) hold
    /// with its parameter `param` standing for `ty`. A `ty` still generic
    /// over another impl's parameters passes where the bound cannot be
    /// decided, so two impls that might cover one type overlap.
    pub(super) fn blanket_bounds_hold(&self, imp: &ImplInfo, param: &str, ty: &Type) -> bool {
        let mut subs = HashMap::new();
        subs.insert(param.to_string(), ty.clone());
        self.impl_bounds_discharge_with(imp, &subs, &|t, b| self.bound_satisfied(t, b))
    }

    /// [`Self::impl_bounds_discharge_by`] over the substitution `subs`.
    fn impl_bounds_discharge_with(
        &self,
        imp: &ImplInfo,
        subs: &HashMap<String, Type>,
        satisfied: &dyn Fn(&Type, &TraitBound) -> bool,
    ) -> bool {
        let Some(gp) = &imp.generic_params else {
            // No impl-level generic params → no inline bounds; the where
            // clause (if present) couldn't reference any names anyway.
            return true;
        };

        // Inline bounds on each generic param.
        for param in &gp.params {
            if param.bounds.is_empty() {
                continue;
            }
            let Some(subst_ty) = subs.get(param.name.as_str()) else {
                // Receiver had fewer type args than the impl declares — e.g.
                // resolving a method on `self` inside the impl (whose type is
                // the bare target name, no args) or a receiver whose generic
                // args weren't inferred. We can't PROVE the bound, but we also
                // can't DISPROVE it; the concrete instantiation checks it. Be
                // permissive so method resolution still finds the method — a
                // conservative drop here made a bounded generic impl's own
                // methods (`impl[T: Sub] Pair[T] { fn g(ref self){ self.h() } }`)
                // and external calls on such a type unresolvable under `build`
                // (B-2026-07-03-20).
                continue;
            };
            // An unresolved type VARIABLE as the substituted arg (the impl's own
            // param when resolving `self: Type[T]`, or an outer generic param at
            // a generic call site `fn f[T: Sub](p: ref Pair[T]) { p.g() }`) is
            // equally undecidable — the enclosing scope's bound, or the eventual
            // monomorphization, discharges it. Same permissive treatment.
            if matches!(subst_ty, Type::TypeParam(_) | Type::TypeVar(_)) {
                continue;
            }
            for bound in &param.bounds {
                if !satisfied(subst_ty, bound) {
                    return false;
                }
            }
        }

        // Where-clause `TypeBound` predicates: `where T: Bound`. Each
        // predicate's `type_name` is either an impl-level generic param
        // (substituted via `subs`) or a concrete type name (treated as
        // a bare `Type::Named` lookup against `env.impls`). The latter
        // covers cases like `where AnotherType: Ord` that name a type
        // unrelated to the impl's generics.
        if let Some(wc) = &imp.where_clause {
            for constraint in &wc.constraints {
                let WhereConstraint::TypeBound {
                    type_name, bounds, ..
                } = constraint
                else {
                    // `AssocTypeEq` predicates are out of scope for slice 1.
                    continue;
                };
                if bounds.is_empty() {
                    continue;
                }
                let owned;
                let target_ty: &Type = if let Some(t) = subs.get(type_name.as_str()) {
                    t
                } else if gp.params.iter().any(|p| &p.name == type_name) {
                    // An impl param the receiver gave no arg for (`self`
                    // inside the impl, whose type is the bare target): as
                    // undecidable as the inline-bounds arm above.
                    continue;
                } else {
                    owned = Type::Named {
                        name: type_name.clone(),
                        args: Vec::new(),
                    };
                    &owned
                };
                // Undecidable against an unresolved type variable — be permissive
                // (see the inline-bounds arm above; B-2026-07-03-20).
                if matches!(target_ty, Type::TypeParam(_) | Type::TypeVar(_)) {
                    continue;
                }
                for bound in bounds {
                    if !satisfied(target_ty, bound) {
                        return false;
                    }
                }
            }
        }

        true
    }

    /// Diagnostic companion to [`Self::impl_bounds_discharge`]: return the
    /// first inline generic-param bound the impl declares that its
    /// substituted concrete arg does NOT satisfy — `(param_name, bound,
    /// concrete_arg)`. `None` when every inline bound holds (or the impl has
    /// no generic params / no concrete args to check). Used only to turn a
    /// bound-filtered method-resolution miss into an actionable "requires
    /// `T: <bound>`, but `<concrete>` does not implement it" message (the
    /// clarity B-2026-07-04-15 was missing) — the resolution decision itself
    /// stays with the bool-returning `impl_bounds_discharge`. Mirrors that
    /// method's permissive skips (missing arg / unresolved type variable) so
    /// the two never disagree on which bounds are "checkable". Where-clause
    /// predicates are out of scope for this hint — inline bounds cover the
    /// common `impl[T: Bound] … for C[T]` shape.
    pub(super) fn first_unsatisfied_bound(
        &self,
        imp: &ImplInfo,
        target_args: &[Type],
    ) -> Option<(String, TraitBound, Type)> {
        let gp = imp.generic_params.as_ref()?;
        let subs = self.impl_param_subs(imp, target_args);
        for param in &gp.params {
            let Some(subst_ty) = subs.get(param.name.as_str()) else {
                continue;
            };
            if matches!(subst_ty, Type::TypeParam(_) | Type::TypeVar(_)) {
                continue;
            }
            for bound in &param.bounds {
                if !self.bound_satisfied(subst_ty, bound) {
                    return Some((param.name.clone(), bound.clone(), subst_ty.clone()));
                }
            }
        }
        None
    }

    /// B-2026-09-02-47 — the ASSOCIATED-CALL half of impl-level bound
    /// discharge. Returns the first bound the enclosing `impl[T: Bound]`
    /// block declares that the call's inferred type argument does NOT
    /// satisfy, as `(param_name, bound, concrete_arg)`.
    ///
    /// WHY THIS CANNOT REUSE THE WHERE-CLAUSE ROUTE that `5514b6f`
    /// (B-2026-08-22-10) built for FUNCTION-level bounds. Measured on
    /// `impl[T: Copy] Pair[T] { fn twin(v: T) }`: the `FunctionSig` the impl
    /// table returns for `Pair.twin` reports `generic_params = []` and
    /// `where_clause = None`, while its parameter type is `TypeParam("T")` —
    /// a reference to a parameter the SIGNATURE does not declare. So the
    /// bound is not reachable by appending predicates to that clause: there
    /// is no call-site generic named `T` for the instantiation machinery to
    /// map. The impl's params live in `ImplInfo::generic_params`, and the only
    /// thing connecting them to this call is the shape of the declared
    /// parameter types — hence the structural bind below.
    ///
    /// The instance-method path already enforces these bounds (via
    /// [`Self::find_method_with_args`], which gets `target_args` free from the
    /// receiver's `Type::Named { args }`). An associated call has no receiver
    /// VALUE, only a receiver NAME, so the type arguments have to be recovered
    /// from the arguments instead.
    ///
    /// Permissive in exactly the places [`Self::impl_bounds_discharge`] is,
    /// and for the same reason — an unbindable parameter is undecidable here,
    /// not unsatisfied, and the concrete instantiation checks it later:
    /// a param that appears in no parameter type (`fn make() -> Pair[T]`)
    /// binds nothing; an argument that is itself a type parameter or an
    /// unresolved variable (a call inside a generic fn) is discharged by the
    /// enclosing scope's own bound; and a `Type::Error` argument is a
    /// diagnostic already reported, which must not cascade into a second one.
    pub(super) fn assoc_call_unsatisfied_impl_bound(
        &self,
        target_type: &str,
        method: &str,
        arg_types: &[Type],
        ret: Option<&Type>,
    ) -> Option<(String, TraitBound, Type)> {
        // Mirror `find_method`'s inherent-beats-trait priority, so the impl
        // whose bounds are checked is the impl whose method the call resolved
        // to. Anything else could report a bound from a block the call never
        // reaches.
        let mut inherent: Option<&ImplInfo> = None;
        let mut trait_impl: Option<&ImplInfo> = None;
        for imp in &self.impls {
            if imp.target_type != target_type
                || !impl_args_match(&imp.target_args, &[])
                || !imp.methods.contains_key(method)
            {
                continue;
            }
            if imp.trait_name.is_none() {
                if inherent.is_none() {
                    inherent = Some(imp);
                }
            } else if trait_impl.is_none() {
                trait_impl = Some(imp);
            }
        }
        let imp = inherent.or(trait_impl)?;
        let gp = imp.generic_params.as_ref()?;
        let sig = imp.methods.get(method)?;

        // The associated fn's DECLARED parameter types are written in terms of
        // the impl's parameters, so matching them against the call's actual
        // argument types recovers the impl's type arguments. Same structural
        // walk the receiver-side binder uses.
        let mut subst: HashMap<String, Type> = HashMap::new();
        for (decl, actual) in sig.params.iter().zip(arg_types.iter()) {
            bind_impl_param_one(decl, actual, &mut subst);
        }
        // A parameter only the result names (`let q: Pair[Foo] =
        // Pair.default()`) binds from the type the context gave the call
        // (B-2026-11-06-25).
        if let Some(ret) = ret {
            bind_impl_param_one(&sig.return_type, ret, &mut subst);
        }

        for param in &gp.params {
            let Some(concrete) = subst.get(param.name.as_str()) else {
                continue;
            };
            if matches!(
                concrete,
                Type::TypeParam(_) | Type::TypeVar(_) | Type::Error
            ) {
                continue;
            }
            for bound in &param.bounds {
                if !self.bound_satisfied(concrete, bound) {
                    return Some((param.name.clone(), bound.clone(), concrete.clone()));
                }
            }
        }

        // The `where` SPELLING of the same bound — `impl[T] Pair[T] where
        // T: Copy`. Measured, not assumed: with only the inline arm above,
        // this spelling still passed `karac check` on the very program the
        // inline one now rejects. Inline bounds are NOT normalized into the
        // impl's where clause the way a function signature's are, so the two
        // arms are both required. `impl_bounds_discharge` walks both for the
        // same reason, and this mirrors it predicate for predicate — including
        // treating a predicate whose `type_name` is not an impl parameter as a
        // bare concrete type, which covers `where SomeOtherType: Ord`.
        if let Some(wc) = &imp.where_clause {
            for constraint in &wc.constraints {
                let WhereConstraint::TypeBound {
                    type_name, bounds, ..
                } = constraint
                else {
                    // `AssocTypeEq` predicates are out of scope here exactly as
                    // they are for `impl_bounds_discharge`.
                    continue;
                };
                let owned;
                let target_ty: &Type = if let Some(t) = subst.get(type_name.as_str()) {
                    t
                } else if gp.params.iter().any(|p| p.name == *type_name) {
                    // Names an impl parameter that bound to nothing — the same
                    // undecidable case the inline arm skips.
                    continue;
                } else {
                    owned = Type::Named {
                        name: type_name.clone(),
                        args: Vec::new(),
                    };
                    &owned
                };
                if matches!(
                    target_ty,
                    Type::TypeParam(_) | Type::TypeVar(_) | Type::Error
                ) {
                    continue;
                }
                for bound in bounds {
                    if !self.bound_satisfied(target_ty, bound) {
                        return Some((type_name.clone(), bound.clone(), target_ty.clone()));
                    }
                }
            }
        }

        None
    }

    /// Discharge `bound` against `ty`. The bound's last path segment names
    /// the trait. Walks the supertrait graph via [`Self::type_satisfies_trait`].
    /// Whether `ty` meets a function-trait bound of kind `kind` (`Fn`,
    /// `MutFn` or `OnceFn`): any function value meets the first two, and a
    /// once-callable closure meets `OnceFn` too. The bound's signature is
    /// checked against the value where it is passed, not here.
    pub(super) fn type_supports_fn_trait(ty: &Type, kind: &str) -> bool {
        match kind {
            "OnceFn" => matches!(ty, Type::Function { .. } | Type::OnceFunction { .. }),
            _ => matches!(ty, Type::Function { .. }),
        }
    }

    pub(super) fn bound_satisfied(&self, ty: &Type, bound: &TraitBound) -> bool {
        // Only the trait's name and the type decide the answer below, so a
        // named type that holds no type variable or parameter is asked once
        // (B-2026-12-03-86).
        let (Type::Named { args, .. }, Some(trait_name)) = (ty, bound.path.last()) else {
            return self.bound_satisfied_uncached(ty, bound);
        };
        // Anything not listed here is taken as open, so it is never cached.
        fn open(t: &Type) -> bool {
            match t {
                Type::Int(_)
                | Type::UInt(_)
                | Type::Float(_)
                | Type::Bool
                | Type::Char
                | Type::Str
                | Type::Unit
                | Type::Never
                | Type::Shared(_) => false,
                Type::Named { args, .. } | Type::Tuple(args) => args.iter().any(open),
                Type::Ref(i)
                | Type::MutRef(i)
                | Type::Weak(i)
                | Type::Rc(i)
                | Type::Arc(i)
                | Type::Pointer { inner: i, .. }
                | Type::Slice { element: i, .. } => open(i),
                Type::Array { element, size } => {
                    !matches!(size, ConstArg::Literal(_)) || open(element)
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
                } => params.iter().any(open) || open(return_type),
                _ => true,
            }
        }
        if args.is_empty() || args.iter().any(open) {
            return self.bound_satisfied_uncached(ty, bound);
        }
        let key = {
            use std::fmt::Write;
            struct Hw(rustc_hash::FxHasher);
            impl Write for Hw {
                fn write_str(&mut self, s: &str) -> std::fmt::Result {
                    std::hash::Hasher::write(&mut self.0, s.as_bytes());
                    Ok(())
                }
            }
            let mut h = Hw(rustc_hash::FxHasher::default());
            let _ = write!(h, "{ty:?}");
            (std::hash::Hasher::finish(&h.0), trait_name.clone())
        };
        if let Some(&(_, hit)) = self
            .bound_cache
            .borrow()
            .get(&key)
            .and_then(|v| v.iter().find(|(t, _)| t == ty))
        {
            return hit;
        }
        let answer = self.bound_satisfied_uncached(ty, bound);
        self.bound_cache
            .borrow_mut()
            .entry(key)
            .or_default()
            .push((ty.clone(), answer));
        answer
    }

    fn bound_satisfied_uncached(&self, ty: &Type, bound: &TraitBound) -> bool {
        let Some(trait_name) = bound.path.last() else {
            return false;
        };
        // The derive-only builtins are never impl-table entries, so they are
        // answered by the same predicates the free-fn gate
        // (`type_satisfies_bound`) uses, which live on `TypeEnv` for exactly
        // this reason (B-2026-10-05-43). This gate used to keep its own
        // copy, grown one shape at a time: primitives (B-2026-07-12-19),
        // tuples and arrays (B-2026-08-27-33), `#[derive]`d named types
        // (B-2026-08-25-35). Each fix closed one disagreement with the free-fn
        // gate and left the rest, so `impl[T: Clone] G[T]` still refused
        // `G[String]`, `G[Vec[i64]]` and every other builtin collection, while
        // `fn f[T: Clone](x: T)` accepted all of them; and in the other
        // direction `impl[T: Ord]` accepted `Option[f64]`, which no `<` or
        // `sort` will order. One question, one definition.
        //
        // Except for an argument that is not a type yet. The `type_supports_*`
        // helpers answer `true` for an un-inferred `Error` / `TypeVar` / a
        // projection, to keep a free fn's call quiet while an upstream
        // diagnostic speaks. Here that same `true` would resolve the method
        // and silence the only diagnostic there is: `W.from([])` on
        // `impl[T: Ord] W[T]` relies on this gate refusing `T = Error` so the
        // not-found tail can say the type argument "could not be inferred"
        // (B-2026-08-25-26). So these keep the refusal they always had.
        if matches!(
            ty,
            Type::Error | Type::TypeVar(_) | Type::AssocProjection { .. }
        ) {
            return false;
        }
        match trait_name.as_str() {
            "Clone" => return self.type_supports_clone(ty),
            "Copy" => return self.is_type_copy(ty),
            "Debug" => return self.type_supports_debug(ty),
            "PartialEq" => return self.type_supports_partial_eq(ty),
            "Eq" => return self.type_supports_eq(ty),
            "PartialOrd" => return self.satisfies_partial_ord_bound(ty),
            "Ord" => return self.type_supports_ord(ty),
            "Hash" => return self.type_supports_hash(ty),
            "Default" => return self.type_supports_default(ty),
            "Pod" => return self.type_supports_pod(ty),
            "Fn" | "MutFn" | "OnceFn" => return Self::type_supports_fn_trait(ty, trait_name),
            // The scalars and strings display without an impl-table entry,
            // so `impl[T: Display] Slice[T]` (the library's `join`) takes
            // them (B-2026-10-14-67).
            "Display" if display_builtin(ty) => return true,
            // design.md § `CrossTask`, computed by the compiler and never an
            // impl-table entry, so answered by the walk the free-fn gate
            // uses: `impl[T: CrossTask] Q[T]` takes `Q[String]` as
            // `fn f[T: CrossTask]` takes a `String` (B-2026-11-17-131).
            "CrossTask" => {
                return crate::cross_task_safe::is_cross_task_safe_with(
                    ty,
                    &self.structs,
                    &self.enums,
                )
                .is_ok()
            }
            _ => {}
        }
        // An `impl Trait` value is a `Trait`, and so whatever `Trait`'s
        // supertraits are: `make_counter(0).take(3)` holds an
        // `IterTake[impl Iterator]`, whose impl wants `I: Iterator`
        // (B-2026-10-20-35).
        if let Type::Existential {
            trait_name: has, ..
        } = ty
        {
            return self.trait_reaches(has, trait_name);
        }
        // A `dyn Trait` value is a `Trait` in the same way: the compiler
        // supplies `impl Trait for dyn Trait`, whose required methods are the
        // vtable's slots.
        if let Type::Dyn {
            trait_name: has, ..
        } = ty
        {
            return self.trait_reaches(has, trait_name);
        }
        let Some((ty_name, ty_args)) = impl_table_key(ty) else {
            // Type variables, function types, etc. don't appear in
            // `env.impls`. Conservative: drop. Generic call-site resolution
            // against bounds (item 8 of the method-resolution CR) is a
            // separate slice that handles `TypeParam` receivers properly.
            return false;
        };
        self.type_satisfies_trait(&ty_name, &ty_args, trait_name)
    }

    /// `true` when trait `from` is `to` or has it in its supertrait closure.
    fn trait_reaches(&self, from: &str, to: &str) -> bool {
        let last = |p: &str| p.rsplit('.').next().unwrap_or(p).to_string();
        let mut stack = vec![last(from)];
        let mut seen: HashSet<String> = HashSet::new();
        while let Some(t) = stack.pop() {
            if t == last(to) {
                return true;
            }
            if !seen.insert(t.clone()) {
                continue;
            }
            if let Some(info) = self.traits.get(&t) {
                stack.extend(info.supertraits.iter().map(|s| last(s)));
            }
        }
        false
    }

    /// `true` when `ty_name` impls `trait_name` directly OR impls some
    /// trait whose supertrait closure reaches `trait_name`. The walk is
    /// finite — supertrait graphs are acyclic by construction. The
    /// `ty_args` parameter applies the Theme-4 args-match rule when
    /// scanning the impl table.
    pub(super) fn type_satisfies_trait(
        &self,
        ty_name: &str,
        ty_args: &[Type],
        trait_name: &str,
    ) -> bool {
        if self.has_applicable_impl(trait_name, ty_name, ty_args) {
            return true;
        }
        let directly_impld_traits: Vec<&str> = self
            .impls
            .iter()
            .filter(|imp| imp.target_type == ty_name && impl_args_match(&imp.target_args, ty_args))
            .filter_map(|imp| imp.trait_name.as_deref())
            .collect();
        for start in directly_impld_traits {
            if self.supertrait_closure_contains(start, trait_name) {
                return true;
            }
        }
        // B-2026-07-29-10: `trait_name` may be a local ALIAS for an imported
        // trait. Retry once under the canonical name — see
        // [`Self::trait_alias_canonical`]. One hop only: an alias always maps
        // straight to the trait's own name, so this cannot loop.
        if let Some(canonical) = self.trait_alias_canonical.get(trait_name) {
            if canonical != trait_name {
                return self.type_satisfies_trait(ty_name, ty_args, canonical);
            }
        }
        // B-2026-07-29-14: and the TYPE may be an alias too
        // (`import doer.{Impl as Widget, Doer as D}` + `run[T: D](Widget)`).
        // The impl table is keyed by the type's own name, so the retry above
        // is only half the pair. Same one-hop bound: an alias maps straight
        // to the type's own name.
        if let Some(canonical) = self.type_alias_canonical.get(ty_name) {
            if canonical != ty_name {
                return self.type_satisfies_trait(canonical, ty_args, trait_name);
            }
        }
        false
    }

    /// For a CONCRETE `concrete_ty` (`Column[f64]`) that implements a GENERIC
    /// `trait_name` (`Reduce`), return the trait's concrete generic args
    /// (`[f64]`) — the impl's params bound by structurally matching its target
    /// against `concrete_ty`, then substituted through the impl's `trait_args`.
    /// `None` when there's no matching impl, the trait carries no args on the
    /// impl (`Ord`, `Add`), or the receiver isn't nominal — the caller then
    /// skips the parameterized-bound arg check (conservative, no false
    /// rejection). B-2026-07-02-42.
    pub(super) fn impl_concrete_trait_args(
        &self,
        concrete_ty: &Type,
        trait_name: &str,
    ) -> Option<Vec<Type>> {
        self.impls_concrete_trait_args(concrete_ty, trait_name)
            .into_iter()
            .next()
            .filter(|args| !args.is_empty())
    }

    /// The trait arguments of every impl of `trait_name` for `concrete_ty`, in
    /// declaration order: a type may implement `Handler[i64]` and
    /// `Handler[String]` both.
    pub(super) fn impls_concrete_trait_args(
        &self,
        concrete_ty: &Type,
        trait_name: &str,
    ) -> Vec<Vec<Type>> {
        let Some((ty_name, ty_args)) = impl_table_key(concrete_ty) else {
            return Vec::new();
        };
        self.impls
            .iter()
            .filter(|imp| {
                imp.target_type == ty_name
                    && imp.trait_name.as_deref() == Some(trait_name)
                    && impl_args_match(&imp.target_args, &ty_args)
            })
            .map(|imp| {
                let mut subst: HashMap<String, Type> = HashMap::new();
                bind_impl_params(&imp.target_generic_args, &ty_args, &mut subst);
                let subs: HashMap<String, super::types::SubstValue> = subst
                    .into_iter()
                    .map(|(k, v)| (k, super::types::SubstValue::Type(v)))
                    .collect();
                imp.trait_args
                    .iter()
                    .map(|t| super::inference::substitute_type_params(t, &subs))
                    .collect()
            })
            .collect()
    }

    /// The trait arguments of `concrete_ty`'s impl of `trait_name` when it
    /// has exactly one such impl: what a call may infer its parameters from.
    pub(super) fn sole_impl_trait_args(
        &self,
        concrete_ty: &Type,
        trait_name: &str,
    ) -> Option<Vec<Type>> {
        let mut all = self.impls_concrete_trait_args(concrete_ty, trait_name);
        if all.len() == 1 && !all[0].is_empty() {
            all.pop()
        } else {
            None
        }
    }

    /// BFS over the supertrait graph. `true` iff `target_trait` is reachable
    /// from `start_trait` through `TraitInfo::supertraits` edges.
    fn supertrait_closure_contains(&self, start_trait: &str, target_trait: &str) -> bool {
        use std::collections::{HashSet, VecDeque};
        let mut frontier: VecDeque<&str> = VecDeque::from([start_trait]);
        let mut seen: HashSet<&str> = HashSet::from([start_trait]);
        while let Some(name) = frontier.pop_front() {
            let Some(info) = self.traits.get(name) else {
                continue;
            };
            for st in &info.supertraits {
                if st == target_trait {
                    return true;
                }
                if seen.insert(st.as_str()) {
                    frontier.push_back(st);
                }
            }
        }
        false
    }

    /// All trait names reachable from `start_trait` through
    /// `TraitInfo::supertraits` edges, including `start_trait` itself, in
    /// BFS order. Slice 3.5 of the method-resolution CR — the candidate
    /// trait list for `self.method()` dispatch in a trait default body.
    pub(super) fn supertrait_closure_traits(&self, start_trait: &str) -> Vec<String> {
        use std::collections::{HashSet, VecDeque};
        let mut order: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut frontier: VecDeque<String> = VecDeque::new();
        seen.insert(start_trait.to_string());
        frontier.push_back(start_trait.to_string());
        while let Some(name) = frontier.pop_front() {
            order.push(name.clone());
            if let Some(info) = self.traits.get(&name) {
                for st in &info.supertraits {
                    if seen.insert(st.clone()) {
                        frontier.push_back(st.clone());
                    }
                }
            }
        }
        order
    }

    /// Find a `From` impl mapping `source` → `target`. Disambiguates
    /// multiple `impl From[X] for T` impls for the same target by matching
    /// the `from` method's first parameter type against `source`. The
    /// `target_args` parameter applies the Theme-4 args-match rule
    /// (`&[]` selectively sees only generic-on-name From impls).
    pub fn find_from_impl(
        &self,
        source: &Type,
        target: &str,
        target_args: &[Type],
    ) -> Option<&ImplInfo> {
        let candidates = || {
            self.impls_by_trait
                .get("From")
                .into_iter()
                .flatten()
                .map(|&i| &self.impls[i])
                .filter(|imp| {
                    imp.target_type == target && impl_args_match(&imp.target_args, target_args)
                })
        };
        let from_param = |imp: &ImplInfo| -> Option<Type> {
            imp.methods
                .get("from")
                .and_then(|sig| sig.params.first())
                .cloned()
        };
        candidates()
            .find(|imp| from_param(imp).is_some_and(|p| conversion_param_takes(&p, source)))
            .or_else(|| {
                // A blanket impl over the impl's own parameter (`impl[E:
                // Error] From[E] for AnyError`, design.md §10) converts any
                // source its bounds hold for. A concrete impl wins above.
                candidates().find(|imp| self.blanket_from_takes(imp, from_param(imp), source))
            })
    }

    /// The traits a blanket `From` impl for `target` asks of its source
    /// (`Error`, for `impl[E: Error] From[E] for AnyError`), to say why a
    /// source that lacks them does not convert.
    pub fn blanket_from_bounds(&self, target: &str) -> Option<Vec<String>> {
        self.impls_by_trait.get("From")?.iter().find_map(|&i| {
            let imp = &self.impls[i];
            if imp.target_type != target {
                return None;
            }
            let gp = imp.generic_params.as_ref()?;
            let name = match imp.methods.get("from")?.params.first()? {
                Type::TypeParam(n) => n,
                Type::Ref(inner) => match &**inner {
                    Type::TypeParam(n) => n,
                    _ => return None,
                },
                _ => return None,
            };
            let p = gp.params.iter().find(|p| &p.name == name)?;
            let bounds: Vec<String> = p
                .bounds
                .iter()
                .filter_map(|b| b.path.last().cloned())
                .collect();
            (!bounds.is_empty()).then_some(bounds)
        })
    }

    /// Whether `imp`, whose `from` takes `param`, is a blanket conversion
    /// (`param` is one of the impl's own type parameters, or a borrow of one)
    /// whose bounds hold for `source`. A source still being inferred is not
    /// taken: the blanket impl would otherwise claim every conversion.
    fn blanket_from_takes(&self, imp: &ImplInfo, param: Option<Type>, source: &Type) -> bool {
        let Some(gp) = &imp.generic_params else {
            return false;
        };
        let name = match param {
            Some(Type::TypeParam(n)) => n,
            Some(Type::Ref(inner)) => match *inner {
                Type::TypeParam(n) => n,
                _ => return false,
            },
            _ => return false,
        };
        if !gp.params.iter().any(|p| p.name == name)
            || matches!(source, Type::TypeVar(_) | Type::Error)
        {
            return false;
        }
        let subs = HashMap::from([(name, source.clone())]);
        self.impl_bounds_discharge_with(imp, &subs, &|ty, bound| self.bound_satisfied(ty, bound))
    }

    /// Find a `TryFrom` impl mapping `source` → `target`. Disambiguates
    /// multiple `impl TryFrom[X] for T` impls for the same target by matching
    /// the `try_from` method's first parameter type against `source`.
    /// The `target_args` parameter applies the Theme-4 args-match rule.
    pub fn find_tryfrom_impl(
        &self,
        source: &Type,
        target: &str,
        target_args: &[Type],
    ) -> Option<&ImplInfo> {
        self.impls_by_trait
            .get("TryFrom")?
            .iter()
            .map(|&i| &self.impls[i])
            .find(|imp| {
                imp.target_type == target
                    && impl_args_match(&imp.target_args, target_args)
                    && imp
                        .methods
                        .get("try_from")
                        .and_then(|sig| sig.params.first())
                        .is_some_and(|p| conversion_param_takes(p, source))
            })
    }

    /// The base of the distinct type `ty` names, with its type arguments
    /// substituted: `Vec[i64]` for `Ids[i64]` of `distinct type Ids[T] =
    /// Vec[T]` (B-2026-11-18-43). `None` when `ty` is not a distinct type.
    pub(crate) fn distinct_base_of(&self, ty: &Type) -> Option<Type> {
        let Type::Named { name, args } = ty else {
            return None;
        };
        let base = self.distinct_bases.get(name)?;
        let Some(params) = self.distinct_params.get(name) else {
            return Some(base.clone());
        };
        let subs: HashMap<String, super::types::SubstValue> = params
            .iter()
            .zip(args)
            .map(|(p, a)| (p.clone(), super::types::SubstValue::Type(a.clone())))
            .collect();
        Some(super::inference::substitute_type_params(base, &subs))
    }

    pub(super) fn fresh_type_var(&mut self) -> Type {
        let id = TypeVarId(self.next_type_var);
        self.next_type_var += 1;
        Type::TypeVar(id)
    }

    #[allow(dead_code)]
    fn resolve_type(&self, ty: &Type) -> Type {
        match ty {
            Type::TypeVar(id) => {
                if let Some(resolved) = self.substitutions.get(id) {
                    self.resolve_type(resolved)
                } else {
                    ty.clone()
                }
            }
            _ => ty.clone(),
        }
    }

    #[allow(dead_code)]
    fn unify(&mut self, a: &Type, b: &Type) -> bool {
        let a = self.resolve_type(a);
        let b = self.resolve_type(b);
        match (&a, &b) {
            (Type::TypeVar(id), _) => {
                self.substitutions.insert(*id, b);
                true
            }
            (_, Type::TypeVar(id)) => {
                self.substitutions.insert(*id, a);
                true
            }
            (Type::Error, _) | (_, Type::Error) => true,
            _ => types_compatible(&a, &b),
        }
    }
}

/// A type that displays with no impl of its own: a scalar, a `String` or a
/// `Str`, or a reference to one.
fn display_builtin(ty: &Type) -> bool {
    match ty {
        Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char | Type::Str => true,
        Type::Ref(inner) | Type::MutRef(inner) => display_builtin(inner),
        Type::Named { name, args } => name == "StringSlice" && args.is_empty(),
        _ => false,
    }
}

/// Whether an `impl PartialEq` compares its type with itself: `Rhs`
/// omitted, or written as the impl's own type.
fn partial_eq_rhs_is_self(imp: &ImplInfo) -> bool {
    match imp.trait_args.first() {
        None => true,
        Some(Type::Named { name, .. } | Type::Shared(name)) => *name == imp.target_type,
        Some(Type::TypeParam(p)) => p == "Self",
        Some(_) => false,
    }
}
